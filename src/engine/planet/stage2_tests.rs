use super::*;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

struct Runner {
    workers: usize,
    progress: AtomicU8,
    stop: u8,
    polls: AtomicUsize,
    stop_poll: usize,
}
impl Runner {
    fn new(workers: usize) -> Self {
        Self {
            workers,
            progress: AtomicU8::new(0),
            stop: 101,
            polls: AtomicUsize::new(0),
            stop_poll: usize::MAX,
        }
    }
}
impl GenCx for Runner {
    fn cancelled(&self) -> bool {
        self.progress.load(Ordering::Relaxed) >= self.stop
            || self.polls.fetch_add(1, Ordering::Relaxed) >= self.stop_poll
    }
    fn seed(&self) -> u64 {
        0
    }
    fn set_progress(&self, p: u8) {
        self.progress.store(p, Ordering::Relaxed);
    }
    fn par_for(&self, n: usize, chunk: usize, f: &(dyn Fn(usize, Range<usize>) + Sync)) {
        let count = n.div_ceil(chunk);
        let visit = |i: usize| f(i, i * chunk..((i + 1) * chunk).min(n));
        if self.workers == 1 {
            (0..count).for_each(visit);
            return;
        }
        std::thread::scope(|s| {
            for w in 0..self.workers {
                s.spawn(move || {
                    for j in (w..count).step_by(self.workers) {
                        visit(count - 1 - j);
                    }
                });
            }
        });
    }
}

fn terrain() -> PlanetSpec {
    PlanetSpec {
        v: 2,
        name: "fixture".into(),
        mountain_height: 0.52,
        perlin_zoom: 17.,
        heat_shares: vec![1.; 6],
        cave_heat_shares: vec![1.; 4],
        humidity_shares: vec![1.; 5],
        ca: CaParams {
            initial_closed_chance: 47,
            iterations: 3,
            birth_limit: 4,
            death_limit: 3,
        },
        biomes: vec![
            BiomeSpec {
                key: 100,
                open: vec![(1, 7), (2, 1)],
                closed: vec![],
            },
            BiomeSpec {
                key: 200,
                open: vec![(1, 1)],
                closed: vec![(3, 1)],
            },
        ],
        overworld: vec![vec![0; 5]; 6],
        caves: vec![vec![1; 5]; 4],
    }
}

fn params(seed: u64, w: u16, h: u16, band: u8) -> GenParams {
    GenParams {
        levels: 1,
        seed,
        width: w,
        height: h,
        band,
    }
}
fn recipe() -> PlanetSpecV2 {
    let mut spec = PlanetSpecV2::new(terrain()).unwrap();
    let floor = TileClass {
        gas: Some("O2=20".into()),
        image: 1,
        base_icon_state: "sand".into(),
        icon_variants: vec![(2, "sand-a".into()), (3, "sand-b".into())],
        ..Default::default()
    };
    let rock = TileClass {
        dense: true,
        opaque: true,
        mineral_floor: Some(1),
        image: 4,
        base_icon_state: "rock".into(),
        smoothing_flags: 9,
        smoothing_groups: vec![57],
        can_smooth_with: vec![57],
        ..Default::default()
    };
    spec.tile_classes.insert(1, floor.clone());
    spec.tile_classes.insert(
        2,
        TileClass {
            turf_flags: NO_LAVA_GEN | BLOCK_FLORA_FEATURES,
            ..floor
        },
    );
    spec.tile_classes.insert(3, rock.clone());
    spec.tile_classes.insert(
        4,
        TileClass {
            mineral_amount: 5,
            base_icon_state: "vein".into(),
            ..rock
        },
    );
    spec.tile_classes.insert(
        5,
        TileClass {
            image: 6,
            base_icon_state: "lava".into(),
            gas: Some("CO2=10".into()),
            ..Default::default()
        },
    );
    spec.ore.minerals.insert(
        50,
        Mineral {
            spread_chance: 35,
            scan_state: "iron".into(),
        },
    );
    spec.ore.walls.insert(
        3,
        std::array::from_fn(|i| OreProfile {
            chance: [8, 12, 16][i],
            choices: vec![(OrePick::Mineral(50), 8), (OrePick::SpecialTurf(4), 1)],
        }),
    );
    spec.rivers = Some(RiverSpec {
        turf_type: 5,
        node_count: 4,
        spread_chance: 25.,
        spread_loss: 11.,
        detour_chance: 20.,
        biomes: None,
    });
    let pop = BiomePopulation {
        flora: vec![(Spawn::Structure(1000), 1)],
        flora_chance: 8.,
        features: vec![
            (Spawn::Structure(1001), 3),
            (Spawn::Type(1002), 2),
            (Spawn::Spawner(1003), 1),
            (Spawn::Ladder(1004), 1),
        ],
        feature_chance: 25.,
        mobs: vec![
            (Spawn::Type(2000), 4),
            (Spawn::Spawner(1003), 1),
            (Spawn::Megafauna, 1),
        ],
        dangerous: vec![(Spawn::Type(2001), 1)],
        megafauna: vec![(3000, 1)],
        mob_chance: 22.,
    };
    spec.population.insert(100, pop.clone());
    spec.population.insert(200, pop);
    for band in &mut spec.bands {
        band.anomalies = vec![(4000, 2), (4001, 1)];
    }
    spec.dock_strip_rows = 3;
    spec
}

