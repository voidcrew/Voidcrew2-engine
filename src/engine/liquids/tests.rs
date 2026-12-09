use super::*;
use crate::engine::liquids::step::{EmptyLookup, step_serial, step_with};
use std::thread;

fn water_world(w: u16, h: u16, d: u16) -> (Liquids, u8) {
    let mut liq = Liquids::new((w, h, d));
    let mut water = LiquidKind::new(0, "water".into());
    water.spread_min = 1;
    let id = liq.register_kind(water).unwrap();
    (liq, id)
}

fn wall_box(liq: &mut Liquids, z: u16, x0: u16, y0: u16, x1: u16, y1: u16) {
    for x in x0..=x1 {
        liq.set_tile(x, y0, z, Some(TILE_SOLID), None);
        liq.set_tile(x, y1, z, Some(TILE_SOLID), None);
    }
    for y in y0..=y1 {
        liq.set_tile(x0, y, z, Some(TILE_SOLID), None);
        liq.set_tile(x1, y, z, Some(TILE_SOLID), None);
    }
}

fn step_threaded(liq: &mut Liquids, threads: usize) -> step::StepReport {
    if threads <= 1 {
        return step_serial(liq, &EmptyLookup);
    }
    step_with(liq, &EmptyLookup, |len, body| {
        if len <= 1 {
            if len == 1 {
                body(0..1);
            }
            return;
        }
        let workers = threads.min(len);
        let chunk = len.div_ceil(workers);
        thread::scope(|s| {
            for t in 0..workers {
                let start = t * chunk;
                let end = (start + chunk).min(len);
                if start < end {
                    s.spawn(move || body(start..end));
                }
            }
        });
    })
}

fn snapshot_all(liq: &Liquids) -> Vec<(u16, u16, u16, u8, u32, u8)> {
    let mut rows = Vec::new();
    for (&z, level) in &liq.levels {
        for (&cc, chunk) in &level.chunks {
            for idx in 0..CHUNK_CELLS {
                if chunk.amount[idx] > 0 {
                    let (x, y) = cell_xy(cc, idx);
                    rows.push((z, x, y, chunk.kind[idx], chunk.amount[idx], chunk.band[idx]));
                }
            }
        }
    }
    rows
}

#[test]
fn conservation_and_settling_in_sealed_basin() {
    let (mut liq, water) = water_world(20, 20, 1);
    // 5x5 interior basin at x=3..=7, y=3..=7 (25 tiles).
    wall_box(&mut liq, 1, 2, 2, 8, 8);
    let poured = 25_000u32;
    let (added, _, _) = liq.add_liquid(5, 5, 1, water, poured, 0);
    assert_eq!(added, poured);

    let mut settled_step = None;
    for step in 1..=600 {
        step_serial(&mut liq, &EmptyLookup);
        assert_eq!(
            liq.total_volume(),
            u64::from(poured),
            "exact volume conservation failed at step {step}"
        );
        if liq.total_active_tiles() == 0 {
            settled_step = Some(step);
            break;
        }
    }
    assert!(settled_step.is_some(), "basin failed to settle within 600 steps");

    let mut min_amt = u32::MAX;
    let mut max_amt = 0u32;
    for y in 3..=7 {
        for x in 3..=7 {
            let (k, a, b) = liq.levels[&1].get_cell(x, y);
            assert_eq!(k, water);
            assert!(b == 3 || b == 4, "expected deep/full band near 1000, got {b} (amt={a})");
            min_amt = min_amt.min(a);
            max_amt = max_amt.max(a);
        }
    }
    // Every adjacent pair differs by <= 1, so across 5x5 the whole pool is flat within a few units.
    assert!(
        max_amt - min_amt <= 4,
        "poured column did not end flat: min={min_amt} max={max_amt}"
    );
    // Active set stays quiet on further steps.
    let report = step_serial(&mut liq, &EmptyLookup);
    assert_eq!(report.active_cells, 0);
}

