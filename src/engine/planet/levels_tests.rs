use super::*;
use std::collections::VecDeque;

// Inspect the encoded cells, exactly as the level converter consumes them.
// Flood from a single endpoint (stronger than reaching an arbitrary endpoint).
fn assert_reachable(level: &GeneratedLevel, root: usize, dry_only: bool, exterior: bool) {
    let data = &level.data;
    let w = usize::from(data.width);
    let mut blocked = vec![false; data.cells.len()];
    if exterior {
        for placement in &level.plans.ruins {
            let r = placement.rect;
            for y in r.y..r.y + r.height {
                let first = usize::from(y) * w + usize::from(r.x);
                blocked[first..first + usize::from(r.width)].fill(true);
            }
        }
    }
    let pass = |c: usize| {
        !blocked[c] && data.cells[c].flags & 1 == 0 && (!dry_only || !river_at(level, c))
    };
    assert!(pass(root));
    let mut seen = vec![false; data.cells.len()];
    let mut work = VecDeque::from([root]);
    seen[root] = true;
    while let Some(c) = work.pop_front() {
        let (x, y) = (c % w, c / w);
        for (nx, ny) in [
            (x.wrapping_sub(1), y),
            (x + 1, y),
            (x, y.wrapping_sub(1)),
            (x, y + 1),
        ] {
            if nx < w && ny < usize::from(data.height) {
                let next = ny * w + nx;
                if !seen[next] && pass(next) {
                    seen[next] = true;
                    work.push_back(next);
                }
            }
        }
    }
    assert!((0..seen.len()).all(|c| !pass(c) || seen[c]));
}

fn verify(result: &PlanetResultV2, spec: &PlanetSpecV2) {
    let levels = &result.levels;
    let mut roots = vec![None; levels.len()];
    for (i, level) in levels.iter().enumerate() {
        let sites = &level.plans.links;
        if i + 1 == levels.len() {
            assert!(sites.is_empty());
            break;
        }
        let settings = &spec.level_specs[i];
        assert!((1..=usize::from(settings.links_down)).contains(&sites.len()));
        for (j, &(cell, object)) in sites.iter().enumerate() {
            assert_eq!(object, settings.link_type);
            for &(other, _) in &sites[..j] {
                assert!(
                    distance(cell, other, level.data.width.into()) >= settings.link_spacing.into()
                );
            }
            for depth in [i, i + 1] {
                let l = &levels[depth];
                let c = cell as usize;
                roots[depth] = Some(c);
                assert_eq!(l.data.cells[c].flags & 1, 0);
                assert!(!river_at(l, c));
                assert_ne!(flags(l, c) & NO_RUINS, 0);
                let turf = class_at(l, c);
                if let Some(id) = spec.level_specs[depth].landing_turf {
                    assert_eq!(turf, id);
                }
                assert!(l.plans.eager.contains(&(cell, turf)));
                for plan in [
                    &l.plans.objects,
                    &l.plans.mobs,
                    &l.plans.spawners,
                    &l.plans.megafauna,
                    &l.plans.anomalies,
                ] {
                    assert!(plan.iter().all(|row| row.0 != cell));
                }
            }
        }
    }
    for (root, level) in roots.into_iter().zip(levels) {
        let root = root.expect("each level has an incident link");
        for exterior in [false, true] {
            assert_reachable(level, root, false, exterior);
            assert_reachable(level, root, true, exterior);
        }
    }
}

#[test]
fn stacked_open_space_and_both_link_ends_are_connected() {
    let mut spec = recipe();
    spec.level_specs[0].link_type = Some(601);
    spec.level_specs[1].link_type = Some(602);
    spec.level_specs[1].landing_turf = Some(2);
    for count in [2, 3] {
        for (w, h) in [(1, 1), (1, 19), (27, 1), (23, 37), (64, 43)] {
            for seed in [0, 41, u64::MAX] {
                let p = GenParams {
                    levels: count,
                    ..params(seed, w, h, 2)
                };
                let result = generate(&spec, &p, &Runner::new(1)).unwrap();
                assert_eq!(result.levels.len(), usize::from(count));
                verify(&result, &spec);
                for level in &result.levels[1..] {
                    assert_eq!(level.data.area_keys, [AREA_CAVE]);
                }
            }
        }
    }
}