fn column<'a>(level: &'a GeneratedLevel, name: &str) -> &'a [u8] {
    &level
        .data
        .columns
        .iter()
        .find(|c| c.name == name)
        .unwrap()
        .bytes
}
fn class_at(l: &GeneratedLevel, c: usize) -> TypeId {
    l.data.classes[usize::from(l.data.cells[c].class)]
}
fn river_at(l: &GeneratedLevel, c: usize) -> bool {
    column(l, "planet_river")[c / 8] & (1 << (c % 8)) != 0
}
fn word(bytes: &[u8], c: usize) -> u16 {
    u16::from_le_bytes(bytes[2 * c..2 * c + 2].try_into().unwrap())
}
fn flags(l: &GeneratedLevel, c: usize) -> u32 {
    u32::from_le_bytes(
        column(l, "turf_flags")[4 * c..4 * c + 4]
            .try_into()
            .unwrap(),
    )
}
fn distance(a: u32, b: u32, w: u32) -> u32 {
    (a % w).abs_diff(b % w).max((a / w).abs_diff(b / w))
}
fn level(w: u16, h: u16, turf: Vec<TypeId>) -> LevelResult {
    let n = usize::from(w) * usize::from(h);
    assert_eq!(n, turf.len());
    LevelResult {
        width: w,
        height: h,
        turf,
        area: vec![AREA_SURFACE; n],
        biome: vec![0; n],
    }
}

#[test]
fn golden_levels_match_on_eight_workers_in_reverse_order() {
    let spec = recipe();
    let mut hashes = Vec::new();
    for (seed, w, h, band) in [(41, 79, 53, 2), (0, 37, 65, 0), (u64::MAX, 63, 38, 1)] {
        let p = params(seed, w, h, band);
        let one = generate(&spec, &p, &Runner::new(1)).unwrap();
        for workers in [8, 1] {
            let again = generate(&spec, &p, &Runner::new(workers)).unwrap();
            assert_eq!(one.hash, again.hash);
            assert_eq!(one.levels, again.levels);
        }
        println!("v2 seed={seed} {w}x{h} band={band} hash={:016x}", one.hash);
        hashes.push(one.hash);
    }
    assert_eq!(
        hashes,
        [
            0x61be_5af7_d5ed_e207,
            0x064d_0220_f5f7_12e5,
            0xae49_4fc2_7b1a_4377
        ]
    );
}

