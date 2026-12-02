use std::ops::Range;
use std::sync::atomic::{AtomicU8, Ordering};

use super::*;

struct Runner {
    workers: usize,
    progress: AtomicU8,
    cancel_at: Option<u8>,
}

impl Runner {
    fn new(workers: usize) -> Self {
        Self {
            workers,
            progress: AtomicU8::new(0),
            cancel_at: None,
        }
    }
}

impl GenCx for Runner {
    fn seed(&self) -> u64 {
        0
    }
    fn cancelled(&self) -> bool {
        self.cancel_at
            .is_some_and(|at| self.progress.load(Ordering::Relaxed) >= at)
    }
    fn set_progress(&self, percent: u8) {
        self.progress.store(percent, Ordering::Relaxed);
    }
    fn par_for(&self, len: usize, chunk: usize, body: &(dyn Fn(usize, Range<usize>) + Sync)) {
        let count = len.div_ceil(chunk);
        let visit = |i: usize| body(i, i * chunk..((i + 1) * chunk).min(len));
        if self.workers == 1 {
            (0..count).for_each(visit);
        } else {
            std::thread::scope(|scope| {
                for worker in 0..self.workers {
                    scope.spawn(move || {
                        // Deliberately dispatch from the far end of the level.
                        for i in (worker..count).step_by(self.workers) {
                            visit(count - 1 - i);
                        }
                    });
                }
            });
        }
    }
}

fn params(seed: u64, width: u16, height: u16) -> GenParams {
    GenParams {
        levels: 1,
        seed,
        width,
        height,
        band: 1,
    }
}

fn spec() -> PlanetSpec {
    // Each matrix cell has its own biome and disjoint sets of turf IDs.
    let biomes = (0..50)
        .map(|i| {
            let base = 1000 + 4 * i;
            BiomeSpec {
                key: 100 + i,
                open: vec![(base, 1), (base + 1, 3)],
                closed: if i >= 30 {
                    vec![(base + 2, 2), (base + 3, 1)]
                } else {
                    vec![]
                },
            }
        })
        .collect();
    let matrix = |start: u16, rows: u16| {
        (0..rows)
            .map(|r| (0..5).map(|c| start + 5 * r + c).collect())
            .collect()
    };
    PlanetSpec {
        v: 1,
        name: "fixture".into(),
        mountain_height: 0.5,
        perlin_zoom: 19.0,
        heat_shares: vec![20., 20., 20., 5., 15., 20.],
        cave_heat_shares: vec![25.; 4],
        humidity_shares: vec![20.; 5],
        ca: CaParams {
            initial_closed_chance: 45,
            iterations: 20,
            birth_limit: 4,
            death_limit: 3,
        },
        biomes,
        overworld: matrix(0, 6),
        caves: matrix(30, 4),
    }
}

fn two_biomes() -> PlanetSpec {
    let mut s = spec();
    s.biomes = vec![
        BiomeSpec {
            key: 10,
            open: vec![(101, 1), (102, 3)],
            closed: vec![],
        },
        BiomeSpec {
            key: 20,
            open: vec![(201, 1)],
            closed: vec![(202, 1)],
        },
    ];
    s.overworld = vec![vec![0; 5]; 6];
    s.caves = vec![vec![1; 5]; 4];
    s
}

#[test]
fn three_golden_levels() {
    let mut surface = spec();
    surface.caves.clear();
    let mut cave = spec();
    cave.overworld.clear();
    cave.ca.iterations = 2;
    let cases = [
        (two_biomes(), params(12345, 16, 16)),
        (surface, params(0, 79, 31)),
        (cave, params(u64::MAX, 37, 65)),
    ];
    let hashes = cases.map(|(s, p)| {
        let output = generate(&s, &p, &Runner::new(1)).unwrap();
        assert_eq!(output.levels.len(), 1);
        let level = &output.levels[0];
        assert_eq!(output.hash, hash_level(level));
        if s.biomes.len() == 2 {
            let counts =
                [101, 102, 201, 202].map(|t| level.turf.iter().filter(|&&id| id == t).count());
            assert_eq!(counts, [6, 23, 106, 121]);
            assert_eq!(level.area.iter().filter(|&&a| a == AREA_CAVE).count(), 227);
            println!(
                "16x16 fixture: hash={:016x} counts[101,102,201,202]={counts:?}",
                output.hash
            );
        }
        output.hash
    });
    println!("golden hashes: {hashes:016x?}");
    assert_eq!(
        hashes,
        [
            0x5cf5_7e51_6204_1767,
            0x980e_e33c_fac2_ad73,
            0x1303_b8a4_9efc_9227
        ]
    );
}