#[test]
fn determinism_identical_for_1_4_and_8_workers_and_repeat_runs() {
    let run = |workers: usize| -> (Vec<(u16, u16, u16, u8, u32, u8)>, Vec<MixNotice>) {
        let mut liq = Liquids::new((64, 64, 2));
        let water = liq.register_kind(LiquidKind::new(0, "water".into())).unwrap();
        let mut lava = LiquidKind::new(0, "lava".into());
        lava.flow_rate = 300;
        let lava = liq.register_kind(lava).unwrap();
        liq.set_stack(2, 1, 0, Some(0));
        liq.set_stack(1, 0, 2, Some(1));
        // Span multiple 16x16 chunk boundaries (x=15..18, y=15..18, x=31..34).
        liq.set_tile(16, 16, 2, Some(TILE_OPEN_BELOW), None);
        liq.set_tile(17, 16, 2, Some(TILE_OPEN_BELOW), None);
        liq.set_block(18, 16, 1, DIR_EAST);
        liq.add_liquid(15, 16, 2, water, 12_000, 0);
        liq.add_liquid(20, 16, 2, lava, 9_000, 0);
        liq.add_liquid(32, 32, 1, water, 15_000, 0);
        liq.add_liquid(34, 32, 1, lava, 8_000, 0);

        let mut mixes = Vec::new();
        for _ in 0..40 {
            let r = step_threaded(&mut liq, workers);
            mixes.extend(r.mix_notices);
        }
        assert_eq!(liq.total_volume(), 44_000);
        (snapshot_all(&liq), mixes)
    };

    let (s1, m1) = run(1);
    let (s1_again, m1_again) = run(1);
    let (s4, m4) = run(4);
    let (s8, m8) = run(8);

    assert_eq!(s1, s1_again, "repeated single-thread runs diverged");
    assert_eq!(m1, m1_again, "repeated mix notices diverged");
    assert_eq!(s1, s4, "1-worker vs 4-worker state diverged");
    assert_eq!(m1, m4, "1-worker vs 4-worker mix notices diverged");
    assert_eq!(s1, s8, "1-worker vs 8-worker state diverged");
    assert_eq!(m1, m8, "1-worker vs 8-worker mix notices diverged");
    assert!(!m1.is_empty(), "expected mixed-kind collision notices");
}

#[test]
fn falling_between_stacked_levels_and_filling_cave_below() {
    let (mut liq, water) = water_world(16, 16, 2);
    liq.set_stack(2, 1, 0, Some(0));
    liq.set_stack(1, 0, 2, Some(1));
    // Upper gorge at (5,5,2) open to cave below (5,5,1).
    liq.set_tile(5, 5, 2, Some(TILE_OPEN_BELOW), None);
    // Cave below is a sealed 1x1 pit so it fills to full_amount=1000 and backs up on z=2!
    wall_box(&mut liq, 1, 4, 4, 6, 6);
    wall_box(&mut liq, 2, 4, 4, 6, 6);

    liq.add_liquid(5, 5, 2, water, 1600, 0);
    for _ in 0..10 {
        step_serial(&mut liq, &EmptyLookup);
    }
    assert_eq!(liq.total_volume(), 1600);
    assert_eq!(liq.levels[&1].get_cell(5, 5).1, 1000, "pit below should cap at full_amount");
    assert_eq!(liq.levels[&2].get_cell(5, 5).1, 600, "excess should remain on upper level");
    assert_eq!(liq.total_active_tiles(), 0, "full pit + backed-up hole should settle quiet");

    // Now knock out the east wall of the cave pit: water drains out and the upper 600 falls down!
    liq.set_tile(6, 5, 1, None, None);
    for _ in 0..80 {
        step_serial(&mut liq, &EmptyLookup);
    }
    assert_eq!(liq.total_volume(), 1600);
    assert_eq!(liq.levels[&2].get_cell(5, 5).1, 0, "upper hole should drain completely once cave opens");
}