#[test]
fn all_optional_keys_can_be_omitted_and_v1_stays_separate() {
    let mut t = terrain();
    t.v = 1;
    let p = params(42, 17, 29, 1);
    let old = r#gen::generate(&t, &p, &Runner::new(1)).unwrap();
    assert!(PlanetSpecV2::new(t).is_err());
    let spec = PlanetSpecV2::new(terrain()).unwrap();
    let new = generate(&spec, &p, &Runner::new(1)).unwrap();
    let l = &new.levels[0];
    for (c, &id) in old.levels[0].turf.iter().enumerate() {
        assert_eq!(class_at(l, c), id);
        assert_eq!(
            l.data.area_keys[usize::from(l.data.cells[c].area)],
            old.levels[0].area[c]
        );
        assert_eq!(
            l.biome_keys[usize::from(column(l, "generating_biome")[c])],
            spec.terrain.biomes[usize::from(old.levels[0].biome[c])].key
        );
        assert_eq!(l.data.cells[c].flags, if id == 3 { 3 } else { 0 });
        assert_eq!(flags(l, c), 0);
        assert!(!river_at(l, c));
    }
    assert!(l.plans.objects.is_empty() && l.plans.mobs.is_empty() && l.plans.anomalies.is_empty());
    assert_eq!(l.plans.eager.len(), 17 * 29);
}

#[test]
fn ore_only_enters_registered_rock_and_spreads_one_cardinal_hop() {
    let mut spec = recipe();
    spec.tile_classes.insert(8, spec.tile_classes[&3].clone());
    let source = OreProfile {
        chance: 100,
        choices: vec![(OrePick::Mineral(50), 1)],
    };
    spec.ore.minerals.get_mut(&50).unwrap().spread_chance = 100;
    spec.ore.walls.insert(
        3,
        [
            source,
            OreProfile {
                chance: 100,
                choices: vec![(OrePick::SpecialTurf(4), 1)],
            },
            OreProfile::default(),
        ],
    );
    spec.ore.walls.insert(8, Default::default());
    for seed in 0..12 {
        for band in 0..3 {
            // Unregistered floor, seed, plain rock, plain rock, existing special wall.
            let mut g = Grid::new(level(5, 1, vec![1, 3, 8, 8, 4]), &spec);
            let p = params(seed, 5, 1, band);
            ore::place(&mut g, &spec.ore, &p, &Runner::new(1)).unwrap();
            let out = encode(&g, &spec, seed, Plans::default(), &Runner::new(1)).unwrap();
            for c in 0..5 {
                let mineral = word(column(&out, "mineralType"), c);
                if band == 0 && (1..=2).contains(&c) {
                    assert_eq!(out.mineral_types[usize::from(mineral - 1)], 50);
                    assert!((1..=3).contains(&column(&out, "mineralAmt")[c]));
                    assert_eq!(
                        out.scan_states[usize::from(word(column(&out, "scan_state"), c) - 1)],
                        "iron"
                    );
                } else {
                    assert_eq!(mineral, 0);
                }
            }
            if band == 1 {
                assert_eq!(class_at(&out, 1), 4);
                assert_eq!(column(&out, "mineralAmt")[1], 5);
                assert_eq!(
                    out.mineral_floors[usize::from(word(column(&out, "turf_type"), 1) - 1)],
                    1
                );
            }
            assert_eq!(class_at(&out, 4), 4);
        }
    }
}