#[test]
fn hash_encodes_dimensions_and_columns_little_endian() {
    let level = LevelResult {
        width: 2,
        height: 1,
        turf: vec![0x12345678, 0x90abcdef],
        area: vec![0, 1],
        biome: vec![0x0102, 0x0304],
    };
    assert_eq!(hash_level(&level), 0x0d9e_6bec_af18_8f86);
}

#[test]
fn worker_count_and_repeats_preserve_every_column() {
    let s = spec();
    let p = params(0xbadc0ffee, 183, 91);
    let reference = generate(&s, &p, &Runner::new(1)).unwrap();
    let a = &reference.levels[0];
    for workers in [8, 1, 8] {
        let cx = Runner::new(workers);
        let b = generate(&s, &p, &cx).unwrap();
        assert_eq!(b.hash, reference.hash);
        assert_eq!(cx.progress.load(Ordering::Relaxed), 100);
        let b = &b.levels[0];
        assert_eq!((a.width, a.height), (b.width, b.height));
        assert_eq!(a.turf, b.turf);
        assert_eq!(a.area, b.area);
        assert_eq!(a.biome, b.biome);
    }
}

#[test]
fn uniform_noise_matches_climate_shares_and_turf_lists_over_200_seeds() {
    let cx = Runner::new(1);
    let mut s = spec();
    s.ca.iterations = 0;
    s.cave_heat_shares = vec![10., 20., 30., 40.];
    s.humidity_shares = vec![30., 0., 10., 40., 20.];
    let mut surface = [0; 6];
    let mut cave = [0; 4];
    let mut humidity = [0; 5];
    let mut open_tickets = [0; 2];
    for seed in 0..200 {
        let p = params(seed, 64, 64);
        let mask = CaveMask::build(64, 64, &s.ca, seed, &cx).unwrap();
        let fields = [11, 12, 13].map(|domain| noise::stream(seed, domain));
        let uniform = |field: Field, x, y| {
            let n = noise::draw(fields[field as usize], noise::coordinate(x, y), 1 << 24);
            n as f32 / (1 << 24) as f32
        };
        let level = fill_level(&s, &p, &cx, Some(&mask), uniform).unwrap();
        for i in 0..level.turf.len() {
            let x = i % 64;
            let y = i / 64;
            let high = uniform(Field::Height, x as i32, y as i32) > s.mountain_height;
            assert_eq!(level.area[i], if high { AREA_CAVE } else { AREA_SURFACE });
            let b = usize::from(level.biome[i]);
            if high {
                cave[(b - 30) / 5] += 1;
            } else {
                surface[b / 5] += 1;
            }
            humidity[b % 5] += 1;
            let biome = &s.biomes[b];
            let list = if high && mask.closed(x, y) {
                &biome.closed
            } else {
                open_tickets[usize::from(level.turf[i] == biome.open[1].0)] += 1;
                &biome.open
            };
            assert!(list.iter().any(|&(turf, _)| turf == level.turf[i]));
        }
    }
    fn compare(counts: &[u32], shares: &[f32]) {
        let total = f64::from(counts.iter().sum::<u32>());
        let mut max_error = 0.0_f64;
        for (&count, &share) in counts.iter().zip(shares) {
            let percent = 100.0 * f64::from(count) / total;
            let error = (percent - f64::from(share)).abs();
            assert!(
                error <= f64::from(share) * 0.02,
                "{counts:?} -> {percent}% vs {share}%"
            );
            max_error = max_error.max(error);
        }
        println!("counts={counts:?}, max error={max_error:.3} percentage points");
    }
    compare(&surface, &s.heat_shares);
    compare(&cave, &s.cave_heat_shares);
    compare(&humidity, &s.humidity_shares);
    compare(&open_tickets, &[25., 75.]);
}