#[test]
fn directional_edge_blocks_and_hatches_block_until_opened() {
    let (mut liq, water) = water_world(16, 16, 2);
    liq.set_stack(2, 1, 0, Some(0));
    liq.set_stack(1, 0, 2, Some(1));
    // Corridor on z=2: (3,5) -> (4,5) -> (5,5) with windoor on east face of (4,5).
    wall_box(&mut liq, 2, 2, 4, 6, 6);
    liq.set_block(4, 5, 2, DIR_EAST);
    // Hatch on open tile (3,5,2) blocking DOWN.
    liq.set_tile(3, 5, 2, Some(TILE_OPEN_BELOW), None);
    liq.set_block(3, 5, 2, DIR_DOWN);

    liq.add_liquid(3, 5, 2, water, 1000, 0);
    for _ in 0..40 {
        step_serial(&mut liq, &EmptyLookup);
    }
    assert_eq!(liq.levels[&2].get_cell(5, 5).1, 0, "windoor must block east flow");
    assert_eq!(
        liq.levels.get(&1).map_or(0, |l| l.get_cell(3, 5).1),
        0,
        "closed hatch (DIR_DOWN) must block falling"
    );
    assert_eq!(liq.total_volume(), 1000);

    // Open windoor -> water enters (5,5,2).
    liq.set_block(4, 5, 2, 0);
    for _ in 0..40 {
        step_serial(&mut liq, &EmptyLookup);
    }
    assert!(liq.levels[&2].get_cell(5, 5).1 > 250, "opening windoor must flood (5,5,2)");
    assert_eq!(liq.total_volume(), 1000);

    // Open hatch -> water falls to z=1!
    liq.set_block(3, 5, 2, 0);
    for _ in 0..60 {
        step_serial(&mut liq, &EmptyLookup);
    }
    assert!(
        liq.levels.get(&1).map_or(0, |l| l.total_volume()) > 0,
        "opening hatch must let water fall to z=1"
    );
    assert_eq!(liq.total_volume(), 1000);
}

#[test]
fn elevation_contours_guide_flow_downhill() {
    let (mut liq, water) = water_world(16, 16, 1);
    wall_box(&mut liq, 1, 2, 4, 6, 6);
    // Corridor x=3..=5: x=3 elev=300, x=4 elev=100, x=5 elev=0.
    liq.set_tile(3, 5, 1, Some(TILE_NONE), Some(300));
    liq.set_tile(4, 5, 1, Some(TILE_NONE), Some(100));
    liq.set_tile(5, 5, 1, Some(TILE_NONE), Some(0));
    liq.add_liquid(3, 5, 1, water, 300, 0);
    for _ in 0..100 {
        step_serial(&mut liq, &EmptyLookup);
    }
    assert_eq!(liq.total_volume(), 300);
    let a3 = liq.levels[&1].get_cell(3, 5).1;
    let a4 = liq.levels[&1].get_cell(4, 5).1;
    let a5 = liq.levels[&1].get_cell(5, 5).1;
    // Surface height equalizes at ~200: x=3 dry (elev 300 > 200), x=4 has ~100, x=5 has ~200!
    assert_eq!(a3, 0, "high tile should drain completely downhill: a3={a3}");
    assert!((98..=102).contains(&a4), "mid tile should settle near 100: a4={a4}");
    assert!((198..=202).contains(&a5), "low tile should settle near 200: a5={a5}");
}

#[test]
fn sea_fill_and_drain_to_set_height_and_goes_quiet() {
    let (mut liq, water) = water_world(20, 10, 1);
    // Sealed 1D sea cave corridor along y=5: x=1..=4 is SEA, x=5..=12 is cave floor, x=13 is wall.
    wall_box(&mut liq, 1, 1, 4, 13, 6);
    liq.set_region(1, 2, 5, 3, 1, Some(TILE_SEA), Some(0)); // x=2..=4 SEA
    // Sloped shore/cave: x=5..=8 elev=0, x=9..=12 elev=200.
    liq.set_region(1, 5, 5, 4, 1, Some(TILE_NONE), Some(0));
    liq.set_region(1, 9, 5, 4, 1, Some(TILE_NONE), Some(200));

    // High tide: sea height = 700 -> x=5..=8 fill to ~700, x=9..=12 fill to ~500!
    let woken = liq.set_sea(1, Some(water), 700, &EmptyLookup);
    assert_eq!(woken, 1, "only single shore fringe tile (5,5) should wake");

    let mut settled = false;
    for _ in 0..2000 {
        step_serial(&mut liq, &EmptyLookup);
        if liq.total_active_tiles() == 0 {
            settled = true;
            break;
        }
    }
    let vals: Vec<u32> = (5..=12).map(|x| liq.levels[&1].get_cell(x, 5).1).collect();
    assert!(
        settled,
        "high tide failed to settle (active={}, vals={vals:?})",
        liq.total_active_tiles()
    );
    for x in 5..=8 {
        let a = liq.levels[&1].get_cell(x, 5).1;
        assert!((692..=700).contains(&a), "low cave tile x={x} should fill near 700, got {a}");
    }
    for x in 9..=12 {
        let a = liq.levels[&1].get_cell(x, 5).1;
        assert!((490..=500).contains(&a), "elevated cave tile x={x} should fill near 500, got {a}");
    }
    // Sea tile itself reads effective depth via get_effective, never stored in chunks!
    assert_eq!(liq.levels[&1].get_cell(3, 5).1, 0, "sea tiles store no liquid cell");
    assert_eq!(liq.get_effective(3, 5, 1, 0, 0), Some((water, 700, 3, 700)));

    // Low tide: sea height = 100 -> elevated x=9..=12 drain completely dry, x=5..=8 drain to ~100!
    liq.set_sea(1, Some(water), 100, &EmptyLookup);
    settled = false;
    for _ in 0..2500 {
        step_serial(&mut liq, &EmptyLookup);
        if liq.total_active_tiles() == 0 {
            settled = true;
            break;
        }
    }
    let low_vals: Vec<u32> = (5..=12).map(|x| liq.levels[&1].get_cell(x, 5).1).collect();
    assert!(
        settled,
        "low tide failed to settle (active={}, vals={low_vals:?})",
        liq.total_active_tiles()
    );
    for x in 5..=8 {
        let a = liq.levels[&1].get_cell(x, 5).1;
        assert!((100..=108).contains(&a), "low cave tile x={x} should drain near 100, got {a}");
    }
    for x in 9..=12 {
        let a = liq.levels[&1].get_cell(x, 5).1;
        assert!(a <= 8, "elevated cave tile x={x} should drain nearly dry, got {a}");
    }

    // Complete ebb: sea height = 0 -> shore drains all the way to 0!
    liq.set_sea(1, Some(water), 0, &EmptyLookup);
    for _ in 0..800 {
        step_serial(&mut liq, &EmptyLookup);
        if liq.total_active_tiles() == 0 {
            break;
        }
    }
    assert_eq!(liq.levels[&1].get_cell(5, 5).1, 0, "shore tile drains completely to 0");
}