#[test]
fn rivers_respect_flags_ruins_biomes_and_footprint() {
    let mut s = recipe();
    s.rivers.as_mut().unwrap().biomes = Some(vec![200]);
    for seed in 0..16 {
        let mut t = terrain();
        t.v = 1;
        let p = params(seed, 37, 49, 1);
        let before = r#gen::generate(&t, &p, &Runner::new(1)).unwrap();
        let r = Rect {
            x: 10,
            y: 8,
            width: 8,
            height: 17,
        };
        let out = generate_with_ruins(&s, &p, &Runner::new(1), &[r]).unwrap();
        let l = &out.levels[0];
        let mut count = 0;
        for (c, &id) in before.levels[0].turf.iter().enumerate() {
            let (x, y) = (c % 37, c / 37);
            let ruin = (10..18).contains(&x) && (8..25).contains(&y);
            if id == 2 || ruin || before.levels[0].biome[c] != 1 {
                assert!(!river_at(l, c));
            }
            if river_at(l, c) {
                count += 1;
                assert!(matches!(class_at(l, c), 1 | 5));
                assert_eq!(word(column(l, "mineralType"), c), 0);
            }
            assert_eq!(flags(l, c) & NO_RUINS != 0, y < 3 || ruin);
        }
        assert!(count > 0);
        for plan in [
            &l.plans.objects,
            &l.plans.mobs,
            &l.plans.spawners,
            &l.plans.megafauna,
            &l.plans.anomalies,
        ] {
            for &(c, _) in plan {
                let c = c as usize;
                assert!(!river_at(l, c));
                assert!(!((10..18).contains(&(c % 37)) && (8..25).contains(&(c / 37))));
            }
        }
    }
}

#[test]
fn placement_spacing_budgets_and_exclusions_across_area_boundaries() {
    let spec = recipe();
    for seed in 0..12 {
        let out = generate(&spec, &params(seed, 81, 77, 2), &Runner::new(1)).unwrap();
        let l = &out.levels[0];
        let features: Vec<_> = l
            .plans
            .objects
            .iter()
            .copied()
            .filter(|&(_, id)| id == 1001)
            .collect();
        for (list, minimum) in [
            (&features, 8),
            (&l.plans.spawners, 24),
            (&l.plans.anomalies, 20),
        ] {
            assert!(list.len() >= 2);
            for (i, &(c, _)) in list.iter().enumerate() {
                assert!(
                    list[..i]
                        .iter()
                        .all(|&(other, _)| distance(c, other, 81) >= minimum)
                );
            }
        }
        assert!(l.plans.objects.iter().all(|&(_, id)| id != 1004));
        for (plan, budget) in [
            (&l.plans.spawners, 3),
            (&l.plans.megafauna, 1),
            (&l.plans.anomalies, 3),
        ] {
            let mut counts = [0, 0];
            for &(c, _) in plan {
                let c = c as usize;
                assert_eq!(flags(l, c) & NO_RUINS, 0);
                assert_eq!(l.data.cells[c].flags & 1, 0);
                counts[usize::from(l.data.cells[c].area)] += 1;
            }
            assert!(counts.into_iter().all(|n| n <= budget));
        }
        for &(c, _) in &l.plans.anomalies {
            assert!(
                l.plans
                    .spawners
                    .iter()
                    .chain(&l.plans.megafauna)
                    .all(|x| x.0 != c)
            );
            assert!(
                l.plans
                    .objects
                    .iter()
                    .all(|&(other, id)| c != other || id == 1002)
            );
        }
    }
}