#[test]
fn relocates_provisional_footprints_and_reports_fixed_enclosures() {
    let w = 65usize;
    let seed = 410001;
    let rect = |x, y, width, height| Rect {
        x,
        y,
        width,
        height,
    };
    let proposed = rect(28, 28, 5, 5);
    for exterior in [false, true] {
        let fixed = if exterior {
            vec![rect(27, 28, 1, 8), rect(33, 28, 1, 8), rect(28, 35, 5, 1)]
        } else {
            vec![]
        };
        let mut turf = vec![1; w * w];
        if !exterior {
            for y in 29..32 {
                for x in 29..32 {
                    turf[y * w + x] = 3;
                }
            }
            turf[30 * w + 30] = 1;
        }
        let make = || {
            Grid::new(
                LevelResult {
                    width: w as u16,
                    height: w as u16,
                    turf: turf.clone(),
                    area: vec![0; w * w],
                    biome: vec![0; w * w],
                },
                &recipe(),
            )
        };
        let mut grid = make();
        grid.reserve(0, &fixed).unwrap();
        let base = grid.flags.clone();
        grid.reserve(0, &[proposed]).unwrap();
        let mut placements = [ruins::Placement {
            kind: 128,
            rect: proposed,
        }];
        ruins::topology::repair(
            &mut grid,
            &base,
            &fixed,
            &mut placements,
            seed,
            &Runner::new(1),
        )
        .unwrap();
        assert_ne!(placements[0].rect, proposed);
        assert_eq!(placements[0].kind, 128);
        assert_eq!(grid.level.turf, turf);

        let mut fixed = fixed;
        fixed.push(proposed);
        let mut grid = make();
        grid.reserve(0, &fixed).unwrap();
        let base = grid.flags.clone();
        let assess = Runner::new(1);
        let reason =
            ruins::topology::repair(&mut grid, &base, &fixed, &mut [], seed, &assess).unwrap_err();
        for detail in [
            "seed=410001",
            "depth=0",
            "component=",
            "fixed=[Rect",
            "candidates=0",
        ] {
            assert!(reason.contains(detail), "{reason}");
        }
        // The same masked grid has the same initial flood. Cancel at the
        // next poll, when the last rectangle is movable and its search begins.
        fixed.pop();
        let mut grid = make();
        grid.reserve(0, &fixed).unwrap();
        let base = grid.flags.clone();
        grid.reserve(0, &[proposed]).unwrap();
        placements[0].rect = proposed;
        let cancel = Runner {
            stop_poll: assess.polls.load(Ordering::Relaxed),
            ..Runner::new(1)
        };
        let error =
            ruins::topology::repair(&mut grid, &base, &fixed, &mut placements, seed, &cancel)
                .unwrap_err();
        assert!(error.contains("cancelled"), "{error}");
    }
}

#[test]
fn stack_is_identical_across_worker_counts_and_hashes_links() {
    let mut spec = recipe();
    spec.level_specs[0].links_down = 4;
    spec.level_specs[0].link_spacing = 5;
    spec.ruins = ruins::test_pool(5, 5);
    let p = GenParams {
        levels: 3,
        ..params(410001, 79, 53, 1)
    };
    let one = generate(&spec, &p, &Runner::new(1)).unwrap();
    let four = generate(&spec, &p, &Runner::new(4)).unwrap();
    assert_eq!(one.hash, four.hash);
    assert_eq!(one.levels, four.levels);
    verify(&one, &spec);
    assert_eq!(one.levels[0].plans.links.len(), 4);
    assert_ne!(one.levels[1].data, one.levels[2].data);
    spec.level_specs[0].link_type = Some(1234);
    let changed = generate(&spec, &p, &Runner::new(1)).unwrap();
    assert_eq!(one.levels[0].data, changed.levels[0].data);
    assert_ne!(one.hash, changed.hash);
}