#[test]
fn large_510x510_sea_90k_tiles_wakes_only_shore_fringe() {
    let (mut liq, water) = water_world(510, 510, 1);
    // 510 x 180 = 91,800 sea tiles along south edge (y=1..=180).
    liq.set_region(1, 1, 1, 510, 180, Some(TILE_SEA), Some(0));
    let start = std::time::Instant::now();
    let woken = liq.set_sea(1, Some(water), 600, &EmptyLookup);
    let wake_ms = start.elapsed().as_secs_f64() * 1000.0;
    // Only row y=181 (510 tiles) is adjacent to the 91,800-tile ocean!
    assert_eq!(woken, 510, "expected only 510 shore fringe tiles, woke {woken}");
    assert!(wake_ms < 50.0, "fringe wake too slow: {wake_ms:.3} ms");

    // Step 5 ticks across 4 workers and verify only the narrow shore band activates, never the 91,800 ocean tiles!
    for _ in 0..5 {
        let report = step_threaded(&mut liq, 4);
        assert!(report.active_cells < 6000, "ocean interior leaked into active set: {}", report.active_cells);
    }
    assert!(liq.total_wet_tiles() <= 3500, "sea interior must not allocate wet cells");
}

#[test]
fn waterfall_source_falls_to_cave_and_runs_out_to_sea() {
    let (mut liq, water) = water_world(20, 10, 2);
    liq.set_stack(2, 1, 0, Some(0));
    liq.set_stack(1, 0, 2, Some(1));
    // Surface gorge on z=2: spring at (3,5) -> channel -> openspace drop at (6,5).
    wall_box(&mut liq, 2, 2, 4, 7, 6);
    liq.set_tile(6, 5, 2, Some(TILE_OPEN_BELOW), None);
    liq.set_source(3, 5, 2, Some(water), 300, Some(600));
    // Cave tunnel on z=1: landing at (6,5) -> tunnel (7..10,5) -> sea at (11..13,5) with height 0 (drain).
    wall_box(&mut liq, 1, 5, 4, 14, 6);
    liq.set_region(1, 11, 5, 3, 1, Some(TILE_SEA), Some(0));
    liq.set_sea(1, Some(water), 0, &EmptyLookup);

    for _ in 0..120 {
        step_serial(&mut liq, &EmptyLookup);
    }
    // Water should be flowing continuously across the gorge, dropping at (6,5), and running through the cave tunnel to the sea!
    assert!(liq.levels[&2].get_cell(4, 5).1 > 100, "gorge should carry flow");
    assert!(liq.levels[&1].get_cell(6, 5).1 > 50, "cave landing below hole should be wet");
    assert!(liq.levels[&1].get_cell(10, 5).1 > 10, "cave mouth at sea should discharge");
}