#[test]
fn population_precedence_upgrades_sentinels_and_feature_subtypes() {
    let w = 33;
    let p = params(8, w, 1, 2);
    let mut s = recipe();
    s.bands[2].mob_upgrade_prob = 100.;
    s.bands[2].anomalies.clear();
    let mut g = Grid::new(level(w, 1, vec![1; usize::from(w)]), &s);
    g.flags[0] = BLOCK_FLORA_FEATURES;
    let mut pop = BiomePopulation {
        flora: vec![(Spawn::Type(11), 1)],
        features: vec![(Spawn::Structure(12), 1)],
        mobs: vec![(Spawn::Type(13), 1)],
        dangerous: vec![(Spawn::Type(14), 1)],
        flora_chance: 100.,
        feature_chance: 100.,
        mob_chance: 100.,
        ..Default::default()
    };
    s.population.insert(100, pop.clone());
    let run = |s: &PlanetSpecV2, g: &Grid| populate::plan(g, s, &p, &Runner::new(1)).unwrap();
    let out = run(&s, &g);
    assert_eq!(out.mobs, [(0, 14)]);
    assert_eq!(out.objects.len(), 32);
    assert!(out.objects.iter().all(|x| x.1 == 11));
    pop.flora.clear();
    s.population.insert(100, pop.clone());
    let out = run(&s, &g);
    assert_eq!(out.objects, [(1, 12), (9, 12), (17, 12), (25, 12)]);
    assert_eq!(out.mobs.len(), 29);
    pop.features = vec![(Spawn::Ladder(22), 1)];
    pop.mobs = vec![(Spawn::Megafauna, 1)];
    pop.megafauna = vec![(30, 1)];
    s.population.insert(100, pop.clone());
    g.flags[0] |= NO_RUINS;
    let out = run(&s, &g);
    assert!(out.objects.is_empty() && out.mobs.is_empty());
    assert_eq!(out.megafauna.len(), 1);
    assert_ne!(out.megafauna[0].0, 0);
    assert_eq!(out.megafauna[0].1, 30);
    s.bands[2].megafauna_allowed = false;
    let out = run(&s, &g);
    assert!(out.mobs.is_empty() && out.megafauna.is_empty());
    pop.features = vec![(Spawn::Type(22), 1)];
    s.population.insert(100, pop);
    assert_eq!(run(&s, &g).objects.len(), 32); // neighbouring item features never deduplicate

    s.structure_parents.insert(42, vec![40]);
    s.population.insert(
        100,
        BiomePopulation {
            flora: vec![(Spawn::Structure(42), 1)],
            flora_chance: 100.,
            ..Default::default()
        },
    );
    s.population.insert(
        200,
        BiomePopulation {
            features: vec![(Spawn::Structure(40), 1)],
            feature_chance: 100.,
            ..Default::default()
        },
    );
    g.flags[0] = 0;
    g.level.biome[1..].fill(1);
    assert_eq!(
        run(&s, &g).objects,
        [(0, 42), (8, 40), (16, 40), (24, 40), (32, 40)]
    );
}

#[test]
fn bitmasks_respect_diagonal_gates_borders_filters_and_area_rules() {
    let mut spec = recipe();
    let center = 4;
    let sample = |s: &PlanetSpecV2, ids: Vec<TypeId>, restricted: bool| {
        let mut base = level(3, 3, ids);
        if restricted {
            base.area[7] = AREA_CAVE;
        }
        let g = Grid::new(base, s);
        encode(&g, s, 1, Plans::default(), &Runner::new(1)).unwrap()
    };
    let l = sample(&spec, vec![3; 9], false);
    assert!(column(&l, "smoothing_junction").iter().all(|&v| v == 255));
    assert_eq!(l.data.looks.len(), 1);
    assert_eq!(l.icon_states, ["rock-255"]);
    spec.tile_classes.get_mut(&3).unwrap().smoothing_flags = 1;
    let l = sample(&spec, vec![3; 9], false);
    assert_eq!(column(&l, "smoothing_junction")[0], 1 | 4 | 16); // corner, only N, E, NE
    let mut ids = vec![3; 9];
    ids[5] = 1; // remove E: really present NE/SE no longer count
    let l = sample(&spec, ids, false);
    assert_eq!(
        column(&l, "smoothing_junction")[center],
        1 | 2 | 8 | 64 | 128
    );
    spec.smooth_areas[0] = Some(vec![AREA_SURFACE]);
    let l = sample(&spec, vec![3; 9], true);
    assert_eq!(
        column(&l, "smoothing_junction")[center],
        2 | 4 | 8 | 32 | 64
    );
    spec.tile_classes.get_mut(&3).unwrap().smoothing_flags = 2 | 8;
    let l = sample(&spec, vec![3; 9], true);
    assert_eq!(column(&l, "smoothing_junction")[center], 15);
    spec.tile_classes.get_mut(&3).unwrap().smoothing_flags = 1 | 32;
    let l = sample(&spec, vec![3; 9], false);
    assert_eq!(column(&l, "smoothing_junction")[center], 0);
    assert_eq!(l.plans.eager.len(), 9);
    spec.tile_classes.get_mut(&3).unwrap().smoothing_flags = 1 | 4;
    let l = sample(&spec, vec![3; 9], false);
    assert_eq!(
        l.icon_states[usize::from(l.data.cells[0].look)],
        "rock-21-d"
    );
    assert!(l.plans.eager.contains(&(0, 3)));
    spec.tile_classes.get_mut(&4).unwrap().smoothing_flags = 1 | 128;
    let mut ids = vec![3; 9];
    ids[7] = 4;
    let l = sample(&spec, ids, false);
    assert!(l.plans.eager.contains(&(center as u32, 3)));
}