#[test]
fn stack_plans_surface_ruins_and_disjoint_links_across_worker_counts() {
    let mut spec = recipe();
    spec.terrain.caves.clear(); // Keep the protected terrain walkable.
    spec.ruins = ruins::test_pool(20, 22);
    spec.level_specs[0].links_down = 32;
    spec.level_specs[0].link_spacing = 1;
    let p = GenParams {
        levels: 3,
        ..params(410001, 65, 67, 1)
    };

    // The border leaves one legal ruin corner (22, 22). Reserve everything
    // outside the footprint except a column of 22 possible surface landings.
    let rect = |x, y, width, height| Rect {
        x,
        y,
        width,
        height,
    };
    let reserved = [
        rect(0, 0, 65, 22),
        rect(0, 44, 65, 23),
        rect(0, 22, 22, 22),
        rect(43, 22, 22, 22),
    ];
    let run = |workers| generate_with_ruins(&spec, &p, &Runner::new(workers), &reserved).unwrap();
    let mut one = run(1);
    let four = run(4);
    assert_eq!(one.levels, four.levels);
    assert_eq!(one.hash, four.hash);
    assert_eq!(one.levels.len(), 3);
    verify(&one, &spec);

    let (surface, deeper) = one.levels.split_first_mut().unwrap();
    assert!(deeper.iter().all(|level| level.plans.ruins.is_empty()));
    assert_eq!(surface.plans.ruins.len(), 1);
    let footprint = surface.plans.ruins[0].rect;
    assert_eq!(footprint, rect(22, 22, 20, 22));
    assert_eq!(surface.plans.links.len(), 22);
    for &(cell, _) in &surface.plans.links {
        let w = u32::from(p.width);
        assert_eq!(cell % w, 42);
        assert!((22..44).contains(&(cell / w)));
    }
    for y in footprint.y..footprint.y + footprint.height {
        for x in footprint.x..footprint.x + footprint.width {
            let cell = usize::from(y) * usize::from(p.width) + usize::from(x);
            assert_ne!(flags(surface, cell) & NO_RUINS, 0);
            assert!(!river_at(surface, cell));
        }
    }

    let hash = hash_level(surface);
    surface.plans.ruins[0].kind += 1;
    assert_ne!(hash_level(surface), hash);
}

#[test]
fn walls_without_natural_landings_and_overworld_only_recipes() {
    let mut spec = recipe();
    spec.terrain.ca.iterations = 0;
    for s in &mut spec.level_specs {
        s.initial_closed_chance = 100;
        s.cave_only = true;
        s.rivers = false;
        s.link_spacing = 4;
    }
    let p = GenParams {
        levels: 3,
        ..params(8, 31, 29, 0)
    };
    let solid = generate(&spec, &p, &Runner::new(1)).unwrap();
    verify(&solid, &spec);
    for l in &solid.levels {
        assert!(l.data.cells.iter().any(|c| c.flags & 1 != 0));
    }
    spec.terrain.caves.clear();
    let open = generate(&spec, &p, &Runner::new(1)).unwrap();
    verify(&open, &spec);
    for l in &open.levels {
        assert!(l.data.cells.iter().all(|c| c.flags & 1 == 0));
    }
}

#[test]
fn stack_respects_ruin_reservations_and_cancellation() {
    let spec = recipe();
    let p = GenParams {
        levels: 3,
        ..params(22, 30, 20, 0)
    };
    let blocked = Rect {
        x: 0,
        y: 0,
        width: 30,
        height: 20,
    };
    assert!(
        generate_with_ruins(&spec, &p, &Runner::new(1), &[blocked])
            .err()
            .unwrap()
            .contains("link site")
    );
    let partial = Rect {
        x: 5,
        y: 6,
        width: 3,
        height: 4,
    };
    let result = generate_with_ruins(&spec, &p, &Runner::new(4), &[partial]).unwrap();
    for (c, _) in &result.levels[0].plans.links {
        assert!(!(5..8).contains(&(c % 30)) || !(6..10).contains(&(c / 30)));
    }
    let cx = Runner {
        stop: 60,
        ..Runner::new(4)
    };
    assert!(
        generate(&spec, &p, &cx)
            .err()
            .unwrap()
            .contains("cancelled")
    );
    for count in [0, 4] {
        let p = GenParams {
            levels: count,
            ..p.clone()
        };
        assert!(generate(&spec, &p, &Runner::new(1)).is_err());
    }
}

#[test]
#[ignore = "single-run full stack timings on demand"]
fn stack_generation_times() {
    let spec = recipe();
    for size in [123, 255] {
        let p = GenParams {
            levels: 3,
            ..params(410001, size, size, 1)
        };
        let result = generate(&spec, &p, &Runner::new(4)).unwrap();
        println!(
            "WP44 {size}x{size}x3 seed={} band={} workers=4 gen_us={} hash={:016x}",
            p.seed, p.band, result.gen_micros, result.hash
        );
    }
}
