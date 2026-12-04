use super::decode::Paths;
use crate::engine::{
    jobs::NoCx,
    planet::spec::{
        GenParams, NO_LAVA_GEN, NO_RUINS, PlanetSpecV2,
        emit::{self, Rect},
    },
};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

const LAVA_JSON: &str = include_str!("../../../../tests/probes_diff/planet_v2/recipes/lava.json");
const ICE_JSON: &str = include_str!("../../../../tests/probes_diff/planet_v2/recipes/ice.json");
const SNOW_DEEP_JSON: &str =
    include_str!("../../../../tests/probes_diff/planet_v2/recipes/snow_deep.json");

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

fn decode_v2(raw: &str, berths: Vec<Rect>) -> PlanetSpecV2 {
    let v2: Value = serde_json::from_str(raw).expect("valid v2 planet JSON");
    let mut all = BTreeSet::new();
    collect_paths(&v2, &mut all);
    let mut map = Map::new();
    for path in all {
        map.insert(path.clone(), json!({ "ancestors": lexical_ancestors(&path) }));
    }
    let appearances = Value::Object(map);
    let mut paths = Paths::new(&appearances);
    let mut spec = paths.decode(&v2).expect("decode v2 spec");
    spec.wide_docks = berths;
    spec
}

fn count_rivers(level: &emit::GeneratedLevel) -> usize {
    let col = level
        .data
        .columns
        .iter()
        .find(|c| c.name == "planet_river")
        .expect("planet_river column");
    col.bytes.iter().map(|b| b.count_ones() as usize).sum()
}

fn check_berth_cells_cleared(spec: &PlanetSpecV2, level: &emit::GeneratedLevel, berths: &[Rect]) {
    let w = usize::from(level.data.width);
    let flags_bytes = &level
        .data
        .columns
        .iter()
        .find(|c| c.name == "turf_flags")
        .expect("turf_flags column")
        .bytes;
    let river_bits = &level
        .data
        .columns
        .iter()
        .find(|c| c.name == "planet_river")
        .expect("planet_river column")
        .bytes;
    for dock in berths {
        for y in usize::from(dock.y)..usize::from(dock.y) + usize::from(dock.height) {
            for x in usize::from(dock.x)..usize::from(dock.x) + usize::from(dock.width) {
                let c = y * w + x;
                let class_id = level.data.classes[usize::from(level.data.cells[c].class)];
                let tc = &spec.tile_classes[&class_id];
                assert!(!tc.dense, "berth cell ({x},{y}) must not be dense");
                assert_eq!(
                    river_bits[c / 8] & (1 << (c % 8)),
                    0,
                    "berth cell ({x},{y}) must not be river"
                );
                let flags = u32::from_le_bytes(flags_bytes[4 * c..4 * c + 4].try_into().unwrap());
                assert_eq!(
                    flags & (NO_RUINS | NO_LAVA_GEN),
                    NO_RUINS | NO_LAVA_GEN,
                    "berth cell ({x},{y}) must carry NO_RUINS | NO_LAVA_GEN"
                );
            }
        }
    }
}