#[test]
fn air_masks_are_symmetric_and_palette_indices_resolve_to_final_classes() {
    let mut s = recipe();
    s.tile_classes.get_mut(&2).unwrap().gas = None;
    let g = Grid::new(level(3, 2, vec![1, 1, 5, 3, 2, 1]), &s);
    let l = encode(&g, &s, 1, Plans::default(), &Runner::new(1)).unwrap();
    assert_eq!(column(&l, "atmos_adjacent_turfs"), [4, 12, 9, 0, 0, 2]);
    assert_eq!(l.gas_strings, ["O2=20", "CO2=10"]);
    assert_eq!(word(column(&l, "air"), 2), 2);
    assert_eq!(word(column(&l, "air"), 4), 0);
    assert_eq!(l.data.cells[3].flags, 3);
    for (c, cell) in l.data.cells.iter().enumerate() {
        let look = l.data.looks[usize::from(cell.look)];
        assert_eq!(
            (look.class, look.image, look.junction),
            (
                class_at(&l, c),
                cell.image,
                column(&l, "smoothing_junction")[c]
            )
        );
    }
}

#[test]
fn missing_tables_narrow_levels_and_exhausted_sites_finish_without_retries() {
    let mut s = recipe();
    s.dock_strip_rows = u16::MAX;
    for (w, h) in [(1, 1), (1, 41), (33, 1)] {
        let out = generate(&s, &params(1, w, h, 2), &Runner::new(1)).unwrap();
        let l = &out.levels[0];
        assert!(
            l.plans.spawners.is_empty()
                && l.plans.megafauna.is_empty()
                && l.plans.anomalies.is_empty()
        );
        assert!(column(l, "planet_river").iter().all(|&x| x == 0));
    }
    s.rivers.as_mut().unwrap().biomes = Some(vec![]);
    let p = params(0, 3, 3, 0);
    let out = generate(&s, &p, &Runner::new(1)).unwrap();
    assert_eq!(column(&out.levels[0], "planet_river"), [0, 0]);
    assert!(
        generate_with_ruins(
            &s,
            &p,
            &Runner::new(1),
            &[Rect {
                x: 2,
                y: 1,
                width: 2,
                height: 1
            }]
        )
        .is_err()
    );
    s.rivers.as_mut().unwrap().spread_loss = 0.;
    assert!(generate(&s, &p, &Runner::new(1)).is_err());
    s.rivers = None;
    s.bands[0].anomalies[0].1 = 0;
    assert!(s.validate().is_err());
    s.bands[0].anomalies.clear();
    s.ore.minerals.clear();
    assert!(s.validate().is_err());
}