#[test]
fn jitter_is_shared_and_height_equality_is_surface() {
    let cx = Runner::new(1);
    let s = spec();
    let p = params(9827, 23, 17);
    let mask = CaveMask::build(p.width, p.height, &s.ca, p.seed, &cx).unwrap();
    // Record the exact coordinates used on a single worker.
    let reads = Mutex::new(Vec::new());
    let level = fill_level(&s, &p, &cx, Some(&mask), |field, x, y| {
        reads.lock().unwrap().push((field as usize, x, y));
        if x % 2 == 0 { 0.5 } else { 0.75 }
    })
    .unwrap();
    let reads = reads.into_inner().unwrap();
    assert_eq!(reads.len(), level.turf.len() * 3);
    let mut drifts = BTreeSet::new();
    for (i, tile) in reads.chunks_exact(3).enumerate() {
        let x = (i % 23) as i32;
        let y = (i / 23) as i32;
        assert_eq!(tile[0].0, Field::Heat as usize);
        assert_eq!(tile[1], (Field::Humidity as usize, tile[0].1, tile[0].2));
        assert_eq!(tile[2], (Field::Height as usize, x, y));
        let drift = (tile[0].1 - x, tile[0].2 - y);
        assert!(drift.0.abs() <= 2 && drift.1.abs() <= 2);
        drifts.insert(drift);
        assert_eq!(
            level.area[i],
            if x % 2 == 0 { AREA_SURFACE } else { AREA_CAVE }
        );
    }
    assert_eq!(drifts.len(), 25);
}

#[test]
fn bands_handle_equality_zero_and_negative_shares() {
    let b = Bands::new(&[-4., 1., 0., 3.]);
    assert_eq!(
        [0., 0.125, 0.25, 0.2501, 1.].map(|v| b.index(v)),
        [0, 1, 1, 3, 3]
    );
    let b = Bands::new(&[0., -2., 0., 0.]);
    assert_eq!(
        [0., 0.2499, 0.25, 0.75, 1.].map(|v| b.index(v)),
        [0, 0, 1, 3, 3]
    );
}

#[test]
fn climate_indexes_the_supplied_matrix_in_heat_humidity_order() {
    let cx = Runner::new(1);
    let mut s = spec();
    s.heat_shares.fill(1.);
    for matrix in [&mut s.overworld, &mut s.caves] {
        matrix.rotate_left(1);
        for row in matrix {
            row.reverse();
        }
    }
    let p = params(0, 1, 1);
    let mask = CaveMask::build(1, 1, &s.ca, p.seed, &cx).unwrap();
    for (height, matrix) in [(0., &s.overworld), (1., &s.caves)] {
        for (r, row) in matrix.iter().enumerate() {
            for (c, &expected) in row.iter().enumerate() {
                let level = fill_level(&s, &p, &cx, Some(&mask), |field, _, _| match field {
                    Field::Heat => (r as f32 + 0.5) / matrix.len() as f32,
                    Field::Humidity => (c as f32 + 0.5) / row.len() as f32,
                    Field::Height => height,
                })
                .unwrap();
                assert_eq!(level.biome, [expected]);
            }
        }
    }
}

#[test]
fn malformed_specs_and_params_return_field_errors() {
    fn invalid(edit: impl FnOnce(&mut PlanetSpec), field: &str) {
        let mut s = spec();
        edit(&mut s);
        assert!(validate(&s).unwrap_err().contains(field));
    }
    invalid(|s| s.v = 2, "version");
    invalid(|s| s.perlin_zoom = 0., "perlin_zoom");
    invalid(|s| s.mountain_height = f32::NAN, "mountain_height");
    invalid(|s| s.heat_shares.truncate(5), "heat_shares");
    invalid(|s| s.humidity_shares[0] = f32::INFINITY, "humidity_shares");
    invalid(
        |s| s.ca.initial_closed_chance = 101,
        "initial_closed_chance",
    );
    invalid(
        |s| {
            s.caves.clear();
            s.overworld.clear();
        },
        "overworld",
    );
    invalid(|s| s.overworld.truncate(5), "overworld");
    invalid(|s| s.caves[2].truncate(4), "caves[2]");
    invalid(|s| s.caves[1][4] = 500, "missing biome");
    invalid(|s| s.biomes[0].key = s.biomes[1].key, "duplicate biome");
    invalid(|s| s.biomes[0].open.clear(), "open");
    invalid(|s| s.biomes[30].closed.clear(), "closed");
    invalid(|s| s.biomes[0].open[0].1 = 0, "weight");
    let s = spec();
    for (p, field) in [
        (params(1, 0, 15), "width"),
        (params(1, 15, 0), "height"),
        (
            GenParams {
                band: 3,
                ..params(1, 1, 1)
            },
            "band",
        ),
    ] {
        assert!(
            generate(&s, &p, &Runner::new(1))
                .err()
                .unwrap()
                .contains(field)
        );
    }
}

