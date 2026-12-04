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
                    let classic = emit::generate(&self.spec, &params, &NoCx(seed))
                        .unwrap_or_else(|e| {
                            panic!(
                                "{}: classic generate failed (size={size} band={band} seed={seed}): {e}",
                                self.name
                            )
                        });
                    let mut out = run::generate(&recipe, size, size, band, &NoCx(seed))
                        .unwrap_or_else(|e| {
                            panic!(
                                "{}: recipe generate failed (size={size} band={band} seed={seed}): {e}",
                                self.name
                            )
                        });
                    let (levels, hash, _) =
                        encode_classic(&mut out.layers, ctx, seed, &NoCx(seed)).unwrap_or_else(
                            |e| {
                                panic!(
                                    "{}: encode_classic failed (size={size} band={band} seed={seed}): {e}",
                                    self.name
                                )
                            },
                        );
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
        // Confirm worker-pool determinism matches single-threaded NoCx on first seed/size.
        let size = sizes[0];
        let seed = seeds[0];
        let params = GenParams {
            levels: self.levels,
            seed,
            width: size,
            height: size,
            band: 1,
        };
        let expected = emit::generate(&self.spec, &params, &NoCx(seed)).unwrap().hash;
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