#[test]
fn hash_covers_plans_and_palettes_and_cancellation_reaches_late_passes() {
    let s = recipe();
    let p = params(555, 65, 47, 1);
    for stop in [0, 50, 60, 72, 85] {
        let r = Runner {
            stop,
            ..Runner::new(8)
        };
        assert!(generate(&s, &p, &r).err().unwrap().contains("cancelled"));
    }
    let out = generate(&s, &p, &Runner::new(1)).unwrap();
    let mut l = out.levels.into_iter().next().unwrap();
    assert_eq!(hash_level(&l), out.hash);
    l.plans.objects.push((1, 42));
    assert_ne!(hash_level(&l), out.hash);
    l.plans.objects.pop();
    l.gas_strings[0].push('x');
    assert_ne!(hash_level(&l), out.hash);
}

#[test]
fn full_size_mixed_level_prints_timing_and_plan_counts() {
    let s = recipe();
    let out = generate(&s, &params(20261201, 255, 255, 2), &Runner::new(1)).unwrap();
    let l = &out.levels[0];
    println!(
        "v2 255x255 one worker: {} us, hash={:016x}, {} looks, {} objects, {} mob candidates, {} spawners, {} bosses, {} anomalies",
        out.gen_micros,
        out.hash,
        l.data.looks.len(),
        l.plans.objects.len(),
        l.plans.mobs.len(),
        l.plans.spawners.len(),
        l.plans.megafauna.len(),
        l.plans.anomalies.len()
    );
    assert_eq!(l.data.cells.len(), 255 * 255);
}

#[test]
fn wide_plan_prepares_real_berths_and_distributes_rivers_and_ruins() {
    let mut spec = recipe();
    spec.wide_docks = vec![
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
    ];
    spec.ruins = ruins::test_pool(8, 5);
    spec.ruins.entries[0].duplicates = true;
    let result = generate(&spec, &params(43000, 510, 510, 1), &Runner::new(1)).unwrap();
    let level = &result.levels[0];
    let berth = |c: usize| {
        spec.wide_docks.iter().any(|rect| {
            (rect.x..rect.x + rect.width).contains(&((c % 510) as u16))
                && (rect.y..rect.y + rect.height).contains(&((c / 510) as u16))
        })
    };
    let mut river_quadrants = [false; 4];
    for (c, cell) in level.data.cells.iter().enumerate() {
        if berth(c) {
            assert_eq!(cell.flags & 1, 0);
            assert_eq!(
                flags(level, c) & (NO_RUINS | NO_LAVA_GEN),
                NO_RUINS | NO_LAVA_GEN
            );
            assert!(!river_at(level, c));
        } else if river_at(level, c) {
            river_quadrants[usize::from(c % 510 >= 255) + 2 * usize::from(c / 510 >= 255)] = true;
        }
    }
    assert_eq!(river_quadrants, [true; 4]);
    assert_eq!(level.plans.ruins.len(), 4);
    for entries in [
        &level.plans.objects,
        &level.plans.mobs,
        &level.plans.spawners,
        &level.plans.anomalies,
        &level.plans.megafauna,
    ] {
        assert!(entries.iter().all(|&(c, _)| !berth(c as usize)));
    }
}

#[test]
fn river_walk_and_spread_open_rock_and_preserve_protected_banks() {
    let mut s = recipe();
    s.tile_classes.insert(
        6,
        TileClass {
            dense: true,
            ..Default::default()
        },
    );
    s.tile_classes.insert(
        7,
        TileClass {
            indestructible_floor: true,
            ..Default::default()
        },
    );
    s.rivers = Some(RiverSpec {
        turf_type: 5,
        node_count: 8,
        spread_chance: 1.5,
        spread_loss: 11.5,
        detour_chance: 0.,
        biomes: None,
    });
    let mut opened = false;
    let mut flooded = false;
    for seed in 0..12 {
        let mut g = Grid::new(level(19, 13, vec![3; 19 * 13]), &s);
        for x in 0..19 {
            let c = 12 * 19 + x; // outside the node seed rectangle, on the bank
            g.replace(c, if x % 2 == 0 { 6 } else { 7 });
        }
        // Restrict the whole last row from being reached by the walk; only its
        // spread gates could paint either of these non-mineral classes.
        rivers::carve(
            &mut g,
            &s,
            s.rivers.as_ref().unwrap(),
            seed,
            &Runner::new(1),
        )
        .unwrap();
        for c in 0..19 * 13 {
            if c / 19 == 12 {
                assert!(!g.river[c]);
            }
            if g.river[c] {
                opened |= g.level.turf[c] == 1;
                flooded |= g.level.turf[c] == 5;
                assert!(g.floor[c].is_none());
            }
        }
    }
    assert!(opened && flooded);
}