#[test]
fn event_watching_coalescing_and_bounds() {
    let (mut liq, water) = water_world(32, 32, 1);
    let lava = liq.register_kind(LiquidKind::new(0, "lava".into())).unwrap();
    liq.config.max_events = 8;
    liq.config.max_events_per_tick = 4;

    // Watch only (5,5) explicitly; leave (6,5) unwatched.
    liq.watch_tile(5, 5, 1, true);
    let (_, b1, _) = liq.add_liquid(5, 5, 1, water, 50, 0); // dry -> band 1 (puddle)
    if let Some(ev) = b1 {
        liq.events.push_band(ev, liq.config.max_events);
    }
    let (_, b2, _) = liq.add_liquid(5, 5, 1, water, 500, 0); // band 1 -> band 2 (wading, 550)
    if let Some(ev) = b2 {
        liq.events.push_band(ev, liq.config.max_events);
    }
    // Coalesced to ONE event: old_band=0 -> new_band=2!
    let drained = liq.events.drain(10);
    assert_eq!(drained.len(), 1);
    assert_eq!(
        drained[0],
        events::QueuedEvent::Band(BandNotice {
            x: 5,
            y: 5,
            z: 1,
            old_kind: 0,
            old_band: 0,
            new_kind: water,
            new_band: 2,
            amount: 550,
        })
    );

    // Oscillating back to old band before drain cancels the redundant event.
    let (_, b3, _) = liq.add_liquid(5, 5, 1, water, 500, 0); // 2 -> 4 (1050)
    let (_, b4) = liq.remove_liquid(5, 5, 1, 500, None); // 4 -> 2 (550)
    if let Some(ev) = b3 {
        liq.events.push_band(ev, liq.config.max_events);
    }
    if let Some(ev) = b4 {
        liq.events.push_band(ev, liq.config.max_events);
    }
    assert_eq!(liq.events.len(), 0, "round-trip back to original band cancels queued event");

    // Per-tick cap and max_events bound hold strictly.
    liq.watch_region(1, 10, 10, 10, 10, true);
    for y in 10..20 {
        for x in 10..20 {
            liq.add_liquid(x, y, 1, water, 400, 0);
        }
    }
    // Add lava beside one tile to trigger mix + band crossings.
    liq.add_liquid(10, 10, 1, lava, 900, 0);
    let report = step_serial(&mut liq, &EmptyLookup);
    liq.events.push_step_batch(
        report.band_notices,
        report.mix_notices,
        liq.config.max_events,
        liq.config.max_events_per_tick,
    );
    assert!(liq.events.len() <= liq.config.max_events);
}

#[test]
fn turf_replace_wakes_sealed_pocket_and_level_unload_clears_all() {
    let (mut liq, water) = water_world(40, 40, 2);
    // Sealed pocket on z=1 at (10,10) behind a solid wall at (11,10).
    wall_box(&mut liq, 1, 9, 9, 11, 11);
    liq.add_liquid(10, 10, 1, water, 1000, 0);
    for _ in 0..10 {
        step_serial(&mut liq, &EmptyLookup);
    }
    assert_eq!(liq.total_active_tiles(), 0, "sealed pocket should settle quiet");
    assert_eq!(liq.levels[&1].get_cell(12, 10).1, 0);

    // Mine the wall at (11,10): turf_replaced clears override and wakes pocket!
    liq.turf_replaced(11, 10, 1, false);
    assert!(liq.total_active_tiles() > 0, "turf_replaced must wake neighbors");
    for _ in 0..30 {
        step_serial(&mut liq, &EmptyLookup);
    }
    assert!(liq.levels[&1].get_cell(11, 10).1 > 0, "pocket should flood mined tunnel");
    assert!(liq.levels[&1].get_cell(12, 10).1 > 0, "pocket should reach further down tunnel");

    // Partial region release clears only that rect.
    liq.add_liquid(30, 30, 1, water, 500, 0);
    liq.replace_region(1, 1, 1, 20, 20, true);
    assert_eq!(liq.levels[&1].get_cell(10, 10).1, 0);
    assert_eq!(liq.levels[&1].get_cell(30, 30).1, 500);

    // Full level retiring release drops the entire level cleanly.
    liq.replace_region(1, 1, 1, 40, 40, true);
    assert!(!liq.levels.contains_key(&1));
    assert_eq!(liq.total_wet_tiles(), 0);
}