/// Old-route golden hashes captured at commit 4b908e9 (before the classic recipe
/// deduplication refactor). Pins 3-level snow_deep, a 2-level stack, a single-level
/// planet with a real ruin pool, and wide berths at 255 (gate off) and 510 (active).
#[test]
fn old_route_golden_hashes_pre_refactor() {
    let snow_deep = decode_v2(SNOW_DEEP_JSON, vec![]);
    let lava_berths = decode_v2(LAVA_JSON, wide_berths());
    let lava_plain = decode_v2(LAVA_JSON, vec![]);
    let ice_berths = decode_v2(ICE_JSON, wide_berths());
    let ice_plain = decode_v2(ICE_JSON, vec![]);

    // 1. snow_deep at 3 levels (123 and 255, band 1, 3 seeds)
    let expected_snow_deep_3: &[(u16, u64, u64)] = &[
        (123, 1042, 0x03e4_1915_833a_c584),
        (123, 2718, 0xa575_7832_dd5d_56f7),
        (123, 7919, 0x8922_fbff_3a83_6ca1),
        (255, 1042, 0xf37f_8eba_b4d6_b4cf),
        (255, 2718, 0xb018_f646_1a9b_7908),
        (255, 7919, 0x5f89_f4e0_0049_2b33),
    ];
    for &(size, seed, want) in expected_snow_deep_3 {
        let out = emit::generate(
            &snow_deep,
            &GenParams {
                levels: 3,
                seed,
                width: size,
                height: size,
                band: 1,
            },
            &NoCx(seed),
        )
        .expect("snow_deep 3-level generates cleanly");
        assert_eq!(out.levels.len(), 3);
        assert!(
            !out.levels[0].plans.ruins.is_empty(),
            "expected ruins on snow_deep 3-level"
        );
        assert!(
            !out.levels[0].plans.links.is_empty(),
            "expected depth 0->1 links"
        );
        assert!(
            !out.levels[1].plans.links.is_empty(),
            "expected depth 1->2 links"
        );
        assert!(
            count_rivers(&out.levels[0]) > 0,
            "expected rivers on snow_deep surface"
        );
        assert_eq!(
            out.hash, want,
            "snow_deep 3-level hash mismatch size={size} seed={seed}: got 0x{:016x}, want 0x{:016x}",
            out.hash, want
        );
    }

    // 2. 2-level stack (snow_deep at levels=2, 123 and 255, band 1, 3 seeds)
    let expected_stack_2: &[(u16, u64, u64)] = &[
        (123, 1042, 0x5d4e_717d_53b6_34e5),
        (123, 2718, 0x81cc_7ba8_f2c9_0b94),
        (123, 7919, 0x7cf9_5eae_37cb_60d1),
        (255, 1042, 0x6d49_6bae_67bc_642a),
        (255, 2718, 0xf041_0fb0_d2a9_609a),
        (255, 7919, 0xb069_07e6_0d76_55b9),
    ];
    for &(size, seed, want) in expected_stack_2 {
        let out = emit::generate(
            &snow_deep,
            &GenParams {
                levels: 2,
                seed,
                width: size,
                height: size,
                band: 1,
            },
            &NoCx(seed),
        )
        .expect("2-level stack generates cleanly");
        assert_eq!(out.levels.len(), 2);
        assert!(
            !out.levels[0].plans.ruins.is_empty(),
            "expected ruins on 2-level stack"
        );
        assert!(
            !out.levels[0].plans.links.is_empty(),
            "expected depth 0->1 links on 2-level stack"
        );
        assert!(
            out.levels[1].plans.links.is_empty(),
            "bottom level has no outgoing links"
        );
        assert_eq!(
            out.hash, want,
            "2-level stack hash mismatch size={size} seed={seed}: got 0x{:016x}, want 0x{:016x}",
            out.hash, want
        );
    }

    // 3. Single-level planet with a ruin pool (snow_deep at levels=1, no stack repair)
    let expected_single_ruins: &[(u16, u64, u64)] = &[
        (123, 1042, 0xc6c8_8ad3_b0b3_47cb),
        (123, 2718, 0x0b0c_a540_2f54_c083),
        (123, 7919, 0xaad4_8871_4b09_658c),
        (255, 1042, 0xeea7_d1a7_b2fd_5b48),
        (255, 2718, 0x510e_ffa2_7f92_5f8a),
        (255, 7919, 0xf8aa_f47f_2f5b_0930),
    ];
    for &(size, seed, want) in expected_single_ruins {
        let out = emit::generate(
            &snow_deep,
            &GenParams {
                levels: 1,
                seed,
                width: size,
                height: size,
                band: 1,
            },
            &NoCx(seed),
        )
        .expect("single-level planet with ruin pool generates cleanly");
        assert_eq!(out.levels.len(), 1);
        assert!(
            !out.levels[0].plans.ruins.is_empty(),
            "expected ruins on single-level planet"
        );
        assert!(
            count_rivers(&out.levels[0]) > 0,
            "expected rivers on single-level planet"
        );
        assert_eq!(
            out.hash, want,
            "single-level ruins hash mismatch size={size} seed={seed}: got 0x{:016x}, want 0x{:016x}",
            out.hash, want
        );
    }

    // 4. Wide berths at 255 (gate off) and 510 (gate active) on lava and ice
    let berths = wide_berths();
    for (label, with_berths, plain, expected) in [
        (
            "lava_berths",
            &lava_berths,
            &lava_plain,
            &[
                (255u16, 1042u64, 0xfd1a_d1cf_386d_5da7u64),
                (255, 2718, 0xce03_6a9c_0b9e_4335),
                (255, 7919, 0x5fb0_9d46_df25_9f63),
                (510, 1042, 0x0106_07f7_39b3_ddfe),
                (510, 2718, 0x4ef9_f8e3_6e52_2276),
                (510, 7919, 0xdf98_89ed_2fa5_4e04),
            ][..],
        ),
        (
            "ice_berths",
            &ice_berths,
            &ice_plain,
            &[
                (255u16, 1042u64, 0x75f3_a16f_15df_2779u64),
                (255, 2718, 0x804d_b277_85c6_d22c),
                (255, 7919, 0x7c57_053a_5c0c_a692),
                (510, 1042, 0xf425_7708_3c25_c3af),
                (510, 2718, 0x4165_0f8f_b4be_2e2c),
                (510, 7919, 0xc797_4366_e76b_439d),
            ][..],
        ),
    ] {
        for &(size, seed, want) in expected {
            let params = GenParams {
                levels: 1,
                seed,
                width: size,
                height: size,
                band: 1,
            };
            let out = emit::generate(with_berths, &params, &NoCx(seed))
                .expect("wide-berth planet generates cleanly");
            assert_eq!(out.levels.len(), 1);
            assert!(count_rivers(&out.levels[0]) > 0, "{label}: expected rivers");
            if size == 255 {
                let plain_out = emit::generate(plain, &params, &NoCx(seed)).unwrap();
                assert_eq!(
                    out.hash, plain_out.hash,
                    "{label}: wide berths must not apply at 255x255"
                );
            } else {
                check_berth_cells_cleared(with_berths, &out.levels[0], &berths);
                if seed == 1042 {
                    let plain_out = emit::generate(plain, &params, &NoCx(seed)).unwrap();
                    assert_ne!(
                        out.hash, plain_out.hash,
                        "{label}: wide berths must take effect at 510x510"
                    );
                }
            }
            assert_eq!(
                out.hash, want,
                "{label} hash mismatch size={size} seed={seed}: got 0x{:016x}, want 0x{:016x}",
                out.hash, want
            );
        }
    }
}