#[test]
fn population_chance_multiplier_and_anomaly_fallback_cover_sparse_ground() {
    let mut s = recipe();
    s.population.insert(
        100,
        BiomePopulation {
            mob_chance: 50.,
            mobs: vec![(Spawn::Type(42), 1)],
            ..Default::default()
        },
    );
    s.bands[0].mob_chance_mult = 0.;
    s.bands[1].mob_chance_mult = 2.;
    let mut g = Grid::new(level(64, 32, vec![1; 64 * 32]), &s);
    let run = |g: &Grid, p: &GenParams| populate::plan(g, &s, p, &Runner::new(1)).unwrap();
    assert!(run(&g, &params(7, 64, 32, 0)).mobs.is_empty());
    assert_eq!(run(&g, &params(7, 64, 32, 1)).mobs.len(), 64 * 32);
    g.flags.fill(NO_RUINS);
    g.flags[2] = 0;
    g.flags[22] = 0; // exactly 20 is allowed
    let out = run(&g, &params(7, 64, 32, 1));
    let mut sites: Vec<_> = out.anomalies.iter().map(|x| x.0).collect();
    sites.sort_unstable();
    assert_eq!(sites, [2, 22]);
}

#[test]
fn river_exclusion_flag_is_independent_of_biome_and_dock_reservation() {
    let s = recipe();
    let w = 31;
    let h = 23;
    let turf: Vec<TypeId> = (0..w * h)
        .map(|c| if c % w % 4 == 0 { 2 } else { 1 })
        .collect();
    for seed in 0..12 {
        let mut g = Grid::new(level(w as u16, h as u16, turf.clone()), &s);
        g.reserve(h as u16, &[]).unwrap();
        rivers::carve(
            &mut g,
            &s,
            s.rivers.as_ref().unwrap(),
            seed,
            &Runner::new(1),
        )
        .unwrap();
        assert!(g.river.iter().any(|marked| *marked));
        for (c, &id) in turf.iter().enumerate() {
            assert_ne!(g.flags[c] & NO_RUINS, 0);
            if id == 2 {
                assert!(!g.river[c]);
                assert_eq!(g.level.turf[c], 2);
                assert_ne!(g.flags[c] & NO_LAVA_GEN, 0);
            }
        }
    }
}

#[path = "levels_tests.rs"]
mod stacks;

#[test]
fn lighting_alone_can_promote_a_legacy_eager_site() {
    let mut spec = recipe();
    spec.tile_classes.get_mut(&3).unwrap().image = 5;
    let mut base = level(3, 3, vec![3; 9]);
    base.area[4] = AREA_CAVE;
    let mut grid = Grid::new(base, &spec);
    grid.landings = vec![false; 9];
    grid.landings[0] = true;
    let encode_grid = |g: &Grid| encode(g, &spec, 1, Plans::default(), &Runner::new(1)).unwrap();
    let result = encode_grid(&grid);
    assert!(result.image_candidates[0] && result.image_candidates[4]);
    grid.classes.get_mut(&3).unwrap().smoothing_flags |= 32;
    assert!(encode_grid(&grid).image_candidates.iter().all(|v| !v));
}