fn vm_text(vm: &Vm, s: &str) -> Val {
    Val {
        tag: 6,
        data: vm.alloc_string(s.into()),
    }
}

fn vm_list(vm: &Vm, vals: &[Val]) -> Val {
    Val {
        tag: 0x28,
        data: vm.lists().create(vals.to_vec(), false),
    }
}

fn vm_assoc(vm: &Vm, pairs: &[(&str, Val)]) -> Val {
    let mut keys = Vec::with_capacity(pairs.len());
    let mut assoc = Vec::with_capacity(pairs.len());
    for &(k, v) in pairs {
        let kv = vm_text(vm, k);
        keys.push(kv);
        assoc.push((kv, v));
    }
    let id = vm.lists().create(keys, false);
    for (k, v) in assoc {
        vm.lists().set(id, k, v);
    }
    Val { tag: 0x28, data: id }
}

fn vm_tile(vm: &Vm, x: i32, y: i32, z: i32) -> Val {
    Val::object(vm.turf_at(x, y, z).unwrap())
}

fn assoc_get(vm: &Vm, list: Val, key: &str) -> Option<Val> {
    assert_eq!(list.tag, 0x28);
    vm.lists().get(list.data, vm_text(vm, key))
}

#[test]
fn bridge_caps_roundtrip_and_tick_window_stepping() {
    use crate::engine::lighting::{test_light_call as call, with_lighting_fixture as fixture};

    fixture(2, |vm, _| {
        let caps = call(vm, "rd_caps", &[]).unwrap();
        let liq_ver = assoc_get(vm, caps, "liquids").expect("liquids system missing from rd_caps");
        assert_eq!(liq_ver.as_f32(), 1.0);

        call(vm, "rd_liquid_register_kind", &[vm_text(vm, "water")]).unwrap();
        call(
            vm,
            "rd_liquid_set_stack",
            &[Val::num(1.0), Val::num(2.0), Val::num(0.0), Val::num(0.0)],
        )
        .unwrap();
        call(
            vm,
            "rd_liquid_set_stack",
            &[Val::num(2.0), Val::num(0.0), Val::num(1.0), Val::num(1.0)],
        )
        .unwrap();
        call(
            vm,
            "rd_liquid_set_tile",
            &[vm_tile(vm, 5, 5, 1), Val::num(f32::from(TILE_OPEN_BELOW))],
        )
        .unwrap();
        let added = call(
            vm,
            "rd_liquid_add",
            &[vm_tile(vm, 5, 5, 1), vm_text(vm, "water"), Val::num(1200.0)],
        )
        .unwrap();
        assert_eq!(added.as_f32(), 1200.0);

        for _ in 0..8 {
            vm.run_tick_window(&[], |_, _| {});
        }
        let top_band = call(vm, "rd_liquid_get_band", &[vm_tile(vm, 5, 5, 1)]).unwrap();
        assert_eq!(top_band.as_f32(), 0.0, "water should have fallen through open tile");
        let bot_info = call(vm, "rd_liquid_get", &[vm_tile(vm, 5, 5, 2)]).unwrap();
        assert_eq!(bot_info.tag, 0x28, "lower turf should have received falling water");
        let bot_items = vm.lists().items(bot_info.data);
        assert_eq!(bot_items.len(), 4);
        assert_eq!(vm.string_of(bot_items[0].data), "water");
        assert!(bot_items[1].as_f32() > 0.0);

        let stats = call(vm, "rd_liquid_stats", &[]).unwrap();
        assert!(assoc_get(vm, stats, "wet_tiles").unwrap().as_f32() >= 1.0);

        call(vm, "rd_liquid_clear_level", &[Val::num(2.0)]).unwrap();
        let after = call(vm, "rd_liquid_get", &[vm_tile(vm, 5, 5, 2)]).unwrap();
        assert_eq!(after.tag, 0, "clear_level should dry z=2");
    });
}