#[test]
fn narrow_rectangles_and_single_matrix_fallbacks() {
    for (w, h) in [(1, 1), (1, 19), (31, 1)] {
        for area in [AREA_SURFACE, AREA_CAVE] {
            let mut s = spec();
            if area == AREA_SURFACE {
                s.caves.clear();
                s.mountain_height = -1.0;
            } else {
                s.overworld.clear();
                s.mountain_height = 1.0;
            }
            let result = generate(&s, &params(8, w, h), &Runner::new(1)).unwrap();
            assert_eq!(
                result.levels[0].area,
                vec![area; usize::from(w) * usize::from(h)]
            );
        }
    }
}

#[test]
fn cancellation_drops_partial_results() {
    for cancel_at in [0, 15, 55, 95] {
        let cx = Runner {
            cancel_at: Some(cancel_at),
            ..Runner::new(1)
        };
        let result = generate(&spec(), &params(7, 71, 93), &cx);
        assert!(result.err().unwrap().contains("cancelled"));
        assert!(cx.progress.load(Ordering::Relaxed) < 100);
    }
}

#[test]
fn cave_smoothing_observes_open_guards_and_strict_birth_and_death_limits() {
    let cx = Runner::new(1);
    let mut ca = CaParams {
        initial_closed_chance: 100,
        iterations: 1,
        birth_limit: 5,
        death_limit: 5,
    };
    let mask = CaveMask::build(3, 2, &ca, 42, &cx).unwrap();
    // At the low/low corner only three neighbours exist. At the low edge
    // five survive equality. The high edges have the extra simulated cells.
    assert!(!mask.closed(0, 0));
    assert!(mask.closed(0, 1));
    ca.death_limit = 8;
    let mask = CaveMask::build(3, 2, &ca, 42, &cx).unwrap();
    assert!(!mask.closed(2, 0));
    assert!(mask.closed(2, 1));

    ca.initial_closed_chance = 43;
    ca.iterations = 0;
    ca.birth_limit = 4;
    ca.death_limit = 3;
    let start = CaveMask::build(19, 13, &ca, 42, &cx).unwrap();
    ca.iterations = 1;
    let next = CaveMask::build(19, 13, &ca, 42, &cx).unwrap();
    let mut transitions = [[0; 2]; 2];
    for y in 1..12 {
        for x in 1..18 {
            let mut n = 0;
            for j in y - 1..=y + 1 {
                for i in x - 1..=x + 1 {
                    if (i, j) != (x, y) && start.closed(i, j) {
                        n += 1;
                    }
                }
            }
            let before = start.closed(x, y);
            let after = next.closed(x, y);
            assert_eq!(after, if before { n >= 3 } else { n > 4 });
            transitions[usize::from(before)][usize::from(after)] += 1;
        }
    }
    assert!(transitions.iter().flatten().all(|&count| count != 0));
}

#[test]
fn single_worker_255_square_timing() {
    let mut s = spec();
    s.perlin_zoom = 65.0;
    s.mountain_height = 0.85;
    let out = generate(&s, &params(20261201, 255, 255), &Runner::new(1)).unwrap();
    assert_eq!(out.levels[0].turf.len(), 255 * 255);
    println!(
        "255x255, 20 CA iterations, 1 worker: {} us, hash={:016x}",
        out.gen_micros, out.hash
    );
}
