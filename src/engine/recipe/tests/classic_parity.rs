use super::{
    doc::{Node, Recipe},
    run,
    stage::classic::{ClassicContext, encode_classic},
};
use crate::engine::{
    jobs::{JobSpec, JobSystem, NoCx},
    planet::{
        ruins::{Candidate, Pool},
        spec::{
            BiomePopulation, BiomeSpec, CaParams, GenParams, Mineral, OrePick, OreProfile, OreSpec,
            PlanetSpec, PlanetSpecV2, RiverSpec, Spawn, TileClass, TypeId, ZoneBand,
            emit::{self, GeneratedLevel, Rect},
            levels,
        },
    },
};
use std::collections::BTreeMap;
use std::sync::{Arc, mpsc};
use std::time::Duration;

const SEEDS_FAST: &[u64] = &[1042, 2718, 7919];
const SEEDS_FULL: &[u64] = &[
    1042, 2718, 7919, 10007, 13337, 20011, 31415, 42000, 43000, 50021, 61803, 73331, 84521, 91237,
    104729, 250007, 500009, 777777, 1234567, 16777215,
];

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
    for (i, (a, b)) in expected.data.cells.iter().zip(&actual.data.cells).enumerate() {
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
            return format!("column '{}' differs (len {} vs {})", a.name, a.bytes.len(), b.bytes.len());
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

pub(super) struct Fixture {
    pub name: &'static str,
    pub spec: PlanetSpecV2,
    pub doc_json: String,
    pub paths: BTreeMap<String, (u8, TypeId)>,
    pub mineral_scans: BTreeMap<TypeId, String>,
    pub ladders: Vec<TypeId>,
    pub spawners: Vec<TypeId>,
    pub structures: Vec<TypeId>,
    pub levels: u8,
}

impl Fixture {
    fn build_recipe(&self) -> Arc<Recipe> {
        let doc = Node::json(&self.doc_json).expect("valid classic recipe JSON");
        let palette_keys: Vec<String> = self.paths.keys().cloned().collect();
        let mut recipe = Recipe::decode_with(&doc, Some(&palette_keys), &[])
            .unwrap_or_else(|e| panic!("{}: Recipe::decode_with failed: {e}", self.name));
        let mut classify = |id: TypeId, parents: &mut BTreeMap<TypeId, Vec<TypeId>>| -> Spawn {
            if let Some(chain) = self.spec.structure_parents.get(&id) {
                parents.insert(id, chain.clone());
            } else {
                parents.insert(id, vec![id]);
            }
            if self.ladders.contains(&id) {
                Spawn::Ladder(id)
            } else if self.spawners.contains(&id) {
                Spawn::Spawner(id)
            } else if self.structures.contains(&id) {
                Spawn::Structure(id)
            } else {
                Spawn::Type(id)
            }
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
                        (Err(ec), Err(er)) => {
                            assert_eq!(
                                ec, er,
                                "{}: error mismatch at size={size} band={band} seed={seed}",
                                self.name
                            );
                            passed += 1;
                            if verbose {
                                println!(
                                    "PASS_ERR planet={} levels={} size={} band={} seed={} err={}",
                                    self.name, self.levels, size, band, seed, ec
                                );
                            }
                            continue;
                        }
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
        // Confirm worker-pool determinism matches single-threaded NoCx on first passing seed/size.
        let size = sizes[0];
        let (seed, expected) = seeds
            .iter()
            .find_map(|&s| {
                let params = GenParams {
                    levels: self.levels,
                    seed: s,
                    width: size,
                    height: size,
                    band: 1,
                };
                emit::generate(&self.spec, &params, &NoCx(s))
                    .ok()
                    .map(|r| (s, r.hash))
            })
            .expect("at least one seed generates cleanly");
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
                    let mut out = run::generate(&r, size, size, 1, cx).map_err(|e| e.to_string())?;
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

fn common_ore_and_anomalies(
    paths: &mut BTreeMap<String, (u8, TypeId)>,
    mineral_scans: &mut BTreeMap<TypeId, String>,
) -> (BTreeMap<TypeId, Mineral>, Vec<(TypeId, u32)>) {
    let ores = [
        ("/obj/item/stack/ore/iron", 200u32, 20u8, "rock_Iron"),
        ("/obj/item/stack/ore/plasma", 201, 8, "rock_Plasma"),
        ("/obj/item/stack/ore/silver", 202, 5, "rock_Silver"),
        ("/obj/item/stack/ore/titanium", 203, 5, "rock_Titanium"),
        ("/obj/item/stack/ore/gold", 204, 5, "rock_Gold"),
        ("/obj/item/stack/ore/uranium", 205, 5, "rock_Uranium"),
        ("/obj/item/stack/ore/diamond", 206, 0, "rock_Diamond"),
        ("/obj/item/stack/ore/bluespace_crystal", 207, 0, "rock_Bsc"),
        ("/obj/item/stack/ore/bananium", 208, 0, "rock_Bananium"),
    ];
    let mut minerals = BTreeMap::new();
    for (name, id, spread, scan) in ores {
        paths.insert(name.into(), (9, id));
        mineral_scans.insert(id, scan.into());
        minerals.insert(
            id,
            Mineral {
                spread_chance: spread,
                scan_state: scan.into(),
            },
        );
    }
    let anom = [
        ("/obj/effect/anomaly/flux/planetary", 300u32, 25u32),
        ("/obj/effect/anomaly/grav/planetary", 301, 25),
        ("/obj/effect/anomaly/hallucination/planetary", 302, 25),
        ("/obj/effect/anomaly/pyro/planetary", 303, 25),
        ("/obj/effect/anomaly/bioscrambler/planetary", 304, 12),
        ("/obj/effect/anomaly/ectoplasm/planetary", 305, 12),
        ("/obj/effect/anomaly/dimensional/planetary", 306, 12),
        ("/obj/effect/anomaly/bluespace/planetary", 307, 5),
        ("/obj/effect/anomaly/bhole/planetary", 308, 5),
    ];
    let mut anomalies = Vec::new();
    for (name, id, w) in anom {
        paths.insert(name.into(), (9, id));
        anomalies.push((id, w));
    }
    (minerals, anomalies)
}

fn lava_fixture() -> Fixture {
    // TypeIds matching Lava planet structure (123, 255, and 510 wide).
    let basalt = 100u32;
    let mined_floor = 101;
    let rock_vc = 102;
    let rock_hi = 103;
    let gibtonite = 104;
    let telecrystal = 105;
    let lava_turf = 106;

    let area_lava = 120u32;
    let area_cave = 121;

    let biome_surf = 140u32;
    let biome_cave = 141;

    let rock_hell = 150u32;
    let ladder = 151;
    let tumor = 152;
    let geyser = 153;
    let mob_spawner_rand = 154;
    let spawner_plan = 155;
    let spawner_legion = 156;
    let spawner_goliath = 157;
    let bubblegum = 160;
    let colossus = 161;

    let ruin_a = 180u32;
    let ruin_b = 181;
    let ruin_c = 182;

    let mut paths = BTreeMap::from([
        ("/turf/open/misc/asteroid/planetary_basalt/lava_land_surface".into(), (10u8, basalt)),
        ("/turf/open/misc/asteroid/basalt/lava_land_surface".into(), (10, mined_floor)),
        ("/turf/closed/mineral/random/volcanic/voidcrew".into(), (10, rock_vc)),
        ("/turf/closed/mineral/random/high_chance/volcanic/voidcrew".into(), (10, rock_hi)),
        ("/turf/closed/mineral/gibtonite/volcanic".into(), (10, gibtonite)),
        ("/turf/closed/mineral/telecrystal/volcanic".into(), (10, telecrystal)),
        ("/turf/open/lava/smooth/lava_land_surface/planetary".into(), (10, lava_turf)),
        ("/area/overmap_encounter/planetoid/lava".into(), (11, area_lava)),
        ("/area/overmap_encounter/planetoid/cave".into(), (11, area_cave)),
        ("/datum/biome/lavaland".into(), (32, biome_surf)),
        ("/datum/biome/cave/lavaland".into(), (32, biome_cave)),
        ("/obj/structure/flora/rock/hell".into(), (9, rock_hell)),
        ("/obj/structure/ladder/cave".into(), (9, ladder)),
        ("/obj/structure/elite_tumor".into(), (9, tumor)),
        ("/obj/structure/geyser/random".into(), (9, geyser)),
        ("/obj/effect/spawner/random/lavaland_mob".into(), (9, mob_spawner_rand)),
        ("/obj/structure/spawner/planetary".into(), (9, spawner_plan)),
        ("/obj/structure/spawner/planetary/legion".into(), (9, spawner_legion)),
        ("/obj/structure/spawner/planetary/goliath".into(), (9, spawner_goliath)),
        ("/mob/living/simple_animal/hostile/megafauna/bubblegum".into(), (8, bubblegum)),
        ("/mob/living/simple_animal/hostile/megafauna/colossus".into(), (8, colossus)),
        ("/datum/map_template/ruin/lavaland/ash_walker".into(), (32, ruin_a)),
        ("/datum/map_template/ruin/lavaland/cube".into(), (32, ruin_b)),
        ("/datum/map_template/ruin/lavaland/seed_vault".into(), (32, ruin_c)),
    ]);
    let mut mineral_scans = BTreeMap::new();
    let (minerals, anomalies) = common_ore_and_anomalies(&mut paths, &mut mineral_scans);

    let mut tile_classes = BTreeMap::new();
    tile_classes.insert(
        basalt,
        TileClass {
            gas: Some("o2=14;n2=23;TEMP=300".into()),
            base_icon_state: "basalt".into(),
            image: 1,
            icon_variants: vec![(2, "basalt0".into()), (3, "basalt1".into())],
            ancestors: vec![basalt, mined_floor],
            ..Default::default()
        },
    );
    tile_classes.insert(
        mined_floor,
        TileClass {
            gas: Some("o2=14;n2=23;TEMP=300".into()),
            base_icon_state: "basalt".into(),
            image: 1,
            ancestors: vec![mined_floor],
            ..Default::default()
        },
    );
    for rock in [rock_vc, rock_hi, gibtonite, telecrystal] {
        tile_classes.insert(
            rock,
            TileClass {
                dense: true,
                opaque: true,
                mineral_floor: Some(mined_floor),
                mineral_amount: 3,
                smoothing_flags: 1,
                smoothing_groups: vec![1],
                can_smooth_with: vec![1],
                base_icon_state: "rock".into(),
                image: 4,
                ancestors: vec![rock],
                ..Default::default()
            },
        );
    }
    tile_classes.insert(
        lava_turf,
        TileClass {
            gas: Some("o2=14;n2=23;TEMP=300".into()),
            smoothing_flags: 1,
            smoothing_groups: vec![2],
            can_smooth_with: vec![2],
            base_icon_state: "lava".into(),
            image: 5,
            ancestors: vec![lava_turf],
            ..Default::default()
        },
    );

    // Order with gibtonite BEFORE plasma on rock_vc to prove exact per-wall order preservation.
    let band_weights: [[u32; 3]; 9] = [
        [110, 80, 50], // iron
        [40, 40, 36],  // plasma
        [16, 20, 24],  // silver
        [16, 20, 24],  // titanium
        [8, 16, 24],   // gold
        [5, 12, 20],   // uranium
        [2, 6, 12],    // diamond
        [2, 4, 8],     // bsc
        [1, 2, 2],     // bananium
    ];
    let chances = [8u8, 12, 16];
    let mut walls = BTreeMap::new();
    let vc_profiles: [OreProfile; 3] = std::array::from_fn(|b| OreProfile {
        chance: chances[b],
        choices: vec![
            (OrePick::Mineral(200), band_weights[0][b]),
            (OrePick::SpecialTurf(gibtonite), 4),
            (OrePick::Mineral(201), band_weights[1][b]),
            (OrePick::Mineral(202), band_weights[2][b]),
            (OrePick::Mineral(203), band_weights[3][b]),
            (OrePick::Mineral(204), band_weights[4][b]),
            (OrePick::Mineral(205), band_weights[5][b]),
            (OrePick::Mineral(206), band_weights[6][b]),
            (OrePick::Mineral(207), band_weights[7][b]),
            (OrePick::Mineral(208), band_weights[8][b]),
            (OrePick::SpecialTurf(telecrystal), 3),
        ],
    });
    let hi_profiles: [OreProfile; 3] = std::array::from_fn(|b| OreProfile {
        chance: chances[b],
        choices: vec![
            (OrePick::Mineral(200), band_weights[0][b]),
            (OrePick::Mineral(201), band_weights[1][b]),
            (OrePick::Mineral(202), band_weights[2][b]),
            (OrePick::Mineral(203), band_weights[3][b]),
            (OrePick::Mineral(204), band_weights[4][b]),
            (OrePick::Mineral(205), band_weights[5][b]),
            (OrePick::Mineral(206), band_weights[6][b]),
            (OrePick::Mineral(207), band_weights[7][b]),
            (OrePick::Mineral(208), band_weights[8][b]),
            (OrePick::SpecialTurf(telecrystal), 5),
        ],
    });
    walls.insert(rock_vc, vc_profiles);
    walls.insert(rock_hi, hi_profiles);

    let terrain = PlanetSpec {
        v: 2,
        name: "/datum/planet/lava".into(),
        mountain_height: 0.5,
        perlin_zoom: 65.,
        heat_shares: vec![20., 20., 20., 5., 15., 20.],
        cave_heat_shares: vec![25., 25., 25., 25.],
        humidity_shares: vec![20., 20., 20., 20., 20.],
        ca: CaParams {
            initial_closed_chance: 45,
            iterations: 20,
            birth_limit: 4,
            death_limit: 3,
        },
        biomes: vec![
            BiomeSpec {
                key: biome_surf,
                open: vec![(basalt, 1)],
                closed: vec![],
            },
            BiomeSpec {
                key: biome_cave,
                open: vec![(basalt, 1)],
                closed: vec![(rock_vc, 10), (rock_hi, 1)],
            },
        ],
        overworld: vec![vec![0; 5]; 6],
        caves: vec![vec![1; 5]; 4],
    };

    let mut spec = PlanetSpecV2::new(terrain).unwrap();
    spec.ore = OreSpec { walls, minerals };
    spec.tile_classes = tile_classes;
    spec.dock_strip_rows = 54;
    spec.wide_docks = vec![
        Rect { x: 4, y: 4, width: 56, height: 40 },
        Rect { x: 63, y: 4, width: 56, height: 40 },
    ];
    spec.rivers = Some(RiverSpec {
        turf_type: lava_turf,
        node_count: 4,
        spread_chance: 25.,
        spread_loss: 11.,
        detour_chance: 20.,
        biomes: None,
    });
    spec.ruins = Pool {
        budget: 60.,
        minerals: 15.,
        entries: vec![
            Candidate {
                kind: ruin_a,
                group: "ash_walker".into(),
                width: 14,
                height: 14,
                cost: 20.,
                minerals: 0.,
                weight: 10.,
                duplicates: false,
                forced: true,
                unpickable: false,
                exclude: vec![ruin_b],
                linked: vec![ruin_c],
            },
            Candidate {
                kind: ruin_b,
                group: "cube".into(),
                width: 12,
                height: 12,
                cost: 15.,
                minerals: 5.,
                weight: 8.,
                duplicates: true,
                forced: false,
                unpickable: false,
                exclude: vec![],
                linked: vec![],
            },
            Candidate {
                kind: ruin_c,
                group: "seed_vault".into(),
                width: 10,
                height: 10,
                cost: 10.,
                minerals: 0.,
                weight: 6.,
                duplicates: false,
                forced: false,
                unpickable: false,
                exclude: vec![],
                linked: vec![],
            },
        ],
    };
    spec.structure_parents = BTreeMap::from([
        (rock_hell, vec![rock_hell]),
        (ladder, vec![ladder]),
        (tumor, vec![tumor]),
        (geyser, vec![geyser]),
        (mob_spawner_rand, vec![mob_spawner_rand]),
        (spawner_plan, vec![spawner_plan]),
        (spawner_legion, vec![spawner_legion, spawner_plan]),
        (spawner_goliath, vec![spawner_goliath, spawner_plan]),
    ]);
    spec.population.insert(
        biome_surf,
        BiomePopulation {
            flora: vec![],
            features: vec![
                (Spawn::Structure(rock_hell), 100),
                (Spawn::Ladder(ladder), 5),
                (Spawn::Structure(tumor), 1),
                (Spawn::Structure(geyser), 5),
            ],
            mobs: vec![
                (Spawn::Megafauna, 1),
                (Spawn::Type(mob_spawner_rand), 50),
                (Spawn::Spawner(spawner_plan), 1),
                (Spawn::Spawner(spawner_legion), 1),
                (Spawn::Spawner(spawner_goliath), 1),
            ],
            dangerous: vec![
                (Spawn::Spawner(spawner_plan), 1),
                (Spawn::Spawner(spawner_legion), 1),
                (Spawn::Spawner(spawner_goliath), 1),
            ],
            megafauna: vec![(bubblegum, 1), (colossus, 1)],
            flora_chance: 2.,
            feature_chance: 3.,
            mob_chance: 3.,
        },
    );
    spec.population.insert(
        biome_cave,
        BiomePopulation {
            flora: vec![],
            features: vec![
                (Spawn::Structure(rock_hell), 70),
                (Spawn::Structure(tumor), 1),
                (Spawn::Ladder(ladder), 15),
                (Spawn::Structure(geyser), 7),
            ],
            mobs: vec![
                (Spawn::Type(mob_spawner_rand), 40),
                (Spawn::Spawner(spawner_plan), 5),
                (Spawn::Spawner(spawner_legion), 5),
                (Spawn::Spawner(spawner_goliath), 5),
            ],
            dangerous: vec![
                (Spawn::Spawner(spawner_plan), 1),
                (Spawn::Spawner(spawner_legion), 1),
                (Spawn::Spawner(spawner_goliath), 1),
            ],
            megafauna: vec![],
            flora_chance: 2.,
            feature_chance: 2.,
            mob_chance: 3.,
        },
    );
    spec.bands = std::array::from_fn(|i| ZoneBand {
        mob_chance_mult: [1., 1.3, 1.6][i],
        mob_upgrade_prob: [0., 20., 40.][i],
        spawner_budget: 3,
        anomaly_budget: 1 + i as u16,
        megafauna_allowed: i != 0,
        anomalies: anomalies.clone(),
    });
    spec.level_specs = levels::defaults(&spec.terrain);

    let doc_json = r#"{
      "recipe": 1,
      "name": "/datum/planet/lava",
      "sizes": {"min": 123, "max": 510},
      "levels": ["surface"],
      "params": {
        "mountain_height": 0.5,
        "mob_chance_mult": [1, 1.3, 1.6],
        "mob_upgrade": [0, 20, 40],
        "ruin_budget": 60
      },
      "kinds": {"surface": "turfs"},
      "layers": {
        "fields": ["heat", "humidity", "height"],
        "masks": ["cave", "closed"],
        "tags": {
          "heat_band":  {"levels": ["surface"], "values": ["coldest", "cold", "warm", "temperate", "hot", "hottest"]},
          "cave_band":  {"levels": ["surface"], "values": ["coldest_cave", "cold_cave", "warm_cave", "hot_cave"]},
          "humid_band": {"levels": ["surface"], "values": ["lowest", "low", "medium", "high", "highest"]},
          "biome":      {"levels": ["surface"], "values": "biomes"}
        }
      },
      "areas": {
        "surface": "/area/overmap_encounter/planetoid/lava",
        "cave": "/area/overmap_encounter/planetoid/cave"
      },
      "biomes": {
        "lavaland": {
          "key": "/datum/biome/lavaland",
          "open": [["/turf/open/misc/asteroid/planetary_basalt/lava_land_surface", 1]],
          "features": {"chance": 3, "list": [
            ["/obj/structure/flora/rock/hell", 100],
            ["/obj/structure/ladder/cave", 5],
            ["/obj/structure/elite_tumor", 1],
            ["/obj/structure/geyser/random", 5]
          ]},
          "mobs": {"chance": 3, "list": [
            ["megafauna", 1],
            ["/obj/effect/spawner/random/lavaland_mob", 50],
            ["/obj/structure/spawner/planetary", 1],
            ["/obj/structure/spawner/planetary/legion", 1],
            ["/obj/structure/spawner/planetary/goliath", 1]
          ]},
          "dangerous": [
            ["/obj/structure/spawner/planetary", 1],
            ["/obj/structure/spawner/planetary/legion", 1],
            ["/obj/structure/spawner/planetary/goliath", 1]
          ],
          "megafauna": [
            ["/mob/living/simple_animal/hostile/megafauna/bubblegum", 1],
            ["/mob/living/simple_animal/hostile/megafauna/colossus", 1]
          ]
        },
        "cave_lavaland": {
          "key": "/datum/biome/cave/lavaland",
          "open": [["/turf/open/misc/asteroid/planetary_basalt/lava_land_surface", 1]],
          "closed": [
            ["/turf/closed/mineral/random/volcanic/voidcrew", 10],
            ["/turf/closed/mineral/random/high_chance/volcanic/voidcrew", 1]
          ],
          "features": {"chance": 2, "list": [
            ["/obj/structure/flora/rock/hell", 70],
            ["/obj/structure/elite_tumor", 1],
            ["/obj/structure/ladder/cave", 15],
            ["/obj/structure/geyser/random", 7]
          ]},
          "mobs": {"chance": 3, "list": [
            ["/obj/effect/spawner/random/lavaland_mob", 40],
            ["/obj/structure/spawner/planetary", 5],
            ["/obj/structure/spawner/planetary/legion", 5],
            ["/obj/structure/spawner/planetary/goliath", 5]
          ]},
          "dangerous": [
            ["/obj/structure/spawner/planetary", 1],
            ["/obj/structure/spawner/planetary/legion", 1],
            ["/obj/structure/spawner/planetary/goliath", 1]
          ]
        }
      },
      "stages": [
        {"stage": "classic_climate", "zoom": 65, "out": {"heat": "heat", "humidity": "humidity", "height": "height"}},
        {"stage": "automaton", "out": "closed", "fill": 45, "iterations": 20, "birth": 4, "death": 3},
        {"stage": "fields", "set": [["cave", "height > mountain_height"]]},
        {"stage": "bands", "out": "heat_band",  "field": "heat",     "shares": [20, 20, 20, 5, 15, 20]},
        {"stage": "bands", "out": "cave_band",  "field": "heat",     "shares": [25, 25, 25, 25]},
        {"stage": "bands", "out": "humid_band", "field": "humidity", "shares": [20, 20, 20, 20, 20]},
        {"stage": "biome", "out": "biome", "level": "surface", "rules": [
          {"when": "cave", "rows": "cave_band", "cols": "humid_band", "table": [
            ["cave_lavaland", "cave_lavaland", "cave_lavaland", "cave_lavaland", "cave_lavaland"],
            ["cave_lavaland", "cave_lavaland", "cave_lavaland", "cave_lavaland", "cave_lavaland"],
            ["cave_lavaland", "cave_lavaland", "cave_lavaland", "cave_lavaland", "cave_lavaland"],
            ["cave_lavaland", "cave_lavaland", "cave_lavaland", "cave_lavaland", "cave_lavaland"]
          ]},
          {"rows": "heat_band", "cols": "humid_band", "table": [
            ["lavaland", "lavaland", "lavaland", "lavaland", "lavaland"],
            ["lavaland", "lavaland", "lavaland", "lavaland", "lavaland"],
            ["lavaland", "lavaland", "lavaland", "lavaland", "lavaland"],
            ["lavaland", "lavaland", "lavaland", "lavaland", "lavaland"],
            ["lavaland", "lavaland", "lavaland", "lavaland", "lavaland"],
            ["lavaland", "lavaland", "lavaland", "lavaland", "lavaland"]
          ]}
        ]},
        {"stage": "terrain", "level": "surface", "biome": "biome", "closed": "closed", "cave": "cave", "areas": {"surface": "surface", "cave": "cave"}},
        {"stage": "ore", "level": "surface", "chance": [8, 12, 16],
         "profile": {
           "/obj/item/stack/ore/iron":              [110, 80, 50],
           "/obj/item/stack/ore/plasma":            [40, 40, 36],
           "/obj/item/stack/ore/silver":            [16, 20, 24],
           "/obj/item/stack/ore/titanium":          [16, 20, 24],
           "/obj/item/stack/ore/gold":              [8, 16, 24],
           "/obj/item/stack/ore/uranium":           [5, 12, 20],
           "/obj/item/stack/ore/diamond":           [2, 6, 12],
           "/obj/item/stack/ore/bluespace_crystal": [2, 4, 8],
           "/obj/item/stack/ore/bananium":          [1, 2, 2]
         },
         "spread": {"/obj/item/stack/ore/iron": 20, "/obj/item/stack/ore/plasma": 8, "/obj/item/stack/ore/silver": 5, "/obj/item/stack/ore/gold": 5, "/obj/item/stack/ore/titanium": 5, "/obj/item/stack/ore/uranium": 5},
         "amount": [1, 3],
         "walls": {
           "/turf/closed/mineral/random/volcanic/voidcrew": {
             "specials": [["/turf/closed/mineral/gibtonite/volcanic", 4], ["/turf/closed/mineral/telecrystal/volcanic", 3]],
             "order": [
               "/obj/item/stack/ore/iron",
               "/turf/closed/mineral/gibtonite/volcanic",
               "/obj/item/stack/ore/plasma",
               "/obj/item/stack/ore/silver",
               "/obj/item/stack/ore/titanium",
               "/obj/item/stack/ore/gold",
               "/obj/item/stack/ore/uranium",
               "/obj/item/stack/ore/diamond",
               "/obj/item/stack/ore/bluespace_crystal",
               "/obj/item/stack/ore/bananium",
               "/turf/closed/mineral/telecrystal/volcanic"
             ]
           },
           "/turf/closed/mineral/random/high_chance/volcanic/voidcrew": {
             "specials": [["/turf/closed/mineral/telecrystal/volcanic", 5]]
           }
         }},
        {"stage": "dock_strip", "level": "surface", "rows": 54, "berths": [
          {"name": "primary", "x": 4, "y": 4, "width": 56, "height": 40},
          {"name": "secondary", "x": 63, "y": 4, "width": 56, "height": 40}
        ]},
        {"stage": "ruins", "level": "surface", "theme": "lava", "budget": "ruin_budget", "mineral_budget": 15, "tries": 100, "margin": 22, "templates": [
          {"type": "/datum/map_template/ruin/lavaland/ash_walker", "id": "ash_walker", "width": 14, "height": 14, "cost": 20, "mineral_cost": 0, "weight": 10, "duplicates": 0, "forced": 1, "unpickable": 0, "exclude": ["/datum/map_template/ruin/lavaland/cube"], "linked": ["/datum/map_template/ruin/lavaland/seed_vault"]},
          {"type": "/datum/map_template/ruin/lavaland/cube", "id": "cube", "width": 12, "height": 12, "cost": 15, "mineral_cost": 5, "weight": 8, "duplicates": 1, "forced": 0, "unpickable": 0, "exclude": [], "linked": []},
          {"type": "/datum/map_template/ruin/lavaland/seed_vault", "id": "seed_vault", "width": 10, "height": 10, "cost": 10, "mineral_cost": 0, "weight": 6, "duplicates": 0, "forced": 0, "unpickable": 0, "exclude": [], "linked": []}
        ]},
        {"stage": "rivers", "level": "surface", "turf": "/turf/open/lava/smooth/lava_land_surface/planetary", "nodes": 4, "spread": 25, "loss": 11, "detour": 20},
        {"stage": "scatter", "level": "surface", "order": "scan",
         "where": "not river and kind in biome.open",
         "rolls": [
           {"chance": "biome.flora.chance", "pick": "biome.flora.list", "as": "object"},
           {"chance": "biome.features.chance", "pick": "biome.features.list", "as": "object", "unique_within": 7,
            "never": ["/obj/structure/ladder"], "hand_over": {"parent": "/obj/structure/spawner", "to": "spawners"}}
         ]},
        {"stage": "fauna", "level": "surface", "mode": "classic",
         "where": "not river and kind in biome.open and not placed",
         "chance": "biome.mobs.chance * mob_chance_mult", "pick": "biome.mobs.list",
         "upgrade": {"chance": "mob_upgrade", "pick": "biome.dangerous"},
         "megafauna": {"marker": "megafauna", "bands": [1, 2], "rerolls": 10, "pick": "biome.megafauna", "max": 1},
         "spawners": {"parent": "/obj/structure/spawner", "budget": [3, 3, 3], "spacing": 24},
         "anomalies": {"budget": [1, 2, 3], "spacing": 20, "tries": 400, "list": [
           ["/obj/effect/anomaly/flux/planetary", 25], ["/obj/effect/anomaly/grav/planetary", 25],
           ["/obj/effect/anomaly/hallucination/planetary", 25], ["/obj/effect/anomaly/pyro/planetary", 25],
           ["/obj/effect/anomaly/bioscrambler/planetary", 12], ["/obj/effect/anomaly/ectoplasm/planetary", 12],
           ["/obj/effect/anomaly/dimensional/planetary", 12], ["/obj/effect/anomaly/bluespace/planetary", 5],
           ["/obj/effect/anomaly/bhole/planetary", 5]
         ]},
         "avoid": "no_ruin"}
      ]
    }"#
    .into();

    Fixture {
        name: "lava",
        spec,
        doc_json,
        paths,
        mineral_scans,
        ladders: vec![ladder],
        spawners: vec![spawner_plan, spawner_legion, spawner_goliath],
        structures: vec![rock_hell, tumor, geyser],
        levels: 1,
    }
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

fn snow_fixture(levels_count: u8) -> Fixture {
    let snow_floor = 100u32;
    let dirt_snow = 101;
    let ice_turf = 102;
    let mined_snow = 103;
    let rock_snow = 104;
    let gibtonite_ice = 105;
    let glacial = 106;
    let plasma_river = 107;

    let area_ice = 120u32;
    let area_cave = 121;

    let b_arctic = 140u32;
    let b_snow = 141;
    let b_icey = 142;
    let b_forest = 143;
    let b_cave_snow = 144;
    let b_cave_ice = 145;
    let b_cave_thawed = 146;

    let pine_tree = 150u32;
    let ice_rock = 151;
    let ladder = 152;
    let geyser = 153;
    let ice_mob = 154;
    let spawner_ice = 155;
    let wendigo = 160;
    let stairs_stone = 170;

    let ruin_a = 180u32;
    let ruin_b = 181;

    let mut paths = BTreeMap::from([
        ("/turf/open/misc/asteroid/snow/breathable".into(), (10u8, snow_floor)),
        ("/turf/open/misc/dirt/snow".into(), (10, dirt_snow)),
        ("/turf/open/misc/ice".into(), (10, ice_turf)),
        ("/turf/open/misc/asteroid/snow/icemoon/breathable".into(), (10, mined_snow)),
        ("/turf/closed/mineral/random/snow".into(), (10, rock_snow)),
        ("/turf/closed/mineral/gibtonite/ice/icemoon".into(), (10, gibtonite_ice)),
        ("/turf/closed/mineral/glacial".into(), (10, glacial)),
        ("/turf/open/lava/plasma/planetary".into(), (10, plasma_river)),
        ("/area/overmap_encounter/planetoid/ice".into(), (11, area_ice)),
        ("/area/overmap_encounter/planetoid/cave".into(), (11, area_cave)),
        ("/datum/biome/arctic".into(), (32, b_arctic)),
        ("/datum/biome/snow".into(), (32, b_snow)),
        ("/datum/biome/icey".into(), (32, b_icey)),
        ("/datum/biome/snow/forest".into(), (32, b_forest)),
        ("/datum/biome/cave/snow".into(), (32, b_cave_snow)),
        ("/datum/biome/cave/snow/ice".into(), (32, b_cave_ice)),
        ("/datum/biome/cave/snow/thawed".into(), (32, b_cave_thawed)),
        ("/obj/structure/flora/tree/pine".into(), (9, pine_tree)),
        ("/obj/structure/flora/rock/icy".into(), (9, ice_rock)),
        ("/obj/structure/ladder/cave".into(), (9, ladder)),
        ("/obj/structure/geyser/random".into(), (9, geyser)),
        ("/obj/effect/spawner/random/icemoon_mob".into(), (9, ice_mob)),
        ("/obj/structure/spawner/planetary/ice".into(), (9, spawner_ice)),
        ("/mob/living/simple_animal/hostile/megafauna/wendigo".into(), (8, wendigo)),
        ("/obj/structure/stairs/stone".into(), (9, stairs_stone)),
        ("/datum/map_template/ruin/icemoon/outpost".into(), (32, ruin_a)),
        ("/datum/map_template/ruin/icemoon/camp".into(), (32, ruin_b)),
    ]);
    let mut mineral_scans = BTreeMap::new();
    let (minerals, anomalies) = common_ore_and_anomalies(&mut paths, &mut mineral_scans);

    let mut tile_classes = BTreeMap::new();
    for floor in [snow_floor, dirt_snow, ice_turf, mined_snow] {
        tile_classes.insert(
            floor,
            TileClass {
                gas: Some("o2=22;n2=82;TEMP=180".into()),
                base_icon_state: "snow".into(),
                image: 1,
                ancestors: vec![floor],
                ..Default::default()
            },
        );
    }
    for rock in [rock_snow, gibtonite_ice, glacial] {
        tile_classes.insert(
            rock,
            TileClass {
                dense: true,
                opaque: true,
                mineral_floor: Some(mined_snow),
                mineral_amount: 3,
                smoothing_flags: 1,
                smoothing_groups: vec![1],
                can_smooth_with: vec![1],
                base_icon_state: "snowrock".into(),
                image: 4,
                ancestors: vec![rock],
                ..Default::default()
            },
        );
    }
    tile_classes.insert(
        plasma_river,
        TileClass {
            gas: Some("o2=22;n2=82;TEMP=180".into()),
            smoothing_flags: 1,
            smoothing_groups: vec![2],
            can_smooth_with: vec![2],
            base_icon_state: "plasma".into(),
            image: 5,
            ancestors: vec![plasma_river],
            ..Default::default()
        },
    );

    let band_weights: [[u32; 3]; 9] = [
        [110, 80, 50],
        [40, 40, 36],
        [16, 20, 24],
        [16, 20, 24],
        [8, 16, 24],
        [5, 12, 20],
        [2, 6, 12],
        [2, 4, 8],
        [1, 2, 2],
    ];
    let chances = [8u8, 12, 16];
    let snow_profiles: [OreProfile; 3] = std::array::from_fn(|b| OreProfile {
        chance: chances[b],
        choices: vec![
            (OrePick::Mineral(200), band_weights[0][b]),
            (OrePick::Mineral(201), band_weights[1][b]),
            (OrePick::Mineral(202), band_weights[2][b]),
            (OrePick::Mineral(203), band_weights[3][b]),
            (OrePick::Mineral(204), band_weights[4][b]),
            (OrePick::Mineral(205), band_weights[5][b]),
            (OrePick::Mineral(206), band_weights[6][b]),
            (OrePick::Mineral(207), band_weights[7][b]),
            (OrePick::Mineral(208), band_weights[8][b]),
            (OrePick::SpecialTurf(gibtonite_ice), 4),
            (OrePick::SpecialTurf(glacial), 5),
        ],
    });
    let mut walls = BTreeMap::new();
    walls.insert(rock_snow, snow_profiles);

    let terrain = PlanetSpec {
        v: 2,
        name: if levels_count > 1 { "/datum/planet/snow/deep" } else { "/datum/planet/snow" }.into(),
        mountain_height: 0.40,
        perlin_zoom: 55.,
        heat_shares: vec![20., 20., 20., 5., 15., 20.],
        cave_heat_shares: vec![25., 25., 25., 25.],
        humidity_shares: vec![20., 20., 20., 20., 20.],
        ca: CaParams {
            initial_closed_chance: 45,
            iterations: 20,
            birth_limit: 4,
            death_limit: 3,
        },
        biomes: vec![
            BiomeSpec { key: b_arctic, open: vec![(snow_floor, 4), (ice_turf, 1)], closed: vec![] },
            BiomeSpec { key: b_snow, open: vec![(snow_floor, 1)], closed: vec![] },
            BiomeSpec { key: b_icey, open: vec![(ice_turf, 3), (snow_floor, 1)], closed: vec![] },
            BiomeSpec { key: b_forest, open: vec![(snow_floor, 2), (dirt_snow, 1)], closed: vec![] },
            BiomeSpec { key: b_cave_snow, open: vec![(snow_floor, 1)], closed: vec![(rock_snow, 1)] },
            BiomeSpec { key: b_cave_ice, open: vec![(ice_turf, 1)], closed: vec![(rock_snow, 1)] },
            BiomeSpec { key: b_cave_thawed, open: vec![(dirt_snow, 1)], closed: vec![(rock_snow, 1)] },
        ],
        overworld: vec![
            vec![0, 1, 2, 2, 1],
            vec![0, 0, 1, 1, 2],
            vec![3, 3, 1, 1, 2],
            vec![1, 3, 3, 3, 1],
            vec![1, 3, 3, 1, 1],
            vec![3, 3, 3, 3, 3],
        ],
        caves: vec![
            vec![4, 4, 4, 4, 5],
            vec![4, 4, 4, 5, 5],
            vec![4, 4, 6, 6, 4],
            vec![6, 6, 6, 6, 6],
        ],
    };

    let mut spec = PlanetSpecV2::new(terrain).unwrap();
    spec.ore = OreSpec { walls, minerals };
    spec.tile_classes = tile_classes;
    spec.dock_strip_rows = 54;
    if levels_count == 1 {
        spec.wide_docks = vec![
            Rect { x: 4, y: 4, width: 56, height: 40 },
            Rect { x: 63, y: 4, width: 56, height: 40 },
        ];
    }
    spec.rivers = Some(RiverSpec {
        turf_type: plasma_river,
        node_count: 4,
        spread_chance: 25.,
        spread_loss: 11.,
        detour_chance: 20.,
        biomes: None,
    });
    spec.ruins = Pool {
        budget: 40.,
        minerals: 15.,
        entries: vec![
            Candidate {
                kind: ruin_a,
                group: "outpost".into(),
                width: 14,
                height: 14,
                cost: 15.,
                minerals: 0.,
                weight: 10.,
                duplicates: false,
                forced: true,
                unpickable: false,
                exclude: vec![],
                linked: vec![],
            },
            Candidate {
                kind: ruin_b,
                group: "camp".into(),
                width: 10,
                height: 10,
                cost: 10.,
                minerals: 5.,
                weight: 8.,
                duplicates: true,
                forced: false,
                unpickable: false,
                exclude: vec![],
                linked: vec![],
            },
        ],
    };
    spec.structure_parents = BTreeMap::from([
        (pine_tree, vec![pine_tree]),
        (ice_rock, vec![ice_rock]),
        (ladder, vec![ladder]),
        (geyser, vec![geyser]),
        (ice_mob, vec![ice_mob]),
        (spawner_ice, vec![spawner_ice]),
    ]);
    let base_surface_pop = BiomePopulation {
        flora: vec![(Spawn::Structure(pine_tree), 20)],
        features: vec![(Spawn::Structure(ice_rock), 80), (Spawn::Ladder(ladder), 5), (Spawn::Structure(geyser), 4)],
        mobs: vec![(Spawn::Megafauna, 1), (Spawn::Type(ice_mob), 40), (Spawn::Spawner(spawner_ice), 2)],
        dangerous: vec![(Spawn::Spawner(spawner_ice), 1)],
        megafauna: vec![(wendigo, 1)],
        flora_chance: 4.,
        feature_chance: 2.,
        mob_chance: 3.,
    };
    for &bk in &[b_arctic, b_snow, b_icey, b_forest] {
        spec.population.insert(bk, base_surface_pop.clone());
    }
    let cave_pop = BiomePopulation {
        flora: vec![],
        features: vec![(Spawn::Structure(ice_rock), 60), (Spawn::Ladder(ladder), 10)],
        mobs: vec![(Spawn::Type(ice_mob), 30), (Spawn::Spawner(spawner_ice), 3)],
        dangerous: vec![(Spawn::Spawner(spawner_ice), 1)],
        megafauna: vec![],
        flora_chance: 2.,
        feature_chance: 2.,
        mob_chance: 3.,
    };
    for &bk in &[b_cave_snow, b_cave_ice, b_cave_thawed] {
        spec.population.insert(bk, cave_pop.clone());
    }
    spec.bands = std::array::from_fn(|i| ZoneBand {
        mob_chance_mult: [1., 1.3, 1.6][i],
        mob_upgrade_prob: [0., 20., 40.][i],
        spawner_budget: 3,
        anomaly_budget: 1 + i as u16,
        megafauna_allowed: i != 0,
        anomalies: anomalies.clone(),
    });
    spec.level_specs = levels::defaults(&spec.terrain);
    if levels_count > 1 {
        spec.level_specs[0].links_down = 3;
        spec.level_specs[0].link_spacing = 16;
        spec.level_specs[0].link_type = Some(stairs_stone);
        spec.level_specs[1].links_down = 2;
        spec.level_specs[1].link_spacing = 16;
        spec.level_specs[1].link_type = Some(stairs_stone);
    }

    let level_ids_json = if levels_count > 1 {
        r#"["surface", "caverns", "deep"]"#
    } else {
        r#"["surface"]"#
    };
    let kinds_json = if levels_count > 1 {
        r#"{"surface": "turfs", "caverns": "turfs", "deep": "turfs"}"#
    } else {
        r#"{"surface": "turfs"}"#
    };
    let dock_surface = if levels_count == 1 {
        r#"{"stage": "dock_strip", "level": "surface", "rows": 54, "berths": [{"name": "primary", "x": 4, "y": 4, "width": 56, "height": 40}, {"name": "secondary", "x": 63, "y": 4, "width": 56, "height": 40}]}"#
    } else {
        r#"{"stage": "dock_strip", "level": "surface", "rows": 54}"#
    };
    let repair_field = if levels_count > 1 { r#", "repair": 1"# } else { "" };
    let ore_body = r#""chance": [8, 12, 16],
         "profile": {
           "/obj/item/stack/ore/iron": [110, 80, 50],
           "/obj/item/stack/ore/plasma": [40, 40, 36],
           "/obj/item/stack/ore/silver": [16, 20, 24],
           "/obj/item/stack/ore/titanium": [16, 20, 24],
           "/obj/item/stack/ore/gold": [8, 16, 24],
           "/obj/item/stack/ore/uranium": [5, 12, 20],
           "/obj/item/stack/ore/diamond": [2, 6, 12],
           "/obj/item/stack/ore/bluespace_crystal": [2, 4, 8],
           "/obj/item/stack/ore/bananium": [1, 2, 2]
         },
         "spread": {"/obj/item/stack/ore/iron": 20, "/obj/item/stack/ore/plasma": 8, "/obj/item/stack/ore/silver": 5, "/obj/item/stack/ore/gold": 5, "/obj/item/stack/ore/titanium": 5, "/obj/item/stack/ore/uranium": 5},
         "amount": [1, 3],
         "walls": {"/turf/closed/mineral/random/snow": {"specials": [["/turf/closed/mineral/gibtonite/ice/icemoon", 4], ["/turf/closed/mineral/glacial", 5]]}}"#;
    let cave_table_json = r#"[["cave_snow","cave_snow","cave_snow","cave_snow","cave_ice"],["cave_snow","cave_snow","cave_snow","cave_ice","cave_ice"],["cave_snow","cave_snow","cave_thawed","cave_thawed","cave_snow"],["cave_thawed","cave_thawed","cave_thawed","cave_thawed","cave_thawed"]]"#;
    let pop_stages = |lv: &str| {
        format!(
            r#"{{"stage": "scatter", "level": "{lv}", "order": "scan", "where": "not river and kind in biome.open",
         "rolls": [
           {{"chance": "biome.flora.chance", "pick": "biome.flora.list", "as": "object"}},
           {{"chance": "biome.features.chance", "pick": "biome.features.list", "as": "object", "unique_within": 7, "never": ["/obj/structure/ladder"], "hand_over": {{"parent": "/obj/structure/spawner", "to": "spawners"}}}}
         ]}},
        {{"stage": "fauna", "level": "{lv}", "mode": "classic", "where": "not river and kind in biome.open and not placed",
         "chance": "biome.mobs.chance * mob_chance_mult", "pick": "biome.mobs.list",
         "upgrade": {{"chance": "mob_upgrade", "pick": "biome.dangerous"}},
         "megafauna": {{"marker": "megafauna", "bands": [1, 2], "rerolls": 10, "pick": "biome.megafauna", "max": 1}},
         "spawners": {{"parent": "/obj/structure/spawner", "budget": [3, 3, 3], "spacing": 24}},
         "anomalies": {{"budget": [1, 2, 3], "spacing": 20, "tries": 400, "list": [
           ["/obj/effect/anomaly/flux/planetary", 25], ["/obj/effect/anomaly/grav/planetary", 25],
           ["/obj/effect/anomaly/hallucination/planetary", 25], ["/obj/effect/anomaly/pyro/planetary", 25],
           ["/obj/effect/anomaly/bioscrambler/planetary", 12], ["/obj/effect/anomaly/ectoplasm/planetary", 12],
           ["/obj/effect/anomaly/dimensional/planetary", 12], ["/obj/effect/anomaly/bluespace/planetary", 5],
           ["/obj/effect/anomaly/bhole/planetary", 5]
         ]}},
         "avoid": "no_ruin"}}"#
        )
    };
    let extra_depths = if levels_count > 1 {
        format!(
            r#",
        {{"stage": "classic_climate", "level": "caverns", "zoom": 55, "out": {{"heat": "heat", "humidity": "humidity", "height": "height"}}}},
        {{"stage": "automaton", "level": "caverns", "out": "closed", "fill": 50, "iterations": 20, "birth": 4, "death": 3}},
        {{"stage": "fields", "level": "caverns", "set": [["cave", 1]]}},
        {{"stage": "bands", "level": "caverns", "out": "heat_band", "field": "heat", "shares": [20, 20, 20, 5, 15, 20]}},
        {{"stage": "bands", "level": "caverns", "out": "cave_band", "field": "heat", "shares": [25, 25, 25, 25]}},
        {{"stage": "bands", "level": "caverns", "out": "humid_band", "field": "humidity", "shares": [20, 20, 20, 20, 20]}},
        {{"stage": "biome", "level": "caverns", "out": "biome", "rules": [{{"rows": "cave_band", "cols": "humid_band", "table": {cave_table_json}}}]}},
        {{"stage": "terrain", "level": "caverns", "biome": "biome", "closed": "closed", "cave": "cave", "areas": {{"surface": "surface", "cave": "cave"}}}},
        {{"stage": "ore", "level": "caverns", {ore_body}}},
        {{"stage": "dock_strip", "level": "caverns", "rows": 0}},
        {{"stage": "classic_climate", "level": "deep", "zoom": 55, "out": {{"heat": "heat", "humidity": "humidity", "height": "height"}}}},
        {{"stage": "automaton", "level": "deep", "out": "closed", "fill": 55, "iterations": 20, "birth": 4, "death": 3}},
        {{"stage": "fields", "level": "deep", "set": [["cave", 1]]}},
        {{"stage": "bands", "level": "deep", "out": "heat_band", "field": "heat", "shares": [20, 20, 20, 5, 15, 20]}},
        {{"stage": "bands", "level": "deep", "out": "cave_band", "field": "heat", "shares": [25, 25, 25, 25]}},
        {{"stage": "bands", "level": "deep", "out": "humid_band", "field": "humidity", "shares": [20, 20, 20, 20, 20]}},
        {{"stage": "biome", "level": "deep", "out": "biome", "rules": [{{"rows": "cave_band", "cols": "humid_band", "table": {cave_table_json}}}]}},
        {{"stage": "terrain", "level": "deep", "biome": "biome", "closed": "closed", "cave": "cave", "areas": {{"surface": "surface", "cave": "cave"}}}},
        {{"stage": "ore", "level": "deep", {ore_body}}},
        {{"stage": "dock_strip", "level": "deep", "rows": 0}},
        {{"stage": "level_links", "levels": [
          {{"level": "surface", "links_down": 3, "link_spacing": 16, "link_type": "/obj/structure/stairs/stone"}},
          {{"level": "caverns", "links_down": 2, "link_spacing": 16, "link_type": "/obj/structure/stairs/stone"}},
          {{"level": "deep", "links_down": 2, "link_spacing": 12}}
        ]}},
        {},
        {},
        {}"#,
            pop_stages("surface"),
            pop_stages("caverns"),
            pop_stages("deep")
        )
    } else {
        format!(", {}", pop_stages("surface"))
    };

    let doc_json = format!(
        r#"{{
      "recipe": 1,
      "name": "{name}",
      "sizes": {{"min": 123, "max": 510}},
      "levels": {level_ids_json},
      "params": {{"mountain_height": 0.4, "mob_chance_mult": [1, 1.3, 1.6], "mob_upgrade": [0, 20, 40], "ruin_budget": 40}},
      "kinds": {kinds_json},
      "layers": {{
        "fields": ["heat", "humidity", "height"],
        "masks": ["cave", "closed"],
        "tags": {{
          "heat_band":  {{"levels": {level_ids_json}, "values": ["coldest", "cold", "warm", "temperate", "hot", "hottest"]}},
          "cave_band":  {{"levels": {level_ids_json}, "values": ["coldest_cave", "cold_cave", "warm_cave", "hot_cave"]}},
          "humid_band": {{"levels": {level_ids_json}, "values": ["lowest", "low", "medium", "high", "highest"]}},
          "biome":      {{"levels": {level_ids_json}, "values": "biomes"}}
        }}
      }},
      "areas": {{"surface": "/area/overmap_encounter/planetoid/ice", "cave": "/area/overmap_encounter/planetoid/cave"}},
      "biomes": {{
        "arctic": {{
          "key": "/datum/biome/arctic",
          "open": [["/turf/open/misc/asteroid/snow/breathable", 4], ["/turf/open/misc/ice", 1]],
          "flora": {{"chance": 4, "list": [["/obj/structure/flora/tree/pine", 20]]}},
          "features": {{"chance": 2, "list": [["/obj/structure/flora/rock/icy", 80], ["/obj/structure/ladder/cave", 5], ["/obj/structure/geyser/random", 4]]}},
          "mobs": {{"chance": 3, "list": [["megafauna", 1], ["/obj/effect/spawner/random/icemoon_mob", 40], ["/obj/structure/spawner/planetary/ice", 2]]}},
          "dangerous": [["/obj/structure/spawner/planetary/ice", 1]],
          "megafauna": [["/mob/living/simple_animal/hostile/megafauna/wendigo", 1]]
        }},
        "snow": {{"key": "/datum/biome/snow", "inherit": "arctic", "open": [["/turf/open/misc/asteroid/snow/breathable", 1]]}},
        "icey": {{"key": "/datum/biome/icey", "inherit": "arctic", "open": [["/turf/open/misc/ice", 3], ["/turf/open/misc/asteroid/snow/breathable", 1]]}},
        "forest": {{"key": "/datum/biome/snow/forest", "inherit": "arctic", "open": [["/turf/open/misc/asteroid/snow/breathable", 2], ["/turf/open/misc/dirt/snow", 1]]}},
        "cave_snow": {{
          "key": "/datum/biome/cave/snow",
          "open": [["/turf/open/misc/asteroid/snow/breathable", 1]],
          "closed": [["/turf/closed/mineral/random/snow", 1]],
          "features": {{"chance": 2, "list": [["/obj/structure/flora/rock/icy", 60], ["/obj/structure/ladder/cave", 10]]}},
          "mobs": {{"chance": 3, "list": [["/obj/effect/spawner/random/icemoon_mob", 30], ["/obj/structure/spawner/planetary/ice", 3]]}},
          "dangerous": [["/obj/structure/spawner/planetary/ice", 1]]
        }},
        "cave_ice": {{"key": "/datum/biome/cave/snow/ice", "inherit": "cave_snow", "open": [["/turf/open/misc/ice", 1]]}},
        "cave_thawed": {{"key": "/datum/biome/cave/snow/thawed", "inherit": "cave_snow", "open": [["/turf/open/misc/dirt/snow", 1]]}}
      }},
      "stages": [
        {{"stage": "classic_climate", "level": "surface", "zoom": 55, "out": {{"heat": "heat", "humidity": "humidity", "height": "height"}}}},
        {{"stage": "automaton", "level": "surface", "out": "closed", "fill": 45, "iterations": 20, "birth": 4, "death": 3}},
        {{"stage": "fields", "level": "surface", "set": [["cave", "height > mountain_height"]]}},
        {{"stage": "bands", "level": "surface", "out": "heat_band", "field": "heat", "shares": [20, 20, 20, 5, 15, 20]}},
        {{"stage": "bands", "level": "surface", "out": "cave_band", "field": "heat", "shares": [25, 25, 25, 25]}},
        {{"stage": "bands", "level": "surface", "out": "humid_band", "field": "humidity", "shares": [20, 20, 20, 20, 20]}},
        {{"stage": "biome", "level": "surface", "out": "biome", "rules": [
          {{"when": "cave", "rows": "cave_band", "cols": "humid_band", "table": {cave_table_json}}},
          {{"rows": "heat_band", "cols": "humid_band", "table": [
            ["arctic","snow","icey","icey","snow"],
            ["arctic","arctic","snow","snow","icey"],
            ["forest","forest","snow","snow","icey"],
            ["snow","forest","forest","forest","snow"],
            ["snow","forest","forest","snow","snow"],
            ["forest","forest","forest","forest","forest"]
          ]}}
        ]}},
        {{"stage": "terrain", "level": "surface", "biome": "biome", "closed": "closed", "cave": "cave", "areas": {{"surface": "surface", "cave": "cave"}}}},
        {{"stage": "ore", "level": "surface", {ore_body}}},
        {dock_surface},
        {{"stage": "ruins", "level": "surface", "theme": "ice", "budget": "ruin_budget", "mineral_budget": 15, "tries": 100, "margin": 22{repair_field}, "templates": [
          {{"type": "/datum/map_template/ruin/icemoon/outpost", "id": "outpost", "width": 14, "height": 14, "cost": 15, "mineral_cost": 0, "weight": 10, "duplicates": 0, "forced": 1, "unpickable": 0, "exclude": [], "linked": []}},
          {{"type": "/datum/map_template/ruin/icemoon/camp", "id": "camp", "width": 10, "height": 10, "cost": 10, "mineral_cost": 5, "weight": 8, "duplicates": 1, "forced": 0, "unpickable": 0, "exclude": [], "linked": []}}
        ]}},
        {{"stage": "rivers", "level": "surface", "turf": "/turf/open/lava/plasma/planetary", "nodes": 4, "spread": 25, "loss": 11, "detour": 20}}{extra_depths}
      ]
    }}"#,
        name = if levels_count > 1 { "/datum/planet/snow/deep" } else { "/datum/planet/snow" },
    );

    Fixture {
        name: if levels_count > 1 { "snow_deep" } else { "snow" },
        spec,
        doc_json,
        paths,
        mineral_scans,
        ladders: vec![ladder],
        spawners: vec![spawner_ice],
        structures: vec![pine_tree, ice_rock, geyser],
        levels: levels_count,
    }
}

#[test]
fn snow_classic_recipe_matches_planet_define() {
    snow_fixture(1).verify(&[123, 255, 510], SEEDS_FAST, false);
}

#[test]
fn snow_deep_classic_recipe_matches_planet_define() {
    snow_fixture(3).verify(&[123, 255], SEEDS_FAST, false);
}

#[test]
#[ignore]
fn proof_snow_20x3() {
    snow_fixture(1).verify(&[123, 255, 510], SEEDS_FULL, true);
}

#[test]
#[ignore]
fn proof_snow_deep_20x3() {
    snow_fixture(3).verify(&[123, 255], SEEDS_FULL, true);
}

fn beach_fixture() -> Fixture {
    let grass = 100u32;
    let sand = 101;
    let sand_dense = 102;
    let water = 103;
    let deep_water = 104;
    let wood = 105;
    let mined_floor = 106;
    let rock_beach = 107;
    let gibtonite = 108;

    let area_beach = 120u32;
    let area_cave = 121;

    let b_grass = 140u32;
    let b_beach = 141;
    let b_ocean = 142;
    let b_deep = 143;
    let b_cave = 144;
    let b_cove = 145;
    let b_magic = 146;

    let palm = 150u32;
    let shell = 151;
    let ladder = 152;
    let crab_mob = 153;
    let spawner_beach = 154;

    let ruin_a = 180u32;
    let ruin_b = 181;

    let mut paths = BTreeMap::from([
        ("/turf/open/misc/grass/planet".into(), (10u8, grass)),
        ("/turf/open/misc/asteroid/sand/beach".into(), (10, sand)),
        ("/turf/open/misc/asteroid/sand/beach/dense".into(), (10, sand_dense)),
        ("/turf/open/water/beach".into(), (10, water)),
        ("/turf/open/water/beach/deep".into(), (10, deep_water)),
        ("/turf/open/floor/wood/yew".into(), (10, wood)),
        ("/turf/open/misc/asteroid".into(), (10, mined_floor)),
        ("/turf/closed/mineral/random/beach".into(), (10, rock_beach)),
        ("/turf/closed/mineral/gibtonite".into(), (10, gibtonite)),
        ("/area/overmap_encounter/planetoid/beach".into(), (11, area_beach)),
        ("/area/overmap_encounter/planetoid/cave".into(), (11, area_cave)),
        ("/datum/biome/grass".into(), (32, b_grass)),
        ("/datum/biome/beach".into(), (32, b_beach)),
        ("/datum/biome/ocean".into(), (32, b_ocean)),
        ("/datum/biome/ocean/deep".into(), (32, b_deep)),
        ("/datum/biome/cave/beach".into(), (32, b_cave)),
        ("/datum/biome/cave/beach/cove".into(), (32, b_cove)),
        ("/datum/biome/cave/beach/magical".into(), (32, b_magic)),
        ("/obj/structure/flora/tree/palm".into(), (9, palm)),
        ("/obj/structure/flora/rock/beach".into(), (9, shell)),
        ("/obj/structure/ladder/cave".into(), (9, ladder)),
        ("/obj/effect/spawner/random/beach_mob".into(), (9, crab_mob)),
        ("/obj/structure/spawner/planetary/beach".into(), (9, spawner_beach)),
        ("/datum/map_template/ruin/beach/hut".into(), (32, ruin_a)),
        ("/datum/map_template/ruin/beach/pier".into(), (32, ruin_b)),
    ]);
    let mut mineral_scans = BTreeMap::new();
    let (minerals, anomalies) = common_ore_and_anomalies(&mut paths, &mut mineral_scans);

    let mut tile_classes = BTreeMap::new();
    for floor in [grass, sand, sand_dense, water, deep_water, wood, mined_floor] {
        tile_classes.insert(
            floor,
            TileClass {
                gas: Some("o2=22;n2=82;TEMP=293".into()),
                base_icon_state: "sand".into(),
                image: 1,
                ancestors: vec![floor],
                ..Default::default()
            },
        );
    }
    for rock in [rock_beach, gibtonite] {
        tile_classes.insert(
            rock,
            TileClass {
                dense: true,
                opaque: true,
                mineral_floor: Some(mined_floor),
                mineral_amount: 3,
                smoothing_flags: 1,
                smoothing_groups: vec![1],
                can_smooth_with: vec![1],
                base_icon_state: "rock".into(),
                image: 4,
                ancestors: vec![rock],
                ..Default::default()
            },
        );
    }

    let band_weights: [[u32; 3]; 9] = [
        [110, 80, 50], [40, 40, 36], [16, 20, 24], [16, 20, 24],
        [8, 16, 24], [5, 12, 20], [2, 6, 12], [2, 4, 8], [1, 2, 2],
    ];
    let chances = [8u8, 12, 16];
    let beach_profiles: [OreProfile; 3] = std::array::from_fn(|b| OreProfile {
        chance: chances[b],
        choices: vec![
            (OrePick::Mineral(200), band_weights[0][b]),
            (OrePick::Mineral(201), band_weights[1][b]),
            (OrePick::Mineral(202), band_weights[2][b]),
            (OrePick::Mineral(203), band_weights[3][b]),
            (OrePick::Mineral(204), band_weights[4][b]),
            (OrePick::Mineral(205), band_weights[5][b]),
            (OrePick::Mineral(206), band_weights[6][b]),
            (OrePick::Mineral(207), band_weights[7][b]),
            (OrePick::Mineral(208), band_weights[8][b]),
            (OrePick::SpecialTurf(gibtonite), 4),
        ],
    });
    let mut walls = BTreeMap::new();
    walls.insert(rock_beach, beach_profiles);

    let terrain = PlanetSpec {
        v: 2,
        name: "/datum/planet/beach".into(),
        mountain_height: 0.95,
        perlin_zoom: 75.,
        heat_shares: vec![20., 20., 20., 5., 15., 20.],
        cave_heat_shares: vec![25., 25., 25., 25.],
        humidity_shares: vec![20., 20., 20., 20., 20.],
        ca: CaParams { initial_closed_chance: 45, iterations: 20, birth_limit: 4, death_limit: 3 },
        biomes: vec![
            BiomeSpec { key: b_grass, open: vec![(grass, 1)], closed: vec![] },
            BiomeSpec { key: b_beach, open: vec![(sand, 3), (sand_dense, 1)], closed: vec![] },
            BiomeSpec { key: b_ocean, open: vec![(water, 1)], closed: vec![] },
            BiomeSpec { key: b_deep, open: vec![(deep_water, 1)], closed: vec![] },
            BiomeSpec { key: b_cave, open: vec![(sand_dense, 1)], closed: vec![(rock_beach, 1)] },
            BiomeSpec { key: b_cove, open: vec![(wood, 1)], closed: vec![(rock_beach, 1)] },
            BiomeSpec { key: b_magic, open: vec![(grass, 1)], closed: vec![(rock_beach, 1)] },
        ],
        overworld: vec![
            vec![0, 1, 1, 2, 3],
            vec![0, 1, 1, 2, 3],
            vec![0, 0, 1, 2, 3],
            vec![1, 0, 1, 1, 1],
            vec![0, 0, 1, 2, 3],
            vec![0, 1, 1, 2, 3],
        ],
        caves: vec![
            vec![5, 4, 6, 4, 4],
            vec![4, 4, 4, 6, 5],
            vec![4, 4, 6, 4, 4],
            vec![4, 4, 4, 5, 4],
        ],
    };

    let mut spec = PlanetSpecV2::new(terrain).unwrap();
    spec.ore = OreSpec { walls, minerals };
    spec.tile_classes = tile_classes;
    spec.dock_strip_rows = 54;
    spec.rivers = None;
    spec.ruins = Pool {
        budget: 30.,
        minerals: 15.,
        entries: vec![
            Candidate {
                kind: ruin_a, group: "hut".into(), width: 12, height: 12, cost: 10., minerals: 0.,
                weight: 10., duplicates: false, forced: true, unpickable: false, exclude: vec![], linked: vec![],
            },
            Candidate {
                kind: ruin_b, group: "pier".into(), width: 10, height: 8, cost: 8., minerals: 3.,
                weight: 8., duplicates: true, forced: false, unpickable: false, exclude: vec![], linked: vec![],
            },
        ],
    };
    spec.structure_parents = BTreeMap::from([
        (palm, vec![palm]), (shell, vec![shell]), (ladder, vec![ladder]),
        (crab_mob, vec![crab_mob]), (spawner_beach, vec![spawner_beach]),
    ]);
    let surf_pop = BiomePopulation {
        flora: vec![(Spawn::Structure(palm), 15)],
        features: vec![(Spawn::Structure(shell), 50), (Spawn::Ladder(ladder), 3)],
        mobs: vec![(Spawn::Type(crab_mob), 30), (Spawn::Spawner(spawner_beach), 1)],
        dangerous: vec![(Spawn::Spawner(spawner_beach), 1)],
        megafauna: vec![],
        flora_chance: 3., feature_chance: 1.5, mob_chance: 2.,
    };
    for &bk in &[b_grass, b_beach, b_ocean, b_deep, b_cave, b_cove, b_magic] {
        spec.population.insert(bk, surf_pop.clone());
    }
    spec.bands = std::array::from_fn(|i| ZoneBand {
        mob_chance_mult: [1., 1.3, 1.6][i],
        mob_upgrade_prob: [0., 20., 40.][i],
        spawner_budget: 3,
        anomaly_budget: 1 + i as u16,
        megafauna_allowed: i != 0,
        anomalies: anomalies.clone(),
    });
    spec.level_specs = levels::defaults(&spec.terrain);

    let doc_json = r#"{
      "recipe": 1,
      "name": "/datum/planet/beach",
      "sizes": {"min": 123, "max": 510},
      "levels": ["surface"],
      "params": {"mountain_height": 0.95, "mob_chance_mult": [1, 1.3, 1.6], "mob_upgrade": [0, 20, 40], "ruin_budget": 30},
      "kinds": {"surface": "turfs"},
      "layers": {
        "fields": ["heat", "humidity", "height"],
        "masks": ["cave", "closed"],
        "tags": {
          "heat_band":  {"levels": ["surface"], "values": ["coldest", "cold", "warm", "temperate", "hot", "hottest"]},
          "cave_band":  {"levels": ["surface"], "values": ["coldest_cave", "cold_cave", "warm_cave", "hot_cave"]},
          "humid_band": {"levels": ["surface"], "values": ["lowest", "low", "medium", "high", "highest"]},
          "biome":      {"levels": ["surface"], "values": "biomes"}
        }
      },
      "areas": {"surface": "/area/overmap_encounter/planetoid/beach", "cave": "/area/overmap_encounter/planetoid/cave"},
      "biomes": {
        "grass": {
          "key": "/datum/biome/grass",
          "open": [["/turf/open/misc/grass/planet", 1]],
          "flora": {"chance": 3, "list": [["/obj/structure/flora/tree/palm", 15]]},
          "features": {"chance": 1.5, "list": [["/obj/structure/flora/rock/beach", 50], ["/obj/structure/ladder/cave", 3]]},
          "mobs": {"chance": 2, "list": [["/obj/effect/spawner/random/beach_mob", 30], ["/obj/structure/spawner/planetary/beach", 1]]},
          "dangerous": [["/obj/structure/spawner/planetary/beach", 1]]
        },
        "beach": {"key": "/datum/biome/beach", "inherit": "grass", "open": [["/turf/open/misc/asteroid/sand/beach", 3], ["/turf/open/misc/asteroid/sand/beach/dense", 1]]},
        "ocean": {"key": "/datum/biome/ocean", "inherit": "grass", "open": [["/turf/open/water/beach", 1]]},
        "deep":  {"key": "/datum/biome/ocean/deep", "inherit": "grass", "open": [["/turf/open/water/beach/deep", 1]]},
        "cave":  {"key": "/datum/biome/cave/beach", "inherit": "grass", "open": [["/turf/open/misc/asteroid/sand/beach/dense", 1]], "closed": [["/turf/closed/mineral/random/beach", 1]]},
        "cove":  {"key": "/datum/biome/cave/beach/cove", "inherit": "cave", "open": [["/turf/open/floor/wood/yew", 1]]},
        "magic": {"key": "/datum/biome/cave/beach/magical", "inherit": "cave", "open": [["/turf/open/misc/grass/planet", 1]]}
      },
      "stages": [
        {"stage": "classic_climate", "level": "surface", "zoom": 75, "out": {"heat": "heat", "humidity": "humidity", "height": "height"}},
        {"stage": "automaton", "level": "surface", "out": "closed", "fill": 45, "iterations": 20, "birth": 4, "death": 3},
        {"stage": "fields", "level": "surface", "set": [["cave", "height > mountain_height"]]},
        {"stage": "bands", "level": "surface", "out": "heat_band", "field": "heat", "shares": [20, 20, 20, 5, 15, 20]},
        {"stage": "bands", "level": "surface", "out": "cave_band", "field": "heat", "shares": [25, 25, 25, 25]},
        {"stage": "bands", "level": "surface", "out": "humid_band", "field": "humidity", "shares": [20, 20, 20, 20, 20]},
        {"stage": "biome", "level": "surface", "out": "biome", "rules": [
          {"when": "cave", "rows": "cave_band", "cols": "humid_band", "table": [
            ["cove","cave","magic","cave","cave"],
            ["cave","cave","cave","magic","cove"],
            ["cave","cave","magic","cave","cave"],
            ["cave","cave","cave","cove","cave"]
          ]},
          {"rows": "heat_band", "cols": "humid_band", "table": [
            ["grass","beach","beach","ocean","deep"],
            ["grass","beach","beach","ocean","deep"],
            ["grass","grass","beach","ocean","deep"],
            ["beach","grass","beach","beach","beach"],
            ["grass","grass","beach","ocean","deep"],
            ["grass","beach","beach","ocean","deep"]
          ]}
        ]},
        {"stage": "terrain", "level": "surface", "biome": "biome", "closed": "closed", "cave": "cave", "areas": {"surface": "surface", "cave": "cave"}},
        {"stage": "ore", "level": "surface", "chance": [8, 12, 16],
         "profile": {
           "/obj/item/stack/ore/iron": [110, 80, 50], "/obj/item/stack/ore/plasma": [40, 40, 36],
           "/obj/item/stack/ore/silver": [16, 20, 24], "/obj/item/stack/ore/titanium": [16, 20, 24],
           "/obj/item/stack/ore/gold": [8, 16, 24], "/obj/item/stack/ore/uranium": [5, 12, 20],
           "/obj/item/stack/ore/diamond": [2, 6, 12], "/obj/item/stack/ore/bluespace_crystal": [2, 4, 8],
           "/obj/item/stack/ore/bananium": [1, 2, 2]
         },
         "spread": {"/obj/item/stack/ore/iron": 20, "/obj/item/stack/ore/plasma": 8, "/obj/item/stack/ore/silver": 5, "/obj/item/stack/ore/gold": 5, "/obj/item/stack/ore/titanium": 5, "/obj/item/stack/ore/uranium": 5},
         "amount": [1, 3],
         "walls": {"/turf/closed/mineral/random/beach": {"specials": [["/turf/closed/mineral/gibtonite", 4]]}}},
        {"stage": "dock_strip", "level": "surface", "rows": 54},
        {"stage": "ruins", "level": "surface", "theme": "beach", "budget": "ruin_budget", "mineral_budget": 15, "tries": 100, "margin": 22, "templates": [
          {"type": "/datum/map_template/ruin/beach/hut", "id": "hut", "width": 12, "height": 12, "cost": 10, "mineral_cost": 0, "weight": 10, "duplicates": 0, "forced": 1, "unpickable": 0, "exclude": [], "linked": []},
          {"type": "/datum/map_template/ruin/beach/pier", "id": "pier", "width": 10, "height": 8, "cost": 8, "mineral_cost": 3, "weight": 8, "duplicates": 1, "forced": 0, "unpickable": 0, "exclude": [], "linked": []}
        ]},
        {"stage": "scatter", "level": "surface", "order": "scan", "where": "not river and kind in biome.open",
         "rolls": [
           {"chance": "biome.flora.chance", "pick": "biome.flora.list", "as": "object"},
           {"chance": "biome.features.chance", "pick": "biome.features.list", "as": "object", "unique_within": 7, "never": ["/obj/structure/ladder"], "hand_over": {"parent": "/obj/structure/spawner", "to": "spawners"}}
         ]},
        {"stage": "fauna", "level": "surface", "mode": "classic", "where": "not river and kind in biome.open and not placed",
         "chance": "biome.mobs.chance * mob_chance_mult", "pick": "biome.mobs.list",
         "upgrade": {"chance": "mob_upgrade", "pick": "biome.dangerous"},
         "megafauna": {"marker": "megafauna", "bands": [1, 2], "rerolls": 10, "pick": "biome.megafauna", "max": 1},
         "spawners": {"parent": "/obj/structure/spawner", "budget": [3, 3, 3], "spacing": 24},
         "anomalies": {"budget": [1, 2, 3], "spacing": 20, "tries": 400, "list": [
           ["/obj/effect/anomaly/flux/planetary", 25], ["/obj/effect/anomaly/grav/planetary", 25],
           ["/obj/effect/anomaly/hallucination/planetary", 25], ["/obj/effect/anomaly/pyro/planetary", 25],
           ["/obj/effect/anomaly/bioscrambler/planetary", 12], ["/obj/effect/anomaly/ectoplasm/planetary", 12],
           ["/obj/effect/anomaly/dimensional/planetary", 12], ["/obj/effect/anomaly/bluespace/planetary", 5],
           ["/obj/effect/anomaly/bhole/planetary", 5]
         ]},
         "avoid": "no_ruin"}
      ]
    }"#
    .into();

    Fixture {
        name: "beach",
        spec,
        doc_json,
        paths,
        mineral_scans,
        ladders: vec![ladder],
        spawners: vec![spawner_beach],
        structures: vec![palm, shell],
        levels: 1,
    }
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

fn jungle_fixture() -> Fixture {
    let dirt_waste = 100u32;
    let grass_jungle = 101;
    let dirt_dark = 102;
    let water_jungle = 103;
    let dirt_jungle = 104;
    let rock_jungle = 105;

    let area_jungle = 120u32;
    let area_cave = 121;

    let b_waste = 140u32;
    let b_plains = 141;
    let b_mud = 142;
    let b_jungle = 143;
    let b_water = 144;
    let b_cave = 145;
    let b_cave_dirt = 146;
    let b_lush = 147;

    let bush = 150u32;
    let vine = 151;
    let ladder = 152;
    let jungle_mob = 153;
    let spawner_jungle = 154;

    let ruin_a = 180u32;
    let ruin_b = 181;

    let mut paths = BTreeMap::from([
        ("/turf/open/misc/dirt/jungle/wasteland".into(), (10u8, dirt_waste)),
        ("/turf/open/misc/grass/jungle".into(), (10, grass_jungle)),
        ("/turf/open/misc/dirt/jungle/dark".into(), (10, dirt_dark)),
        ("/turf/open/water/jungle".into(), (10, water_jungle)),
        ("/turf/open/misc/dirt/jungle".into(), (10, dirt_jungle)),
        ("/turf/closed/mineral/random/jungle".into(), (10, rock_jungle)),
        ("/area/overmap_encounter/planetoid/jungle".into(), (11, area_jungle)),
        ("/area/overmap_encounter/planetoid/cave".into(), (11, area_cave)),
        ("/datum/biome/jungle_wasteland".into(), (32, b_waste)),
        ("/datum/biome/jungle/plains".into(), (32, b_plains)),
        ("/datum/biome/mudlands".into(), (32, b_mud)),
        ("/datum/biome/jungle".into(), (32, b_jungle)),
        ("/datum/biome/jungle/water".into(), (32, b_water)),
        ("/datum/biome/cave/jungle".into(), (32, b_cave)),
        ("/datum/biome/cave/jungle/dirt".into(), (32, b_cave_dirt)),
        ("/datum/biome/cave/lush".into(), (32, b_lush)),
        ("/obj/structure/flora/bush/jungle".into(), (9, bush)),
        ("/obj/structure/flora/rock/jungle".into(), (9, vine)),
        ("/obj/structure/ladder/cave".into(), (9, ladder)),
        ("/obj/effect/spawner/random/jungle_mob".into(), (9, jungle_mob)),
        ("/obj/structure/spawner/planetary/jungle".into(), (9, spawner_jungle)),
        ("/datum/map_template/ruin/jungle/temple".into(), (32, ruin_a)),
        ("/datum/map_template/ruin/jungle/camp".into(), (32, ruin_b)),
    ]);
    let mut mineral_scans = BTreeMap::new();
    let (minerals, anomalies) = common_ore_and_anomalies(&mut paths, &mut mineral_scans);

    let mut tile_classes = BTreeMap::new();
    for floor in [dirt_waste, grass_jungle, dirt_dark, water_jungle, dirt_jungle] {
        tile_classes.insert(
            floor,
            TileClass {
                gas: Some("o2=22;n2=82;TEMP=298".into()),
                base_icon_state: "jungle".into(),
                image: 1,
                ancestors: vec![floor],
                ..Default::default()
            },
        );
    }
    tile_classes.insert(
        rock_jungle,
        TileClass {
            dense: true,
            opaque: true,
            mineral_floor: Some(dirt_jungle),
            mineral_amount: 3,
            smoothing_flags: 1,
            smoothing_groups: vec![1],
            can_smooth_with: vec![1],
            base_icon_state: "rock".into(),
            image: 4,
            ancestors: vec![rock_jungle],
            ..Default::default()
        },
    );

    let band_weights: [[u32; 3]; 9] = [
        [110, 80, 50], [40, 40, 36], [16, 20, 24], [16, 20, 24],
        [8, 16, 24], [5, 12, 20], [2, 6, 12], [2, 4, 8], [1, 2, 2],
    ];
    let chances = [8u8, 12, 16];
    // Jungle ore wall has NO special turf veins (ordinary profile only).
    let jungle_profiles: [OreProfile; 3] = std::array::from_fn(|b| OreProfile {
        chance: chances[b],
        choices: vec![
            (OrePick::Mineral(200), band_weights[0][b]),
            (OrePick::Mineral(201), band_weights[1][b]),
            (OrePick::Mineral(202), band_weights[2][b]),
            (OrePick::Mineral(203), band_weights[3][b]),
            (OrePick::Mineral(204), band_weights[4][b]),
            (OrePick::Mineral(205), band_weights[5][b]),
            (OrePick::Mineral(206), band_weights[6][b]),
            (OrePick::Mineral(207), band_weights[7][b]),
            (OrePick::Mineral(208), band_weights[8][b]),
        ],
    });
    let mut walls = BTreeMap::new();
    walls.insert(rock_jungle, jungle_profiles);

    let terrain = PlanetSpec {
        v: 2,
        name: "/datum/planet/jungle".into(),
        mountain_height: 0.85,
        perlin_zoom: 65.,
        heat_shares: vec![20., 20., 20., 5., 15., 20.],
        cave_heat_shares: vec![25., 25., 25., 25.],
        humidity_shares: vec![20., 20., 20., 20., 20.],
        ca: CaParams { initial_closed_chance: 45, iterations: 20, birth_limit: 4, death_limit: 3 },
        biomes: vec![
            BiomeSpec { key: b_waste, open: vec![(dirt_waste, 1)], closed: vec![] },
            BiomeSpec { key: b_plains, open: vec![(grass_jungle, 2), (dirt_jungle, 1)], closed: vec![] },
            BiomeSpec { key: b_mud, open: vec![(dirt_dark, 1)], closed: vec![] },
            BiomeSpec { key: b_jungle, open: vec![(grass_jungle, 3), (dirt_dark, 1)], closed: vec![] },
            BiomeSpec { key: b_water, open: vec![(water_jungle, 1)], closed: vec![] },
            BiomeSpec { key: b_cave, open: vec![(dirt_jungle, 1)], closed: vec![(rock_jungle, 1)] },
            BiomeSpec { key: b_cave_dirt, open: vec![(dirt_dark, 1)], closed: vec![(rock_jungle, 1)] },
            BiomeSpec { key: b_lush, open: vec![(grass_jungle, 1), (water_jungle, 1)], closed: vec![(rock_jungle, 1)] },
        ],
        overworld: vec![
            vec![0, 0, 1, 1, 2],
            vec![0, 1, 1, 2, 2],
            vec![1, 1, 2, 2, 3],
            vec![3, 2, 4, 4, 2],
            vec![1, 3, 3, 3, 3],
            vec![3, 3, 2, 4, 4],
        ],
        caves: vec![
            vec![5, 5, 5, 5, 5],
            vec![6, 6, 6, 6, 6],
            vec![6, 6, 5, 5, 5],
            vec![5, 6, 7, 7, 7],
        ],
    };

    let mut spec = PlanetSpecV2::new(terrain).unwrap();
    spec.ore = OreSpec { walls, minerals };
    spec.tile_classes = tile_classes;
    spec.dock_strip_rows = 54;
    spec.rivers = None;
    spec.ruins = Pool {
        budget: 30.,
        minerals: 15.,
        entries: vec![
            Candidate {
                kind: ruin_a, group: "temple".into(), width: 14, height: 14, cost: 12., minerals: 0.,
                weight: 10., duplicates: false, forced: true, unpickable: false, exclude: vec![], linked: vec![],
            },
            Candidate {
                kind: ruin_b, group: "camp".into(), width: 10, height: 10, cost: 8., minerals: 4.,
                weight: 8., duplicates: true, forced: false, unpickable: false, exclude: vec![], linked: vec![],
            },
        ],
    };
    spec.structure_parents = BTreeMap::from([
        (bush, vec![bush]), (vine, vec![vine]), (ladder, vec![ladder]),
        (jungle_mob, vec![jungle_mob]), (spawner_jungle, vec![spawner_jungle]),
    ]);
    let pop = BiomePopulation {
        flora: vec![(Spawn::Structure(bush), 25)],
        features: vec![(Spawn::Structure(vine), 40), (Spawn::Ladder(ladder), 4)],
        mobs: vec![(Spawn::Type(jungle_mob), 35), (Spawn::Spawner(spawner_jungle), 2)],
        dangerous: vec![(Spawn::Spawner(spawner_jungle), 1)],
        megafauna: vec![],
        flora_chance: 5., feature_chance: 2., mob_chance: 3.,
    };
    for &bk in &[b_waste, b_plains, b_mud, b_jungle, b_water, b_cave, b_cave_dirt, b_lush] {
        spec.population.insert(bk, pop.clone());
    }
    spec.bands = std::array::from_fn(|i| ZoneBand {
        mob_chance_mult: [1., 1.3, 1.6][i],
        mob_upgrade_prob: [0., 20., 40.][i],
        spawner_budget: 3,
        anomaly_budget: 1 + i as u16,
        megafauna_allowed: i != 0,
        anomalies: anomalies.clone(),
    });
    spec.level_specs = levels::defaults(&spec.terrain);

    let doc_json = r#"{
      "recipe": 1,
      "name": "/datum/planet/jungle",
      "sizes": {"min": 123, "max": 510},
      "levels": ["surface"],
      "params": {"mountain_height": 0.85, "mob_chance_mult": [1, 1.3, 1.6], "mob_upgrade": [0, 20, 40], "ruin_budget": 30},
      "kinds": {"surface": "turfs"},
      "layers": {
        "fields": ["heat", "humidity", "height"],
        "masks": ["cave", "closed"],
        "tags": {
          "heat_band":  {"levels": ["surface"], "values": ["coldest", "cold", "warm", "temperate", "hot", "hottest"]},
          "cave_band":  {"levels": ["surface"], "values": ["coldest_cave", "cold_cave", "warm_cave", "hot_cave"]},
          "humid_band": {"levels": ["surface"], "values": ["lowest", "low", "medium", "high", "highest"]},
          "biome":      {"levels": ["surface"], "values": "biomes"}
        }
      },
      "areas": {"surface": "/area/overmap_encounter/planetoid/jungle", "cave": "/area/overmap_encounter/planetoid/cave"},
      "biomes": {
        "waste": {
          "key": "/datum/biome/jungle_wasteland",
          "open": [["/turf/open/misc/dirt/jungle/wasteland", 1]],
          "flora": {"chance": 5, "list": [["/obj/structure/flora/bush/jungle", 25]]},
          "features": {"chance": 2, "list": [["/obj/structure/flora/rock/jungle", 40], ["/obj/structure/ladder/cave", 4]]},
          "mobs": {"chance": 3, "list": [["/obj/effect/spawner/random/jungle_mob", 35], ["/obj/structure/spawner/planetary/jungle", 2]]},
          "dangerous": [["/obj/structure/spawner/planetary/jungle", 1]]
        },
        "plains":    {"key": "/datum/biome/jungle/plains", "inherit": "waste", "open": [["/turf/open/misc/grass/jungle", 2], ["/turf/open/misc/dirt/jungle", 1]]},
        "mud":       {"key": "/datum/biome/mudlands", "inherit": "waste", "open": [["/turf/open/misc/dirt/jungle/dark", 1]]},
        "jungle":    {"key": "/datum/biome/jungle", "inherit": "waste", "open": [["/turf/open/misc/grass/jungle", 3], ["/turf/open/misc/dirt/jungle/dark", 1]]},
        "water":     {"key": "/datum/biome/jungle/water", "inherit": "waste", "open": [["/turf/open/water/jungle", 1]]},
        "cave":      {"key": "/datum/biome/cave/jungle", "inherit": "waste", "open": [["/turf/open/misc/dirt/jungle", 1]], "closed": [["/turf/closed/mineral/random/jungle", 1]]},
        "cave_dirt": {"key": "/datum/biome/cave/jungle/dirt", "inherit": "cave", "open": [["/turf/open/misc/dirt/jungle/dark", 1]]},
        "lush":      {"key": "/datum/biome/cave/lush", "inherit": "cave", "open": [["/turf/open/misc/grass/jungle", 1], ["/turf/open/water/jungle", 1]]}
      },
      "stages": [
        {"stage": "classic_climate", "level": "surface", "zoom": 65, "out": {"heat": "heat", "humidity": "humidity", "height": "height"}},
        {"stage": "automaton", "level": "surface", "out": "closed", "fill": 45, "iterations": 20, "birth": 4, "death": 3},
        {"stage": "fields", "level": "surface", "set": [["cave", "height > mountain_height"]]},
        {"stage": "bands", "level": "surface", "out": "heat_band", "field": "heat", "shares": [20, 20, 20, 5, 15, 20]},
        {"stage": "bands", "level": "surface", "out": "cave_band", "field": "heat", "shares": [25, 25, 25, 25]},
        {"stage": "bands", "level": "surface", "out": "humid_band", "field": "humidity", "shares": [20, 20, 20, 20, 20]},
        {"stage": "biome", "level": "surface", "out": "biome", "rules": [
          {"when": "cave", "rows": "cave_band", "cols": "humid_band", "table": [
            ["cave","cave","cave","cave","cave"],
            ["cave_dirt","cave_dirt","cave_dirt","cave_dirt","cave_dirt"],
            ["cave_dirt","cave_dirt","cave","cave","cave"],
            ["cave","cave_dirt","lush","lush","lush"]
          ]},
          {"rows": "heat_band", "cols": "humid_band", "table": [
            ["waste","waste","plains","plains","mud"],
            ["waste","plains","plains","mud","mud"],
            ["plains","plains","mud","mud","jungle"],
            ["jungle","mud","water","water","mud"],
            ["plains","jungle","jungle","jungle","jungle"],
            ["jungle","jungle","mud","water","water"]
          ]}
        ]},
        {"stage": "terrain", "level": "surface", "biome": "biome", "closed": "closed", "cave": "cave", "areas": {"surface": "surface", "cave": "cave"}},
        {"stage": "ore", "level": "surface", "chance": [8, 12, 16],
         "profile": {
           "/obj/item/stack/ore/iron": [110, 80, 50], "/obj/item/stack/ore/plasma": [40, 40, 36],
           "/obj/item/stack/ore/silver": [16, 20, 24], "/obj/item/stack/ore/titanium": [16, 20, 24],
           "/obj/item/stack/ore/gold": [8, 16, 24], "/obj/item/stack/ore/uranium": [5, 12, 20],
           "/obj/item/stack/ore/diamond": [2, 6, 12], "/obj/item/stack/ore/bluespace_crystal": [2, 4, 8],
           "/obj/item/stack/ore/bananium": [1, 2, 2]
         },
         "spread": {"/obj/item/stack/ore/iron": 20, "/obj/item/stack/ore/plasma": 8, "/obj/item/stack/ore/silver": 5, "/obj/item/stack/ore/gold": 5, "/obj/item/stack/ore/titanium": 5, "/obj/item/stack/ore/uranium": 5},
         "amount": [1, 3],
         "walls": {"/turf/closed/mineral/random/jungle": {"specials": []}}},
        {"stage": "dock_strip", "level": "surface", "rows": 54},
        {"stage": "ruins", "level": "surface", "theme": "jungle", "budget": "ruin_budget", "mineral_budget": 15, "tries": 100, "margin": 22, "templates": [
          {"type": "/datum/map_template/ruin/jungle/temple", "id": "temple", "width": 14, "height": 14, "cost": 12, "mineral_cost": 0, "weight": 10, "duplicates": 0, "forced": 1, "unpickable": 0, "exclude": [], "linked": []},
          {"type": "/datum/map_template/ruin/jungle/camp", "id": "camp", "width": 10, "height": 10, "cost": 8, "mineral_cost": 4, "weight": 8, "duplicates": 1, "forced": 0, "unpickable": 0, "exclude": [], "linked": []}
        ]},
        {"stage": "scatter", "level": "surface", "order": "scan", "where": "not river and kind in biome.open",
         "rolls": [
           {"chance": "biome.flora.chance", "pick": "biome.flora.list", "as": "object"},
           {"chance": "biome.features.chance", "pick": "biome.features.list", "as": "object", "unique_within": 7, "never": ["/obj/structure/ladder"], "hand_over": {"parent": "/obj/structure/spawner", "to": "spawners"}}
         ]},
        {"stage": "fauna", "level": "surface", "mode": "classic", "where": "not river and kind in biome.open and not placed",
         "chance": "biome.mobs.chance * mob_chance_mult", "pick": "biome.mobs.list",
         "upgrade": {"chance": "mob_upgrade", "pick": "biome.dangerous"},
         "megafauna": {"marker": "megafauna", "bands": [1, 2], "rerolls": 10, "pick": "biome.megafauna", "max": 1},
         "spawners": {"parent": "/obj/structure/spawner", "budget": [3, 3, 3], "spacing": 24},
         "anomalies": {"budget": [1, 2, 3], "spacing": 20, "tries": 400, "list": [
           ["/obj/effect/anomaly/flux/planetary", 25], ["/obj/effect/anomaly/grav/planetary", 25],
           ["/obj/effect/anomaly/hallucination/planetary", 25], ["/obj/effect/anomaly/pyro/planetary", 25],
           ["/obj/effect/anomaly/bioscrambler/planetary", 12], ["/obj/effect/anomaly/ectoplasm/planetary", 12],
           ["/obj/effect/anomaly/dimensional/planetary", 12], ["/obj/effect/anomaly/bluespace/planetary", 5],
           ["/obj/effect/anomaly/bhole/planetary", 5]
         ]},
         "avoid": "no_ruin"}
      ]
    }"#
    .into();

    Fixture {
        name: "jungle",
        spec,
        doc_json,
        paths,
        mineral_scans,
        ladders: vec![ladder],
        spawners: vec![spawner_jungle],
        structures: vec![bush, vine],
        levels: 1,
    }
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

fn wasteland_fixture() -> Fixture {
    let dust = 100u32;
    let rust_floor = 101;
    let waste_floor = 102;
    let dry_dirt = 103;
    let nuke_sand = 104;
    let rubble_floor = 105;
    let tunnel_floor = 106;
    let rock_waste = 107;
    let gibtonite_w = 108;
    let telecrystal_w = 109;
    let rust_wall = 110;
    let r_rust_wall = 111;

    let area_waste = 120u32;
    let area_cave = 121;

    let b_ruins = 140u32;
    let b_plains = 141;
    let b_waste = 142;
    let b_forest = 143;
    let b_nuclear = 144;
    let b_cave_w = 145;
    let b_cave_moss = 146;
    let b_cave_rubble = 147;

    let scrap = 150u32;
    let barrel = 151;
    let ladder = 152;
    let waste_mob = 153;
    let spawner_waste = 154;

    let ruin_a = 180u32;
    let ruin_b = 181;

    let mut paths = BTreeMap::from([
        ("/turf/open/misc/dust".into(), (10u8, dust)),
        ("/turf/open/floor/plating/rust".into(), (10, rust_floor)),
        ("/turf/open/misc/wasteland".into(), (10, waste_floor)),
        ("/turf/open/misc/dirt/dry".into(), (10, dry_dirt)),
        ("/turf/open/misc/asteroid/sand/lit/nuclear".into(), (10, nuke_sand)),
        ("/turf/open/floor/plating/rubble".into(), (10, rubble_floor)),
        ("/turf/open/floor/plating/tunnel".into(), (10, tunnel_floor)),
        ("/turf/closed/mineral/random/high_chance/wasteland".into(), (10, rock_waste)),
        ("/turf/closed/mineral/gibtonite/wasteland".into(), (10, gibtonite_w)),
        ("/turf/closed/mineral/telecrystal/wasteland".into(), (10, telecrystal_w)),
        ("/turf/closed/wall/rust".into(), (10, rust_wall)),
        ("/turf/closed/wall/r_wall/rust".into(), (10, r_rust_wall)),
        ("/area/overmap_encounter/planetoid/wasteland".into(), (11, area_waste)),
        ("/area/overmap_encounter/planetoid/cave".into(), (11, area_cave)),
        ("/datum/biome/ruins".into(), (32, b_ruins)),
        ("/datum/biome/wasteland/plains".into(), (32, b_plains)),
        ("/datum/biome/wasteland".into(), (32, b_waste)),
        ("/datum/biome/wasteland/forest".into(), (32, b_forest)),
        ("/datum/biome/nuclear".into(), (32, b_nuclear)),
        ("/datum/biome/cave/wasteland".into(), (32, b_cave_w)),
        ("/datum/biome/cave/mossy_stone".into(), (32, b_cave_moss)),
        ("/datum/biome/cave/rubble".into(), (32, b_cave_rubble)),
        ("/obj/structure/flora/junk".into(), (9, scrap)),
        ("/obj/structure/reagent_dispensers/fueltank".into(), (9, barrel)),
        ("/obj/structure/ladder/cave".into(), (9, ladder)),
        ("/obj/effect/spawner/random/wasteland_mob".into(), (9, waste_mob)),
        ("/obj/structure/spawner/planetary/wasteland".into(), (9, spawner_waste)),
        ("/datum/map_template/ruin/wasteland/bunker".into(), (32, ruin_a)),
        ("/datum/map_template/ruin/wasteland/depot".into(), (32, ruin_b)),
    ]);
    let mut mineral_scans = BTreeMap::new();
    let (minerals, anomalies) = common_ore_and_anomalies(&mut paths, &mut mineral_scans);

    let mut tile_classes = BTreeMap::new();
    for floor in [dust, rust_floor, waste_floor, dry_dirt, nuke_sand, rubble_floor, tunnel_floor] {
        tile_classes.insert(
            floor,
            TileClass {
                gas: Some("o2=20;n2=80;TEMP=305".into()),
                base_icon_state: "wasteland".into(),
                image: 1,
                ancestors: vec![floor],
                ..Default::default()
            },
        );
    }
    for rock in [rock_waste, gibtonite_w, telecrystal_w] {
        tile_classes.insert(
            rock,
            TileClass {
                dense: true,
                opaque: true,
                mineral_floor: Some(waste_floor),
                mineral_amount: 3,
                smoothing_flags: 1,
                smoothing_groups: vec![1],
                can_smooth_with: vec![1],
                base_icon_state: "rock".into(),
                image: 4,
                ancestors: vec![rock],
                ..Default::default()
            },
        );
    }
    // Non-ore dense walls must stay untouched by the ore stage.
    for wall in [rust_wall, r_rust_wall] {
        tile_classes.insert(
            wall,
            TileClass {
                dense: true,
                opaque: true,
                smoothing_flags: 1,
                smoothing_groups: vec![3],
                can_smooth_with: vec![3],
                base_icon_state: "rustwall".into(),
                image: 6,
                ancestors: vec![wall],
                ..Default::default()
            },
        );
    }

    let band_weights: [[u32; 3]; 9] = [
        [110, 80, 50], [40, 40, 36], [16, 20, 24], [16, 20, 24],
        [8, 16, 24], [5, 12, 20], [2, 6, 12], [2, 4, 8], [1, 2, 2],
    ];
    let chances = [8u8, 12, 16];
    let waste_profiles: [OreProfile; 3] = std::array::from_fn(|b| OreProfile {
        chance: chances[b],
        choices: vec![
            (OrePick::Mineral(200), band_weights[0][b]),
            (OrePick::Mineral(201), band_weights[1][b]),
            (OrePick::Mineral(202), band_weights[2][b]),
            (OrePick::Mineral(203), band_weights[3][b]),
            (OrePick::Mineral(204), band_weights[4][b]),
            (OrePick::Mineral(205), band_weights[5][b]),
            (OrePick::Mineral(206), band_weights[6][b]),
            (OrePick::Mineral(207), band_weights[7][b]),
            (OrePick::Mineral(208), band_weights[8][b]),
            (OrePick::SpecialTurf(gibtonite_w), 4),
            (OrePick::SpecialTurf(telecrystal_w), 6),
        ],
    });
    let mut walls = BTreeMap::new();
    walls.insert(rock_waste, waste_profiles);

    let terrain = PlanetSpec {
        v: 2,
        name: "/datum/planet/wasteland".into(),
        mountain_height: 0.5,
        perlin_zoom: 65.,
        heat_shares: vec![20., 20., 20., 5., 15., 20.],
        cave_heat_shares: vec![25., 25., 25., 25.],
        humidity_shares: vec![20., 20., 20., 20., 20.],
        ca: CaParams { initial_closed_chance: 45, iterations: 20, birth_limit: 4, death_limit: 3 },
        biomes: vec![
            BiomeSpec { key: b_ruins, open: vec![(dust, 2), (rust_floor, 1)], closed: vec![] },
            BiomeSpec { key: b_plains, open: vec![(waste_floor, 3), (dry_dirt, 1)], closed: vec![] },
            BiomeSpec { key: b_waste, open: vec![(waste_floor, 1)], closed: vec![] },
            BiomeSpec { key: b_forest, open: vec![(dry_dirt, 2), (waste_floor, 1)], closed: vec![] },
            BiomeSpec { key: b_nuclear, open: vec![(nuke_sand, 1)], closed: vec![] },
            BiomeSpec { key: b_cave_w, open: vec![(dry_dirt, 1)], closed: vec![(rock_waste, 1)] },
            BiomeSpec { key: b_cave_moss, open: vec![(tunnel_floor, 1)], closed: vec![(rock_waste, 3), (rust_wall, 2)] },
            BiomeSpec { key: b_cave_rubble, open: vec![(rubble_floor, 1)], closed: vec![(rust_wall, 2), (r_rust_wall, 1)] },
        ],
        overworld: vec![
            vec![0, 1, 2, 2, 1],
            vec![2, 2, 3, 0, 1],
            vec![2, 2, 3, 1, 4],
            vec![4, 3, 3, 1, 2],
            vec![2, 3, 2, 4, 2],
            vec![2, 3, 2, 4, 4],
        ],
        caves: vec![
            vec![5, 5, 6, 7, 7],
            vec![5, 5, 7, 7, 7],
            vec![7, 5, 5, 7, 6],
            vec![5, 5, 7, 6, 7],
        ],
    };

    let mut spec = PlanetSpecV2::new(terrain).unwrap();
    spec.ore = OreSpec { walls, minerals };
    spec.tile_classes = tile_classes;
    spec.dock_strip_rows = 54;
    spec.rivers = None;
    spec.ruins = Pool {
        budget: 30.,
        minerals: 15.,
        entries: vec![
            Candidate {
                kind: ruin_a, group: "bunker".into(), width: 14, height: 14, cost: 12., minerals: 0.,
                weight: 10., duplicates: false, forced: true, unpickable: false, exclude: vec![], linked: vec![],
            },
            Candidate {
                kind: ruin_b, group: "depot".into(), width: 10, height: 10, cost: 8., minerals: 4.,
                weight: 8., duplicates: true, forced: false, unpickable: false, exclude: vec![], linked: vec![],
            },
        ],
    };
    spec.structure_parents = BTreeMap::from([
        (scrap, vec![scrap]), (barrel, vec![barrel]), (ladder, vec![ladder]),
        (waste_mob, vec![waste_mob]), (spawner_waste, vec![spawner_waste]),
    ]);
    let pop = BiomePopulation {
        flora: vec![(Spawn::Structure(scrap), 18)],
        features: vec![(Spawn::Structure(barrel), 30), (Spawn::Ladder(ladder), 5)],
        mobs: vec![(Spawn::Type(waste_mob), 40), (Spawn::Spawner(spawner_waste), 2)],
        dangerous: vec![(Spawn::Spawner(spawner_waste), 1)],
        megafauna: vec![],
        flora_chance: 3., feature_chance: 2., mob_chance: 3.,
    };
    for &bk in &[b_ruins, b_plains, b_waste, b_forest, b_nuclear, b_cave_w, b_cave_moss, b_cave_rubble] {
        spec.population.insert(bk, pop.clone());
    }
    spec.bands = std::array::from_fn(|i| ZoneBand {
        mob_chance_mult: [1., 1.3, 1.6][i],
        mob_upgrade_prob: [0., 20., 40.][i],
        spawner_budget: 3,
        anomaly_budget: 1 + i as u16,
        megafauna_allowed: i != 0,
        anomalies: anomalies.clone(),
    });
    spec.level_specs = levels::defaults(&spec.terrain);

    let doc_json = r#"{
      "recipe": 1,
      "name": "/datum/planet/wasteland",
      "sizes": {"min": 123, "max": 510},
      "levels": ["surface"],
      "params": {"mountain_height": 0.5, "mob_chance_mult": [1, 1.3, 1.6], "mob_upgrade": [0, 20, 40], "ruin_budget": 30},
      "kinds": {"surface": "turfs"},
      "layers": {
        "fields": ["heat", "humidity", "height"],
        "masks": ["cave", "closed"],
        "tags": {
          "heat_band":  {"levels": ["surface"], "values": ["coldest", "cold", "warm", "temperate", "hot", "hottest"]},
          "cave_band":  {"levels": ["surface"], "values": ["coldest_cave", "cold_cave", "warm_cave", "hot_cave"]},
          "humid_band": {"levels": ["surface"], "values": ["lowest", "low", "medium", "high", "highest"]},
          "biome":      {"levels": ["surface"], "values": "biomes"}
        }
      },
      "areas": {"surface": "/area/overmap_encounter/planetoid/wasteland", "cave": "/area/overmap_encounter/planetoid/cave"},
      "biomes": {
        "ruins": {
          "key": "/datum/biome/ruins",
          "open": [["/turf/open/misc/dust", 2], ["/turf/open/floor/plating/rust", 1]],
          "flora": {"chance": 3, "list": [["/obj/structure/flora/junk", 18]]},
          "features": {"chance": 2, "list": [["/obj/structure/reagent_dispensers/fueltank", 30], ["/obj/structure/ladder/cave", 5]]},
          "mobs": {"chance": 3, "list": [["/obj/effect/spawner/random/wasteland_mob", 40], ["/obj/structure/spawner/planetary/wasteland", 2]]},
          "dangerous": [["/obj/structure/spawner/planetary/wasteland", 1]]
        },
        "plains":   {"key": "/datum/biome/wasteland/plains", "inherit": "ruins", "open": [["/turf/open/misc/wasteland", 3], ["/turf/open/misc/dirt/dry", 1]]},
        "waste":    {"key": "/datum/biome/wasteland", "inherit": "ruins", "open": [["/turf/open/misc/wasteland", 1]]},
        "forest":   {"key": "/datum/biome/wasteland/forest", "inherit": "ruins", "open": [["/turf/open/misc/dirt/dry", 2], ["/turf/open/misc/wasteland", 1]]},
        "nuclear":  {"key": "/datum/biome/nuclear", "inherit": "ruins", "open": [["/turf/open/misc/asteroid/sand/lit/nuclear", 1]]},
        "cave_w":   {"key": "/datum/biome/cave/wasteland", "inherit": "ruins", "open": [["/turf/open/misc/dirt/dry", 1]], "closed": [["/turf/closed/mineral/random/high_chance/wasteland", 1]]},
        "cave_m":   {"key": "/datum/biome/cave/mossy_stone", "inherit": "ruins", "open": [["/turf/open/floor/plating/tunnel", 1]], "closed": [["/turf/closed/mineral/random/high_chance/wasteland", 3], ["/turf/closed/wall/rust", 2]]},
        "cave_r":   {"key": "/datum/biome/cave/rubble", "inherit": "ruins", "open": [["/turf/open/floor/plating/rubble", 1]], "closed": [["/turf/closed/wall/rust", 2], ["/turf/closed/wall/r_wall/rust", 1]]}
      },
      "stages": [
        {"stage": "classic_climate", "level": "surface", "zoom": 65, "out": {"heat": "heat", "humidity": "humidity", "height": "height"}},
        {"stage": "automaton", "level": "surface", "out": "closed", "fill": 45, "iterations": 20, "birth": 4, "death": 3},
        {"stage": "fields", "level": "surface", "set": [["cave", "height > mountain_height"]]},
        {"stage": "bands", "level": "surface", "out": "heat_band", "field": "heat", "shares": [20, 20, 20, 5, 15, 20]},
        {"stage": "bands", "level": "surface", "out": "cave_band", "field": "heat", "shares": [25, 25, 25, 25]},
        {"stage": "bands", "level": "surface", "out": "humid_band", "field": "humidity", "shares": [20, 20, 20, 20, 20]},
        {"stage": "biome", "level": "surface", "out": "biome", "rules": [
          {"when": "cave", "rows": "cave_band", "cols": "humid_band", "table": [
            ["cave_w","cave_w","cave_m","cave_r","cave_r"],
            ["cave_w","cave_w","cave_r","cave_r","cave_r"],
            ["cave_r","cave_w","cave_w","cave_r","cave_m"],
            ["cave_w","cave_w","cave_r","cave_m","cave_r"]
          ]},
          {"rows": "heat_band", "cols": "humid_band", "table": [
            ["ruins","plains","waste","waste","plains"],
            ["waste","waste","forest","ruins","plains"],
            ["waste","waste","forest","plains","nuclear"],
            ["nuclear","forest","forest","plains","waste"],
            ["waste","forest","waste","nuclear","waste"],
            ["waste","forest","waste","nuclear","nuclear"]
          ]}
        ]},
        {"stage": "terrain", "level": "surface", "biome": "biome", "closed": "closed", "cave": "cave", "areas": {"surface": "surface", "cave": "cave"}},
        {"stage": "ore", "level": "surface", "chance": [8, 12, 16],
         "profile": {
           "/obj/item/stack/ore/iron": [110, 80, 50], "/obj/item/stack/ore/plasma": [40, 40, 36],
           "/obj/item/stack/ore/silver": [16, 20, 24], "/obj/item/stack/ore/titanium": [16, 20, 24],
           "/obj/item/stack/ore/gold": [8, 16, 24], "/obj/item/stack/ore/uranium": [5, 12, 20],
           "/obj/item/stack/ore/diamond": [2, 6, 12], "/obj/item/stack/ore/bluespace_crystal": [2, 4, 8],
           "/obj/item/stack/ore/bananium": [1, 2, 2]
         },
         "spread": {"/obj/item/stack/ore/iron": 20, "/obj/item/stack/ore/plasma": 8, "/obj/item/stack/ore/silver": 5, "/obj/item/stack/ore/gold": 5, "/obj/item/stack/ore/titanium": 5, "/obj/item/stack/ore/uranium": 5},
         "amount": [1, 3],
         "walls": {"/turf/closed/mineral/random/high_chance/wasteland": {"specials": [["/turf/closed/mineral/gibtonite/wasteland", 4], ["/turf/closed/mineral/telecrystal/wasteland", 6]]}}},
        {"stage": "dock_strip", "level": "surface", "rows": 54},
        {"stage": "ruins", "level": "surface", "theme": "wasteland", "budget": "ruin_budget", "mineral_budget": 15, "tries": 100, "margin": 22, "templates": [
          {"type": "/datum/map_template/ruin/wasteland/bunker", "id": "bunker", "width": 14, "height": 14, "cost": 12, "mineral_cost": 0, "weight": 10, "duplicates": 0, "forced": 1, "unpickable": 0, "exclude": [], "linked": []},
          {"type": "/datum/map_template/ruin/wasteland/depot", "id": "depot", "width": 10, "height": 10, "cost": 8, "mineral_cost": 4, "weight": 8, "duplicates": 1, "forced": 0, "unpickable": 0, "exclude": [], "linked": []}
        ]},
        {"stage": "scatter", "level": "surface", "order": "scan", "where": "not river and kind in biome.open",
         "rolls": [
           {"chance": "biome.flora.chance", "pick": "biome.flora.list", "as": "object"},
           {"chance": "biome.features.chance", "pick": "biome.features.list", "as": "object", "unique_within": 7, "never": ["/obj/structure/ladder"], "hand_over": {"parent": "/obj/structure/spawner", "to": "spawners"}}
         ]},
        {"stage": "fauna", "level": "surface", "mode": "classic", "where": "not river and kind in biome.open and not placed",
         "chance": "biome.mobs.chance * mob_chance_mult", "pick": "biome.mobs.list",
         "upgrade": {"chance": "mob_upgrade", "pick": "biome.dangerous"},
         "megafauna": {"marker": "megafauna", "bands": [1, 2], "rerolls": 10, "pick": "biome.megafauna", "max": 1},
         "spawners": {"parent": "/obj/structure/spawner", "budget": [3, 3, 3], "spacing": 24},
         "anomalies": {"budget": [1, 2, 3], "spacing": 20, "tries": 400, "list": [
           ["/obj/effect/anomaly/flux/planetary", 25], ["/obj/effect/anomaly/grav/planetary", 25],
           ["/obj/effect/anomaly/hallucination/planetary", 25], ["/obj/effect/anomaly/pyro/planetary", 25],
           ["/obj/effect/anomaly/bioscrambler/planetary", 12], ["/obj/effect/anomaly/ectoplasm/planetary", 12],
           ["/obj/effect/anomaly/dimensional/planetary", 12], ["/obj/effect/anomaly/bluespace/planetary", 5],
           ["/obj/effect/anomaly/bhole/planetary", 5]
         ]},
         "avoid": "no_ruin"}
      ]
    }"#
    .into();

    Fixture {
        name: "wasteland",
        spec,
        doc_json,
        paths,
        mineral_scans,
        ladders: vec![ladder],
        spawners: vec![spawner_waste],
        structures: vec![scrap, barrel],
        levels: 1,
    }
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
                r#"{{"stage": "terrain", "level": "{lv}", "biome": "biome", "closed": "closed", "cave": "cave", "areas": {{"surface": "surface", "cave": "cave"}}}}"#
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
        r#"{"stage": "ore", "level": "surface", "chance": [8, 12, 16], "profile": {"/obj/ore/iron": [0, 10, 10]}, "spread": {"/obj/ore/iron": 20}, "amount": [1, 3], "walls": {"/turf/closed/rock": {"specials": []}}},
           {"stage": "ore", "level": "surface", "chance": [8, 12, 16], "profile": {"/obj/ore/iron": [10, 10, 10]}, "spread": {"/obj/ore/iron": 20}, "amount": [1, 3], "walls": {"/turf/closed/rock": {"specials": [["/turf/closed/special_a", 4]]}}}"#,
    );
    let err = try_decode_classic(&doc_empty, &paths, classes.clone(), scans.clone())
        .err()
        .expect("earlier ore stage with empty band choices must be rejected");
    assert!(err.contains("missing ore choices"), "unexpected error: {err}");

    // Case B: earlier ore stage has another special turf (/turf/closed/special_b) for the same wall.
    let doc_conflict = minimal_classic_doc(
        r#"["surface"]"#,
        r#"{"stage": "ore", "level": "surface", "chance": [8, 12, 16], "profile": {"/obj/ore/iron": [10, 10, 10]}, "spread": {"/obj/ore/iron": 20}, "amount": [1, 3], "walls": {"/turf/closed/rock": {"specials": [["/turf/closed/special_b", 4]]}}},
           {"stage": "ore", "level": "surface", "chance": [8, 12, 16], "profile": {"/obj/ore/iron": [10, 10, 10]}, "spread": {"/obj/ore/iron": 20}, "amount": [1, 3], "walls": {"/turf/closed/rock": {"specials": [["/turf/closed/special_a", 4]]}}}"#,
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
    let fauna_a = r#"{"stage": "fauna", "level": "surface", "mode": "classic", "where": "1", "chance": "biome.mobs.chance * mob_chance_mult", "pick": "biome.mobs.list", "upgrade": {"chance": "mob_upgrade", "pick": "biome.dangerous"}, "megafauna": {"marker": "megafauna", "bands": [1, 2], "rerolls": 10, "pick": "biome.megafauna", "max": 1}, "spawners": {"parent": "/obj/structure/stairs", "budget": [3, 3, 3], "spacing": 24}, "anomalies": {"budget": [1, 2, 3], "spacing": 20, "tries": 400, "list": []}, "avoid": "no_ruin"}"#;
    let fauna_b = r#"{"stage": "fauna", "level": "caverns", "mode": "classic", "where": "1", "chance": "biome.mobs.chance * mob_chance_mult", "pick": "biome.mobs.list", "upgrade": {"chance": "mob_upgrade", "pick": "biome.dangerous"}, "megafauna": {"marker": "megafauna", "bands": [2], "rerolls": 10, "pick": "biome.megafauna", "max": 1}, "spawners": {"parent": "/obj/structure/stairs", "budget": [3, 3, 3], "spacing": 24}, "anomalies": {"budget": [1, 2, 3], "spacing": 20, "tries": 400, "list": []}, "avoid": "no_ruin"}"#;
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
        r#"{"stage": "ruins", "level": "surface", "theme": "classic", "budget": 10, "mineral_budget": 0, "tries": 10, "margin": 22, "templates": [{"type": "/datum/ruin/camp", "id": "camp", "width": 0, "height": 10, "cost": 5, "mineral_cost": 0, "weight": 1, "duplicates": 0, "forced": 0, "unpickable": 0, "exclude": [], "linked": []}]}"#,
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

    // Missing biomes section with an explicit tag list.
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
        {"stage": "terrain", "level": "surface", "biome": "biome", "closed": "closed", "cave": "cave", "areas": {"surface": "surface", "cave": "cave"}}
      ]
    }"#;
    let err = try_decode_classic(doc_no_biomes, &paths, classes.clone(), scans.clone())
        .err()
        .expect("terrain without biomes section must be rejected");
    assert!(err.contains("values: \"biomes\""), "unexpected error: {err}");

    // Biomes section present, but tag declares its own longer or reordered values list.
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
            {{"stage": "terrain", "level": "surface", "biome": "biome", "closed": "closed", "cave": "cave", "areas": {{"surface": "surface", "cave": "cave"}}}}
          ]
        }}"#
        );
        let err = try_decode_classic(&doc_custom_tag, &paths, classes.clone(), scans.clone())
            .err()
            .unwrap_or_else(|| panic!("expected explicit tag values {tag_values} to be rejected"));
        assert!(err.contains("values: \"biomes\""), "unexpected error: {err}");
    }

    // Empty biomes section with values: "biomes".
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
        {"stage": "terrain", "level": "surface", "biome": "biome", "closed": "closed", "cave": "cave", "areas": {"surface": "surface", "cave": "cave"}}
      ]
    }"#;
    assert!(try_decode_classic(doc_empty_biomes, &paths, classes, scans).is_err());
}