#[test]
fn bridge_watched_movable_class_events_ignore_unwatched() {
    use crate::engine::lighting::{test_light_call as call, with_lighting_fixture as fixture};
    use crate::runtime::set_loc;

    fixture(2, |vm, _| {
        call(vm, "rd_liquid_register_kind", &[vm_text(vm, "water")]).unwrap();
        let mob_path = vm.text_to_path("/mob");
        call(vm, "rd_liquid_watch_classes", &[vm_list(vm, &[mob_path])]).unwrap();

        let frame = vm.standalone_frame(crate::runtime::WORLD, 0);
        let mob_id = vm.heap().alloc(mob_path.data, &[]);
        set_loc(&frame, mob_id, vm_tile(vm, 5, 5, 1));

        let obj_path = vm.text_to_path("/obj");
        let obj_id = vm.heap().alloc(obj_path.data, &[]);
        set_loc(&frame, obj_id, vm_tile(vm, 7, 5, 1));

        // Pour between them at (6, 5, 1) and step so water spreads onto both (5,5) and (7,5).
        call(
            vm,
            "rd_liquid_add",
            &[vm_tile(vm, 6, 5, 1), vm_text(vm, "water"), Val::num(2000.0)],
        )
        .unwrap();
        for _ in 0..6 {
            vm.run_tick_window(&[], |_, _| {});
        }
        let events = call(vm, "rd_liquid_drain_events", &[]).unwrap();
        let items = vm.lists().items(events.data);
        assert!(
            !items.is_empty(),
            "watched /mob tile (5,5,1) must emit a band event"
        );
        for ev in items {
            let row = vm.lists().items(ev.data);
            assert_eq!(row[0].as_f32(), 1.0, "expected band event");
            assert_eq!(
                row[1],
                vm_tile(vm, 5, 5, 1),
                "only the watched /mob tile should emit; unwatched /obj and bare tiles must stay quiet"
            );
        }
    });
}

#[test]
fn bridge_look_overlay_and_stacked_plane_offset_without_touching_dm_overlays() {
    use crate::engine::lighting::{test_light_call as call, with_lighting_fixture as fixture};

    fixture(0, |vm, _| {
        call(vm, "rd_liquid_register_kind", &[vm_text(vm, "water")]).unwrap();
        let look = vm_assoc(
            vm,
            &[
                ("icon_state", vm_text(vm, "water_full")),
                ("layer", Val::num(2.08)),
                ("plane", Val::num(-4.0)),
                ("alpha", Val::num(180.0)),
                ("color", vm_text(vm, "#2266aa")),
            ],
        );
        call(
            vm,
            "rd_liquid_set_look",
            &[vm_text(vm, "water"), Val::num(4.0), look],
        )
        .unwrap();
        call(
            vm,
            "rd_liquid_set_stack",
            &[Val::num(1.0), Val::num(2.0), Val::num(0.0), Val::num(0.0)],
        )
        .unwrap();
        call(
            vm,
            "rd_liquid_set_stack",
            &[Val::num(2.0), Val::num(0.0), Val::num(1.0), Val::num(1.0)],
        )
        .unwrap();

        let t1 = vm_tile(vm, 4, 4, 1);
        let t2 = vm_tile(vm, 4, 4, 2);
        call(vm, "rd_liquid_add", &[t1, vm_text(vm, "water"), Val::num(1000.0)]).unwrap();
        call(vm, "rd_liquid_add", &[t2, vm_text(vm, "water"), Val::num(1000.0)]).unwrap();

        let ov1 = vm.world.liquid_overlay(vm, t1.data).expect("z=1 overlay missing");
        let ov2 = vm.world.liquid_overlay(vm, t2.data).expect("z=2 overlay missing");
        let plane_id = vm.appearance_var_ids().plane;
        assert_eq!(vm.appearance_field(ov1, plane_id).as_f32(), -4.0);
        assert_eq!(vm.appearance_field(ov2, plane_id).as_f32(), -104.0);

        // Visual cache keys must differ across plane offsets so wire tile cache never aliases them.
        let k1 = vm.world.liquid_visual_key(vm, t1.data);
        let k2 = vm.world.liquid_visual_key(vm, t2.data);
        assert_ne!(k1, 0);
        assert_ne!(k2, 0);
        assert_ne!(k1, k2);

        // DM turf.overlays must remain completely untouched.
        let overlays_id = vm.appearance_var_ids().overlays;
        assert!(vm.heap().own(t1.data, overlays_id).is_none());
        assert!(vm.heap().own(t2.data, overlays_id).is_none());

        // TILE_NO_OVERLAY suppresses client overlay.
        call(
            vm,
            "rd_liquid_set_tile",
            &[t1, Val::num(f32::from(TILE_NO_OVERLAY))],
        )
        .unwrap();
        assert!(vm.world.liquid_overlay(vm, t1.data).is_none());
        assert_eq!(vm.world.liquid_visual_key(vm, t1.data), 0);
    });
}