#[test]
fn p6_ruins_and_level_links_after_fauna_appear_in_encoded_plans() {
    let (paths, classes, scans) = minimal_classic_env();
    let fauna_for = |lv: &str| {
        format!(
            r#"{{"stage": "fauna", "level": "{lv}", "mode": "classic", "where": "1", "chance": "biome.mobs.chance * mob_chance_mult", "pick": "biome.mobs.list", "upgrade": {{"chance": "mob_upgrade", "pick": "biome.dangerous"}}, "megafauna": {{"marker": "megafauna", "bands": [1, 2], "rerolls": 10, "pick": "biome.megafauna", "max": 1}}, "spawners": {{"parent": "/obj/structure/stairs", "budget": [3, 3, 3], "spacing": 24}}, "anomalies": {{"budget": [1, 2, 3], "spacing": 20, "tries": 400, "list": []}}, "avoid": "no_ruin"}}"#
        )
    };

    // Single-level: fauna runs BEFORE ruins.
    let doc_ruins = minimal_classic_doc(
        r#"["surface"]"#,
        &format!(
            r#"{},
               {{"stage": "ruins", "level": "surface", "theme": "classic", "budget": 20, "mineral_budget": 0, "tries": 100, "margin": 22, "templates": [{{"type": "/datum/ruin/camp", "id": "camp", "width": 4, "height": 4, "cost": 5, "mineral_cost": 0, "weight": 10, "duplicates": 0, "forced": 1, "unpickable": 0, "exclude": [], "linked": []}}]}}"#,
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

    // Multi-level: fauna runs BEFORE level_links.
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