#[test]
fn bridge_off_thread_settle_begin_and_commit() {
    use crate::engine::lighting::{test_light_call as call, with_lighting_fixture as fixture};

    fixture(2, |vm, _| {
        let spec = vm_assoc(vm, &[("spread_min", Val::num(1.0))]);
        call(vm, "rd_liquid_register_kind", &[vm_text(vm, "water"), spec]).unwrap();
        // Sealed 3x3 basin at x=4..=6, y=4..=6 bounded by solid walls at x=3,7 and y=3,7.
        for x in 3..=7 {
            call(vm, "rd_liquid_set_tile", &[vm_tile(vm, x, 3, 1), Val::num(f32::from(TILE_SOLID))]).unwrap();
            call(vm, "rd_liquid_set_tile", &[vm_tile(vm, x, 7, 1), Val::num(f32::from(TILE_SOLID))]).unwrap();
        }
        for y in 3..=7 {
            call(vm, "rd_liquid_set_tile", &[vm_tile(vm, 3, y, 1), Val::num(f32::from(TILE_SOLID))]).unwrap();
            call(vm, "rd_liquid_set_tile", &[vm_tile(vm, 7, y, 1), Val::num(f32::from(TILE_SOLID))]).unwrap();
        }
        let pour = vm_list(
            vm,
            &[
                Val::num(5.0),
                Val::num(5.0),
                Val::num(1.0),
                vm_text(vm, "water"),
                Val::num(9000.0),
            ],
        );
        let opts = vm_assoc(vm, &[("pours", vm_list(vm, &[pour]))]);
        let handle = call(
            vm,
            "rd_liquid_settle_begin",
            &[Val::num(1.0), Val::num(600.0), opts],
        )
        .unwrap();

        // Wait for off-thread worker completion (JobStatus::Done == 2).
        let mut status = -1.0f32;
        for _ in 0..500 {
            vm.engine.jobs.pump(vm);
            let s = call(vm, "rd_job_poll", &[handle]).unwrap();
            status = s.as_f32();
            if status >= 2.0 {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(status, 2.0, "off-thread settle job did not finish cleanly");

        let result = call(vm, "rd_liquid_settle_commit", &[handle]).unwrap();
        assert_eq!(assoc_get(vm, result, "settled").unwrap().as_f32(), 1.0);
        assert_eq!(assoc_get(vm, result, "wet_tiles").unwrap().as_f32(), 9.0);
        assert_eq!(assoc_get(vm, result, "active_tiles").unwrap().as_f32(), 0.0);

        let mut total = 0.0f32;
        for y in 4..=6 {
            for x in 4..=6 {
                let info = call(vm, "rd_liquid_get", &[vm_tile(vm, x, y, 1)]).unwrap();
                let items = vm.lists().items(info.data);
                total += items[1].as_f32();
            }
        }
        assert_eq!(total, 9000.0, "off-thread settle must conserve exact volume");
        call(vm, "rd_job_free", &[handle]).unwrap();
    });
}

#[test]
fn level_release_clears_liquids_automatically() {
    use crate::engine::lighting::{test_light_call as call, with_lighting_fixture as fixture};

    fixture(0, |vm, _| {
        call(vm, "rd_liquid_register_kind", &[vm_text(vm, "water")]).unwrap();
        call(
            vm,
            "rd_liquid_add",
            &[vm_tile(vm, 4, 4, 1), vm_text(vm, "water"), Val::num(500.0)],
        )
        .unwrap();
        call(
            vm,
            "rd_liquid_add",
            &[vm_tile(vm, 4, 4, 2), vm_text(vm, "water"), Val::num(800.0)],
        )
        .unwrap();
        call(
            vm,
            "rd_liquid_set_source",
            &[vm_tile(vm, 6, 4, 2), vm_text(vm, "water"), Val::num(100.0)],
        )
        .unwrap();

        vm.world.liquid_replace_region(
            crate::engine::level::Rect { z: 2, x: 1, y: 1, w: 22, h: 9 },
            true,
        );
        assert_eq!(
            call(vm, "rd_liquid_get", &[vm_tile(vm, 4, 4, 2)]).unwrap().tag,
            0,
            "z=2 should be cleared on retiring level release"
        );
        let z1 = call(vm, "rd_liquid_get", &[vm_tile(vm, 4, 4, 1)]).unwrap();
        let z1_items = vm.lists().items(z1.data);
        assert_eq!(z1_items[1].as_f32(), 500.0);
    });
}
