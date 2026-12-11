use super::{emit::*, *};
use crate::engine::{
    jobs::{JobSystem, NoCx},
    planet::spec::TileClass,
    recipe::{
        doc::{Names, Vertical},
        seam::{Layers, Placed},
    },
};
use std::sync::mpsc;
use std::time::Duration;

fn fixture(w: u16, h: u16) -> (Names, Level, Layers) {
    let names = Names::from_doc(
        &Node::json(r#"{"levels":["top"],"kinds":{"top":["mix","wall","shaft"]}}"#).unwrap(),
    )
    .unwrap();
    let layers = Layers::new(&names, w, h);
    let solid = Vertical::Solid;
    let tiles = vec![
        Tile {
            choices: vec![(10, 1.), (11, 4.)],
            area: 0,
            vertical: solid,
        },
        Tile {
            choices: vec![(12, 1.)],
            area: 1,
            vertical: solid,
        },
        Tile {
            choices: vec![(13, 1.)],
            area: 2,
            vertical: Vertical::Open,
        },
    ];
    let mut classes: BTreeMap<_, _> = (10..=13)
        .map(|id| {
            (
                id,
                TileClass {
                    image: 1,
                    ..Default::default()
                },
            )
        })
        .collect();
    let wall = classes.get_mut(&12).unwrap();
    wall.smoothing_flags = 1;
    wall.smoothing_groups = vec![7];
    wall.can_smooth_with = vec![7];
    wall.base_icon_state = "wall".into();
    (
        names,
        Level {
            smoothed_classes: Default::default(),
            see_through_classes: Default::default(),
            junction_images: BTreeMap::new(),
            tiles,
            classes,
            areas: vec!["hollow".into(), "rim".into()],
        },
        layers,
    )
}

#[test]
fn weighted_palette_and_three_areas_match_each_cell() {
    let (names, spec, mut layers) = fixture(4, 3);
    layers
        .kinds_mut(0)
        .copy_from_slice(&[0, 2, 1, 0, 0, 1, 0, 2, 0, 0, 0, 0]);
    let (level, meta) = level(&layers, 0, &names, &spec, 41, &NoCx(41)).unwrap();
    let data = level.data;
    assert_eq!(meta.areas, ["rim", "hollow"]);
    assert_eq!(
        data.cells
            .iter()
            .map(|c| data.classes[c.class as usize])
            .collect::<Vec<_>>(),
        [11, 13, 12, 11, 10, 12, 10, 13, 10, 11, 10, 11]
    );
    assert_eq!(
        data.cells
            .iter()
            .map(|c| data.area_keys[c.area as usize])
            .collect::<Vec<_>>(),
        [0, 1, 2, 0, 0, 2, 0, 1, 0, 0, 0, 0]
    );
}

#[test]
fn smoothing_uses_cardinals_and_their_shared_corner() {
    let (names, mut spec, mut layers) = fixture(3, 3);
    spec.junction_images
        .insert(12, BTreeMap::from([("wall-21".into(), 25)]));
    layers
        .kinds_mut(0)
        .copy_from_slice(&[0, 0, 0, 0, 1, 1, 0, 1, 1]);
    let (level, _) = level(&layers, 0, &names, &spec, 41, &NoCx(41)).unwrap();
    let i = level.data.cells[4].look as usize;
    assert_eq!(level.data.looks[i].junction, 21);
    assert_eq!(level.icon_states[i], "wall-21");
    assert_eq!(level.data.cells[4].image, 25);
    assert_eq!(level.data.cells[8].image, 0);
}

#[test]
fn open_kind_retains_vertical_class_and_stays_eager() {
    let (names, spec, mut layers) = fixture(2, 2);
    layers.kinds_mut(0)[2] = 2;
    let (level, meta) = level(&layers, 0, &names, &spec, 41, &NoCx(41)).unwrap();
    assert_eq!(
        meta.vertical,
        [
            Vertical::Solid,
            Vertical::Solid,
            Vertical::Open,
            Vertical::Solid
        ]
    );
    assert_eq!(level.plans.eager, [(2, 13)]);
}

#[test]
fn resolved_hash_matches_nocx_and_eight_job_workers() {
    let (names, spec, mut layers) = fixture(123, 79);
    for (i, k) in layers.kinds_mut(0).iter_mut().enumerate() {
        *k = (i % 3) as u16;
    }
    let generate = move |cx: &dyn GenCx| -> Result<u64, String> {
        let (level, meta) = level(&layers, 0, &names, &spec, cx.seed(), cx)?;
        Ok(output_hash(layers.hash(), &[level], &[meta]))
    };
    let expected = generate(&NoCx(41)).unwrap();
    let pool = JobSystem::new(8);
    let (tx, rx) = mpsc::channel();
    pool.submit(
        0,
        JobSpec {
            system: "recipe",
            seed: 41,
            deadline_tick: None,
            latency_ticks: None,
            bytes_hint: 0,
            run: Box::new(move |cx| {
                tx.send(generate(cx)).unwrap();
                Ok(Box::new(()))
            }),
        },
    )
    .unwrap();
    assert_eq!(
        expected,
        rx.recv_timeout(Duration::from_secs(20)).unwrap().unwrap()
    );
}

#[test]
fn colocated_placements_keep_individual_variables_and_types() {
    let (mut names, spec, mut layers) = fixture(4, 3);
    names
        .palette
        .extend(["flower".into(), "stair".into(), "ant".into()]);
    let row = |name, x, vars| Placed {
        level: 0,
        x,
        y: 2,
        name: names.palette_id(name).unwrap(),
        vars,
    };
    let arg = names.palette_id("arg").unwrap();
    let light = names.palette_id("light").unwrap();
    layers
        .objects_mut()
        .push(row("flower", 3, vec![(arg, Value::Num(2.))]));
    layers.objects_mut().push(row(
        "flower",
        3,
        vec![(
            light,
            Value::Light {
                range: 3.,
                power: 0.5,
                color: "#ef0".into(),
            },
        )],
    ));
    layers.connectors_mut().push(row("stair", 1, vec![]));
    layers.mobs_mut().push(row("ant", 4, vec![]));
    let (level, _) = level(&layers, 0, &names, &spec, 41, &NoCx(41)).unwrap();
    let mut levels = vec![level];
    let paths = Paths::from([
        ("flower".into(), (9, 501)),
        ("stair".into(), (9, 502)),
        ("ant".into(), (8, 503)),
    ]);
    placements(&mut levels, &layers, &names, &paths, &NoCx(41)).unwrap();
    let p = levels[0].plans.recipe.as_ref().unwrap();
    assert_eq!(
        (p.objects[0].cell, p.objects[1].cell, p.objects[0].path),
        (6, 6, 501)
    );
    assert_eq!(p.objects[0].vars, [("arg".into(), Value::Num(2.))]);
    assert_eq!(p.objects[1].vars[0].0, "light");
    assert_eq!((p.connectors[0].path, p.mobs[0].path), (502, 503));
}

fn record_class_path(s: &str, out: &mut BTreeSet<String>) {
    const ROOTS: [&str; 5] = ["/datum/", "/area/", "/turf/", "/obj/", "/mob/"];
    if !ROOTS.iter().any(|r| s.starts_with(r)) {
        return;
    }
    let mut prefix = String::new();
    for (i, seg) in s.split('/').skip(1).enumerate() {
        prefix.push('/');
        prefix.push_str(seg);
        if i >= 1 {
            out.insert(prefix.clone());
        }
    }
}

fn collect_class_paths(value: &serde_json::Value, out: &mut BTreeSet<String>) {
    match value {
        serde_json::Value::String(s) => record_class_path(s, out),
        serde_json::Value::Array(items) => {
            for item in items {
                collect_class_paths(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                record_class_path(k, out);
                collect_class_paths(v, out);
            }
        }
        _ => {}
    }
}

fn ordered_class_defs(paths: &BTreeSet<String>) -> Vec<(String, String)> {
    let mut defs: Vec<(String, String)> = paths
        .iter()
        .map(|p| {
            let parent = p
                .rsplit_once('/')
                .map(|(head, _)| head.to_owned())
                .unwrap_or_default();
            (p.clone(), parent)
        })
        .collect();
    defs.sort_by(|(a, _), (b, _)| a.matches('/').count().cmp(&b.matches('/').count()).then_with(|| a.cmp(b)));
    defs
}

fn vm_cid(cx: &crate::engine::bridge::BridgeCx<'_, '_>, path: &str) -> u32 {
    cx.vm
        .class_paths
        .iter()
        .position(|p| p == path)
        .unwrap_or_else(|| panic!("missing class {path}")) as u32
}

fn vm_cval(cx: &crate::engine::bridge::BridgeCx<'_, '_>, path: &str) -> crate::runtime::Val {
    let id = vm_cid(cx, path);
    crate::runtime::Val {
        tag: cx.frame.world.class_tags[id as usize],
        data: id,
    }
}

fn make_val_assoc(
    cx: &crate::engine::bridge::BridgeCx<'_, '_>,
    pairs: &[(crate::runtime::Val, crate::runtime::Val)],
) -> crate::runtime::Val {
    let list = crate::engine::bridge::make_list(cx, &[]);
    let lists = cx.frame.lists();
    for &(k, v) in pairs {
        lists.set(list.data, k, v);
    }
    list
}

fn json_num(v: &serde_json::Value) -> crate::runtime::Val {
    let n = v
        .as_f64()
        .or_else(|| v.as_bool().map(|b| if b { 1.0 } else { 0.0 }))
        .unwrap_or_else(|| panic!("expected number, got {v}"));
    crate::runtime::Val::num(n as f32)
}

fn build_tile_class_val(
    cx: &crate::engine::bridge::BridgeCx<'_, '_>,
    row: &serde_json::Value,
) -> crate::runtime::Val {
    use crate::engine::bridge::{make_assoc, make_list, make_text};
    use crate::runtime::Val;

    let nums = |arr: &serde_json::Value| -> Val {
        let vals: Vec<Val> = arr.as_array().unwrap().iter().map(json_num).collect();
        make_list(cx, &vals)
    };
    let variants: Vec<Val> = row["icon_variants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            let a = entry.as_array().unwrap();
            make_list(cx, &[json_num(&a[0]), make_text(cx, a[1].as_str().unwrap())])
        })
        .collect();
    let mut pairs = vec![
        ("dense", json_num(&row["dense"])),
        ("opaque", json_num(&row["opaque"])),
        (
            "gas",
            row["gas"]
                .as_str()
                .map_or_else(Val::null, |s| make_text(cx, s)),
        ),
        ("turf_flags", json_num(&row["turf_flags"])),
        ("indestructible_floor", json_num(&row["indestructible_floor"])),
        ("smoothing_flags", json_num(&row["smoothing_flags"])),
        ("smoothing_groups", nums(&row["smoothing_groups"])),
        ("can_smooth_with", nums(&row["can_smooth_with"])),
        (
            "base_icon_state",
            make_text(cx, row["base_icon_state"].as_str().unwrap()),
        ),
        ("image", json_num(&row["image"])),
        ("icon_variants", make_list(cx, &variants)),
    ];
    if let Some(floor) = row.get("mineral_floor") {
        pairs.push((
            "mineral_floor",
            floor.as_str().map_or_else(Val::null, |p| vm_cval(cx, p)),
        ));
    }
    if let Some(amount) = row.get("mineral_amount") {
        pairs.push(("mineral_amount", json_num(amount)));
    }
    if let Some(scan) = row.get("scan_state") {
        pairs.push((
            "scan_state",
            scan.as_str().map_or_else(Val::null, |s| make_text(cx, s)),
        ));
    }
    make_assoc(cx, &pairs)
}

fn build_tile_classes_assoc(
    cx: &crate::engine::bridge::BridgeCx<'_, '_>,
    classes: &serde_json::Value,
) -> crate::runtime::Val {
    let pairs: Vec<_> = classes
        .as_object()
        .unwrap()
        .iter()
        .map(|(path, row)| (vm_cval(cx, path), build_tile_class_val(cx, row)))
        .collect();
    make_val_assoc(cx, &pairs)
}

fn build_weighted_val(
    cx: &crate::engine::bridge::BridgeCx<'_, '_>,
    value: &serde_json::Value,
    allow_megafauna_text: bool,
) -> crate::runtime::Val {
    let Some(map) = value.as_object() else {
        return make_val_assoc(cx, &[]);
    };
    let pairs: Vec<_> = map
        .iter()
        .map(|(k, v)| {
            let key = if allow_megafauna_text && k == "megafauna" {
                crate::engine::bridge::make_text(cx, k)
            } else {
                vm_cval(cx, k)
            };
            (key, json_num(v))
        })
        .collect();
    make_val_assoc(cx, &pairs)
}

fn build_v2_spec_val(
    cx: &crate::engine::bridge::BridgeCx<'_, '_>,
    v2: &serde_json::Value,
) -> crate::runtime::Val {
    use crate::engine::bridge::{make_assoc, make_list, make_text};
    use crate::runtime::Val;

    let num_list = |v: &serde_json::Value| -> Val {
        let items: Vec<Val> = v.as_array().unwrap().iter().map(json_num).collect();
        make_list(cx, &items)
    };
    let path_matrix = |v: &serde_json::Value| -> Val {
        let rows: Vec<Val> = v
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                let cols: Vec<Val> = row
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|p| vm_cval(cx, p.as_str().unwrap()))
                    .collect();
                make_list(cx, &cols)
            })
            .collect();
        make_list(cx, &rows)
    };

    let biomes: Vec<Val> = v2["biomes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| {
            let mut pairs = vec![
                ("key", vm_cval(cx, b["key"].as_str().unwrap())),
                ("open", build_weighted_val(cx, &b["open"], false)),
                ("closed", build_weighted_val(cx, &b["closed"], false)),
            ];
            for key in ["flora", "features", "mobs", "dangerous"] {
                if let Some(v) = b.get(key) {
                    pairs.push((key, build_weighted_val(cx, v, true)));
                }
            }
            if let Some(v) = b.get("megafauna") {
                pairs.push(("megafauna", build_weighted_val(cx, v, false)));
            }
            for key in ["flora_chance", "feature_chance", "mob_chance"] {
                if let Some(v) = b.get(key) {
                    pairs.push((key, json_num(v)));
                }
            }
            make_assoc(cx, &pairs)
        })
        .collect();

    let mut top: Vec<(&str, Val)> = vec![
        ("v", json_num(&v2["v"])),
        ("name", make_text(cx, v2["name"].as_str().unwrap())),
        ("mountain_height", json_num(&v2["mountain_height"])),
        ("perlin_zoom", json_num(&v2["perlin_zoom"])),
        ("heat_shares", num_list(&v2["heat_shares"])),
        ("cave_heat_shares", num_list(&v2["cave_heat_shares"])),
        ("humidity_shares", num_list(&v2["humidity_shares"])),
        ("ca", num_list(&v2["ca"])),
        ("biomes", make_list(cx, &biomes)),
        ("overworld", path_matrix(&v2["overworld"])),
        ("caves", path_matrix(&v2["caves"])),
        ("tile_classes", build_tile_classes_assoc(cx, &v2["tile_classes"])),
        ("dock_strip_rows", json_num(&v2["dock_strip_rows"])),
    ];

    if let Some(ore) = v2.get("ore") {
        let walls_pairs: Vec<(Val, Val)> = ore["walls"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(wall, profiles)| {
                let rows: Vec<Val> = profiles
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|p| {
                        make_assoc(
                            cx,
                            &[
                                ("chance", json_num(&p["chance"])),
                                ("choices", build_weighted_val(cx, &p["choices"], false)),
                            ],
                        )
                    })
                    .collect();
                (vm_cval(cx, wall), make_list(cx, &rows))
            })
            .collect();
        let min_pairs: Vec<(Val, Val)> = ore["minerals"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(m, info)| {
                let row = make_assoc(
                    cx,
                    &[
                        ("spread_chance", json_num(&info["spread_chance"])),
                        (
                            "scan_state",
                            make_text(cx, info["scan_state"].as_str().unwrap()),
                        ),
                    ],
                );
                (vm_cval(cx, m), row)
            })
            .collect();
        top.push((
            "ore",
            make_assoc(
                cx,
                &[
                    ("walls", make_val_assoc(cx, &walls_pairs)),
                    ("minerals", make_val_assoc(cx, &min_pairs)),
                ],
            ),
        ));
    }

    if let Some(riv) = v2.get("rivers") {
        if riv.is_null() {
            top.push(("rivers", Val::null()));
        } else {
            let mut rpairs = vec![
                ("turf_type", vm_cval(cx, riv["turf_type"].as_str().unwrap())),
                ("node_count", json_num(&riv["node_count"])),
                ("spread_chance", json_num(&riv["spread_chance"])),
                ("spread_loss", json_num(&riv["spread_loss"])),
                ("detour_chance", json_num(&riv["detour_chance"])),
            ];
            if let Some(bs) = riv.get("biomes") {
                let val = if bs.is_null() {
                    Val::null()
                } else {
                    let items: Vec<Val> = bs
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|p| vm_cval(cx, p.as_str().unwrap()))
                        .collect();
                    make_list(cx, &items)
                };
                rpairs.push(("biomes", val));
            }
            top.push(("rivers", make_assoc(cx, &rpairs)));
        }
    }

    if let Some(sa) = v2.get("smooth_areas") {
        let rows: Vec<Val> = sa
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| {
                if entry.is_null() {
                    Val::null()
                } else {
                    num_list(entry)
                }
            })
            .collect();
        top.push(("smooth_areas", make_list(cx, &rows)));
    }

    if let Some(bands) = v2.get("bands") {
        let rows: Vec<Val> = bands
            .as_array()
            .unwrap()
            .iter()
            .map(|b| {
                make_assoc(
                    cx,
                    &[
                        ("mob_chance_mult", json_num(&b["mob_chance_mult"])),
                        ("mob_upgrade_prob", json_num(&b["mob_upgrade_prob"])),
                        ("spawner_budget", json_num(&b["spawner_budget"])),
                        ("anomaly_budget", json_num(&b["anomaly_budget"])),
                        ("megafauna_allowed", json_num(&b["megafauna_allowed"])),
                        ("anomalies", build_weighted_val(cx, &b["anomalies"], false)),
                    ],
                )
            })
            .collect();
        top.push(("bands", make_list(cx, &rows)));
    }

    if let Some(docks) = v2.get("wide_docks").filter(|v| !v.is_null()) {
        let rows: Vec<Val> = docks
            .as_array()
            .unwrap()
            .iter()
            .map(|d| {
                let mut pairs = vec![
                    ("x", json_num(&d["x"])),
                    ("y", json_num(&d["y"])),
                    ("width", json_num(&d["width"])),
                    ("height", json_num(&d["height"])),
                ];
                if let Some(name) = d.get("name").and_then(|v| v.as_str()) {
                    pairs.push(("name", make_text(cx, name)));
                }
                make_assoc(cx, &pairs)
            })
            .collect();
        top.push(("wide_docks", make_list(cx, &rows)));
    }

    if let Some(ruins) = v2.get("ruins").filter(|v| !v.is_null()) {
        let path_list = |v: &serde_json::Value| -> Val {
            let items: Vec<Val> = v
                .as_array()
                .unwrap()
                .iter()
                .map(|p| vm_cval(cx, p.as_str().unwrap()))
                .collect();
            make_list(cx, &items)
        };
        let templates: Vec<Val> = ruins["templates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                make_assoc(
                    cx,
                    &[
                        ("type", vm_cval(cx, t["type"].as_str().unwrap())),
                        ("id", make_text(cx, t["id"].as_str().unwrap())),
                        ("width", json_num(&t["width"])),
                        ("height", json_num(&t["height"])),
                        ("cost", json_num(&t["cost"])),
                        ("mineral_cost", json_num(&t["mineral_cost"])),
                        ("weight", json_num(&t["weight"])),
                        ("duplicates", json_num(&t["duplicates"])),
                        ("forced", json_num(&t["forced"])),
                        ("unpickable", json_num(&t["unpickable"])),
                        ("exclude", path_list(&t["exclude"])),
                        ("linked", path_list(&t["linked"])),
                    ],
                )
            })
            .collect();
        top.push((
            "ruins",
            make_assoc(
                cx,
                &[
                    ("budget", json_num(&ruins["budget"])),
                    ("mineral_budget", json_num(&ruins["mineral_budget"])),
                    ("templates", make_list(cx, &templates)),
                ],
            ),
        ));
    }

    if let Some(ls) = v2.get("level_specs").filter(|v| !v.is_null()) {
        let rows: Vec<Val> = ls
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                let mut pairs = Vec::new();
                for key in [
                    "cave_only",
                    "initial_closed_chance",
                    "rivers",
                    "dock_strip_rows",
                    "links_down",
                    "link_spacing",
                ] {
                    if let Some(v) = row.get(key) {
                        pairs.push((key, json_num(v)));
                    }
                }
                for key in ["landing_turf", "link_type"] {
                    if let Some(v) = row.get(key) {
                        pairs.push((
                            key,
                            v.as_str().map_or_else(Val::null, |p| vm_cval(cx, p)),
                        ));
                    }
                }
                make_assoc(cx, &pairs)
            })
            .collect();
        top.push(("level_specs", make_list(cx, &rows)));
    }

    make_assoc(cx, &top)
}

fn build_recipe_args_from_sidecar(
    cx: &crate::engine::bridge::BridgeCx<'_, '_>,
    recipe: &serde_json::Value,
    sidecar: &serde_json::Value,
) -> [crate::runtime::Val; 4] {
    use crate::engine::bridge::{make_assoc, make_text};
    use crate::runtime::Val;

    let palette_pairs: Vec<(&str, Val)> = sidecar["palette"]
        .as_object()
        .expect("sidecar.palette object")
        .keys()
        .map(|p| (p.as_str(), vm_cval(cx, p)))
        .collect();
    let palette_val = make_assoc(cx, &palette_pairs);

    let levels_map = sidecar["levels"]
        .as_object()
        .expect("sidecar.levels object");
    let level_entries: Vec<(&str, Val)> = recipe["levels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|lv| {
            let name = lv.as_str().unwrap();
            let row = levels_map
                .get(name)
                .unwrap_or_else(|| panic!("sidecar.levels missing '{name}'"));
            let air = row["air"]
                .as_str()
                .map_or_else(Val::null, |g| make_text(cx, g));
            let baseturf = vm_cval(cx, row["baseturf"].as_str().expect("sidecar baseturf"));
            let table = make_assoc(
                cx,
                &[
                    ("air", air),
                    ("baseturf", baseturf),
                    ("classes", build_tile_classes_assoc(cx, &row["classes"])),
                ],
            );
            (name, table)
        })
        .collect();
    let levels_val = make_assoc(cx, &level_entries);
    [Val::null(), palette_val, levels_val, Val::null()]
}

fn build_recipe_args(
    cx: &crate::engine::bridge::BridgeCx<'_, '_>,
    v2: &serde_json::Value,
    recipe: &serde_json::Value,
    all_paths: &BTreeSet<String>,
) -> [crate::runtime::Val; 4] {
    use crate::engine::bridge::{make_assoc, make_text};
    use crate::runtime::Val;

    let palette_pairs: Vec<(&str, Val)> = all_paths
        .iter()
        .map(|p| (p.as_str(), vm_cval(cx, p)))
        .collect();
    let palette_val = make_assoc(cx, &palette_pairs);

    let tile_classes = v2["tile_classes"].as_object().unwrap();
    let first_turf = tile_classes.keys().next().unwrap().as_str();
    let first_gas = tile_classes
        .values()
        .find_map(|row| row["gas"].as_str());

    let level_entries: Vec<(&str, Val)> = recipe["levels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|lv| {
            let name = lv.as_str().unwrap();
            let table = make_assoc(
                cx,
                &[
                    (
                        "air",
                        first_gas.map_or_else(Val::null, |g| make_text(cx, g)),
                    ),
                    ("baseturf", vm_cval(cx, first_turf)),
                    // Build a fresh DM classes table independent of v2_spec_val.
                    ("classes", build_tile_classes_assoc(cx, &v2["tile_classes"])),
                ],
            );
            (name, table)
        })
        .collect();
    let levels_val = make_assoc(cx, &level_entries);
    [Val::null(), palette_val, levels_val, Val::null()]
}

fn verify_vm_bridge_pair(
    label: &str,
    v2: &serde_json::Value,
    recipe: &serde_json::Value,
    sidecar: Option<&serde_json::Value>,
    extra_defaults: &[(&str, &str, crate::runtime::TestClassDefault<'_>)],
    runs: &[(u16, u8, u64)],
) {
    use crate::engine::{
        bridge::BridgeCx,
        planet::spec::{GenParams, emit as planet_emit},
        recipe::input::Inputs,
    };
    use crate::runtime::{TestClassDefault, Val, with_custom_classes_vm};

    let mut all_paths = BTreeSet::new();
    collect_class_paths(v2, &mut all_paths);
    collect_class_paths(recipe, &mut all_paths);
    if let Some(sc) = sidecar {
        collect_class_paths(sc, &mut all_paths);
    }
    for (cls, _, val) in extra_defaults {
        collect_class_paths(&serde_json::Value::String((*cls).into()), &mut all_paths);
        if let TestClassDefault::ClassPath(_, target) = val {
            collect_class_paths(&serde_json::Value::String((*target).into()), &mut all_paths);
        }
    }
    let class_defs = ordered_class_defs(&all_paths);
    let class_refs: Vec<(&str, &str)> = class_defs
        .iter()
        .map(|(p, parent)| (p.as_str(), parent.as_str()))
        .collect();

    // Populate VM mineral scan_state defaults from the exported sidecar (when provided)
    // or synthetic v2 fixture so Definition::decode derives scan_state from VM class_defaults.
    let mut owned_scans: Vec<(String, String)> = Vec::new();
    if let Some(sc) = sidecar {
        if let Some(scans) = sc.get("mineral_scans").and_then(|m| m.as_object()) {
            for (path, state) in scans {
                if let Some(s) = state.as_str() {
                    owned_scans.push((path.clone(), s.to_owned()));
                }
            }
        }
    } else if let Some(minerals) = v2.get("ore").and_then(|o| o.get("minerals")).and_then(|m| m.as_object()) {
        for (path, info) in minerals {
            if let Some(state) = info.get("scan_state").and_then(|s| s.as_str()) {
                owned_scans.push((path.clone(), state.to_owned()));
            }
        }
    }
    let mut defaults: Vec<(&str, &str, TestClassDefault<'_>)> = owned_scans
        .iter()
        .map(|(p, s)| (p.as_str(), "scan_state", TestClassDefault::Text(s.as_str())))
        .collect();
    for (cls, field, val) in extra_defaults {
        defaults.push((
            *cls,
            *field,
            match val {
                TestClassDefault::Text(s) => TestClassDefault::Text(s),
                TestClassDefault::Num(n) => TestClassDefault::Num(*n),
                TestClassDefault::ClassPath(tag, t) => TestClassDefault::ClassPath(*tag, t),
            },
        ));
    }

    with_custom_classes_vm(&class_refs, &defaults, |vm| {
        let frame = vm.standalone_frame(Val::null(), 0);
        let cx = BridgeCx {
            vm,
            frame: &frame,
            depth: 0,
            func: "rd_recipe_define",
        };

        // Old side: decode real DM Val through planet::bridge::define -> bridge_v2::parse.
        let v2_val = build_v2_spec_val(&cx, v2);
        let old_spec = planet::parse_v2(&cx, v2_val)
            .unwrap_or_else(|e| panic!("{label}: bridge_v2::parse failed: {e}"));

        // New side: decode recipe JSON + sidecar-backed VM palette/levels through Definition::decode.
        let doc = Node::json(&recipe.to_string()).unwrap();
        let args = match sidecar {
            Some(sc) => build_recipe_args_from_sidecar(&cx, recipe, sc),
            None => build_recipe_args(&cx, v2, recipe, &all_paths),
        };
        let def = Arc::new(
            Definition::decode(&cx, &doc, &args, 0)
                .unwrap_or_else(|e| panic!("{label}: Definition::decode failed: {e}")),
        );
        assert!(def.is_classic, "{label}: expected classic recipe");
        let ctx = def.recipe.classic.as_ref().expect("classic context");

        // Confirm independently derived VM metadata matches between both routes.
        assert!(
            !ctx.spec.tile_classes.is_empty(),
            "{label}: tile_classes must be populated"
        );
        assert_eq!(
            ctx.spec.tile_classes, old_spec.tile_classes,
            "{label}: independently derived tile_classes diverged"
        );
        assert_eq!(
            ctx.spec.smooth_areas, old_spec.smooth_areas,
            "{label}: independently derived smooth_areas diverged"
        );
        assert_eq!(
            ctx.spec.ore.minerals, old_spec.ore.minerals,
            "{label}: independently derived ore minerals / scan_states diverged"
        );
        assert!(
            !ctx.spec.structure_parents.is_empty(),
            "{label}: structure_parents must be populated"
        );
        assert_eq!(
            ctx.spec.structure_parents, old_spec.structure_parents,
            "{label}: independently derived structure_parents diverged"
        );
        let old_biome_keys: Vec<_> = old_spec.population.keys().copied().collect();
        let new_biome_keys: Vec<_> = ctx.spec.population.keys().copied().collect();
        assert_eq!(new_biome_keys, old_biome_keys, "{label}: biome population keys diverged");
        for key in old_biome_keys {
            let old_p = &old_spec.population[&key];
            let new_p = &ctx.spec.population[&key];
            assert_eq!(new_p.flora, old_p.flora, "{label}: flora spawn classes diverged");
            assert_eq!(new_p.features, old_p.features, "{label}: feature spawn classes diverged");
            assert_eq!(new_p.mobs, old_p.mobs, "{label}: mob spawn classes diverged");
            assert_eq!(new_p.dangerous, old_p.dangerous, "{label}: dangerous spawn classes diverged");
            assert_eq!(new_p.megafauna, old_p.megafauna, "{label}: megafauna classes diverged");
            if !old_p.flora.is_empty() {
                assert_eq!(new_p.flora_chance, old_p.flora_chance);
            }
            if !old_p.features.is_empty() {
                assert_eq!(new_p.feature_chance, old_p.feature_chance);
            }
            if !old_p.mobs.is_empty() {
                assert_eq!(new_p.mob_chance, old_p.mob_chance);
            }
        }

        let level_count = recipe["levels"].as_array().unwrap().len() as u8;
        for &(size, band, seed) in runs {
            let params = GenParams {
                levels: level_count,
                seed,
                width: size,
                height: size,
                band,
            };
            let old = planet_emit::generate(&old_spec, &params, &NoCx(seed))
                .unwrap_or_else(|e| panic!("{label} ({size} b{band} s{seed}): old generate failed: {e}"));
            let boxed = def
                .generate(size, size, band, &Inputs::default(), &NoCx(seed))
                .unwrap_or_else(|e| panic!("{label} ({size} b{band} s{seed}): recipe generate failed: {e}"));
            let recipe_out = boxed
                .downcast_ref::<Output>()
                .expect("classic Definition::generate returns v2::Output");
            assert!(!recipe_out.is_authored());
            assert!(recipe_out.recipe.is_some());
            assert_eq!(
                recipe_out.special_ore(),
                &old_spec.ore.special_turfs(band),
                "{label} ({size} b{band} s{seed}): special_ore mismatch"
            );
            assert_eq!(
                recipe_out.hash, old.hash,
                "{label} ({size} b{band} s{seed}): hash mismatch"
            );
            assert_eq!(recipe_out.generated_levels().len(), old.levels.len());
            for (d, (got, want)) in recipe_out
                .generated_levels()
                .iter()
                .zip(&old.levels)
                .enumerate()
            {
                assert_eq!(
                    *got, want,
                    "{label} ({size} b{band} s{seed} level {d}): generated level mismatch"
                );
            }
            if !old_spec.ruins.entries.is_empty() {
                assert!(
                    !recipe_out.generated_levels()[0].plans.ruins.is_empty(),
                    "{label} ({size} b{band} s{seed}): expected non-empty ruins"
                );
            }
            if old_spec.rivers.is_some() {
                let river_cells: usize = recipe_out.generated_levels()[0]
                    .data
                    .columns
                    .iter()
                    .find(|c| c.name == "planet_river")
                    .unwrap()
                    .bytes
                    .iter()
                    .map(|b| b.count_ones() as usize)
                    .sum();
                assert!(
                    river_cells > 0,
                    "{label} ({size} b{band} s{seed}): expected non-zero river cells"
                );
            }
            if !old_spec.ore.walls.is_empty() {
                let ore_cells: usize = recipe_out
                    .generated_levels()
                    .iter()
                    .map(|lv| {
                        let min_col = &lv
                            .data
                            .columns
                            .iter()
                            .find(|c| c.name == "mineralType")
                            .unwrap()
                            .bytes;
                        let minerals = min_col
                            .chunks_exact(2)
                            .filter(|b| u16::from_le_bytes([b[0], b[1]]) != 0)
                            .count();
                        let specials = lv
                            .data
                            .cells
                            .iter()
                            .filter(|c| {
                                recipe_out
                                    .special_ore()
                                    .contains(&lv.data.classes[usize::from(c.class)])
                            })
                            .count();
                        minerals + specials
                    })
                    .sum();
                assert!(
                    ore_cells > 0,
                    "{label} ({size} b{band} s{seed}): expected non-zero ore cells"
                );
            }
            if level_count == 1
                && !old_spec.wide_docks.is_empty()
                && usize::from(size) * usize::from(size) > crate::engine::planet::spec::CLASSIC_SURFACE_AREA
            {
                let lv = &recipe_out.generated_levels()[0];
                let w = usize::from(lv.data.width);
                let flags_col = &lv
                    .data
                    .columns
                    .iter()
                    .find(|c| c.name == "turf_flags")
                    .unwrap()
                    .bytes;
                let need = crate::engine::planet::spec::NO_RUINS
                    | crate::engine::planet::spec::NO_LAVA_GEN;
                let mut berth_cells = 0usize;
                for dock in &old_spec.wide_docks {
                    for y in usize::from(dock.y)..usize::from(dock.y) + usize::from(dock.height) {
                        for x in usize::from(dock.x)..usize::from(dock.x) + usize::from(dock.width) {
                            let c = y * w + x;
                            let f = u32::from_le_bytes(flags_col[c * 4..c * 4 + 4].try_into().unwrap());
                            assert_eq!(f & need, need, "{label}: berth cell missing NO_RUINS|NO_LAVA_GEN");
                            assert_eq!(lv.data.cells[c].flags & 1, 0, "{label}: berth cell stayed dense");
                            berth_cells += 1;
                        }
                    }
                }
                assert!(berth_cells > 0, "{label}: expected wide berths cleared");
            }
            for d in 0..usize::from(level_count).saturating_sub(1) {
                assert!(
                    !recipe_out.generated_levels()[d].plans.links.is_empty(),
                    "{label} ({size} b{band} s{seed}): expected non-empty stack links on level {}",
                    d + 1
                );
            }
            assert!(
                recipe_out.generated_levels()[0]
                    .scan_states
                    .iter()
                    .any(|s| s.starts_with("rock_")),
                "{label} ({size} b{band} s{seed}): expected mineral scan_state in generated level"
            );
        }
    });
}

#[test]
fn classic_definition_decode_and_generate_derives_vm_classes_scans_smoothing_and_spawns() {
    use crate::engine::{
        bridge::BridgeCx,
        planet::spec::{GenParams, emit as planet_emit},
        recipe::input::Inputs,
    };
    use crate::runtime::{TestClassDefault, Val, with_custom_classes_vm};

    let v2: serde_json::Value = serde_json::from_str(
        r#"{
          "v": 2,
          "name": "/datum/planet/vm_bridge_test",
          "mountain_height": 0.5,
          "perlin_zoom": 25,
          "heat_shares": [20, 20, 20, 5, 15, 20],
          "cave_heat_shares": [25, 25, 25, 25],
          "humidity_shares": [20, 20, 20, 20, 20],
          "ca": [45, 10, 4, 3],
          "biomes": [
            {
              "key": "/datum/biome/surface",
              "open": {"/turf/open/floor": 1},
              "closed": [],
              "flora": {"/obj/structure/flora": 10},
              "features": {"/obj/structure/ladder": 2, "/obj/structure/spawner": 1},
              "mobs": {"megafauna": 1, "/obj/effect/mob_spawner": 20},
              "dangerous": {"/obj/structure/spawner": 1},
              "megafauna": {"/mob/boss": 1},
              "flora_chance": 5,
              "feature_chance": 3,
              "mob_chance": 4
            },
            {
              "key": "/datum/biome/cave",
              "open": {"/turf/open/floor": 1},
              "closed": {"/turf/closed/rock": 1},
              "mobs": {"/obj/effect/mob_spawner": 20},
              "mob_chance": 4
            }
          ],
          "overworld": [
            ["/datum/biome/surface","/datum/biome/surface","/datum/biome/surface","/datum/biome/surface","/datum/biome/surface"],
            ["/datum/biome/surface","/datum/biome/surface","/datum/biome/surface","/datum/biome/surface","/datum/biome/surface"],
            ["/datum/biome/surface","/datum/biome/surface","/datum/biome/surface","/datum/biome/surface","/datum/biome/surface"],
            ["/datum/biome/surface","/datum/biome/surface","/datum/biome/surface","/datum/biome/surface","/datum/biome/surface"],
            ["/datum/biome/surface","/datum/biome/surface","/datum/biome/surface","/datum/biome/surface","/datum/biome/surface"],
            ["/datum/biome/surface","/datum/biome/surface","/datum/biome/surface","/datum/biome/surface","/datum/biome/surface"]
          ],
          "caves": [
            ["/datum/biome/cave","/datum/biome/cave","/datum/biome/cave","/datum/biome/cave","/datum/biome/cave"],
            ["/datum/biome/cave","/datum/biome/cave","/datum/biome/cave","/datum/biome/cave","/datum/biome/cave"],
            ["/datum/biome/cave","/datum/biome/cave","/datum/biome/cave","/datum/biome/cave","/datum/biome/cave"],
            ["/datum/biome/cave","/datum/biome/cave","/datum/biome/cave","/datum/biome/cave","/datum/biome/cave"]
          ],
          "rivers": {"turf_type": "/turf/open/lava", "node_count": 4, "spread_chance": 25, "spread_loss": 11, "detour_chance": 20, "biomes": null},
          "ore": {
            "walls": {
              "/turf/closed/rock": [
                {"chance": 25, "choices": {"/obj/item/ore/iron": 10, "/turf/closed/special": 4}},
                {"chance": 25, "choices": {"/obj/item/ore/iron": 10, "/turf/closed/special": 4}},
                {"chance": 25, "choices": {"/obj/item/ore/iron": 10, "/turf/closed/special": 4}}
              ]
            },
            "minerals": {
              "/obj/item/ore/iron": {"spread_chance": 15, "scan_state": "rock_Iron"}
            }
          },
          "tile_classes": {
            "/turf/open/floor": {"dense": 0, "opaque": 0, "gas": "o2=21", "turf_flags": 0, "indestructible_floor": 0, "smoothing_flags": 0, "smoothing_groups": [0], "can_smooth_with": [0], "base_icon_state": "floor", "image": 0, "icon_variants": []},
            "/turf/open/lava": {"dense": 0, "opaque": 0, "gas": "o2=21", "turf_flags": 0, "indestructible_floor": 0, "smoothing_flags": 9, "smoothing_groups": [2], "can_smooth_with": [2], "base_icon_state": "lava", "image": 0, "icon_variants": []},
            "/turf/closed/rock": {"dense": 1, "opaque": 1, "gas": null, "turf_flags": 0, "indestructible_floor": 0, "smoothing_flags": 9, "smoothing_groups": [57], "can_smooth_with": [57], "base_icon_state": "rock", "image": 0, "icon_variants": [], "mineral_floor": "/turf/open/floor", "mineral_amount": 3, "scan_state": ""},
            "/turf/closed/special": {"dense": 1, "opaque": 1, "gas": null, "turf_flags": 0, "indestructible_floor": 0, "smoothing_flags": 9, "smoothing_groups": [57], "can_smooth_with": [57], "base_icon_state": "special", "image": 0, "icon_variants": [], "mineral_floor": "/turf/open/floor", "mineral_amount": 1, "scan_state": "rock_Special"}
          },
          "smooth_areas": [[0], null],
          "bands": [
            {"mob_chance_mult": 1, "mob_upgrade_prob": 0, "spawner_budget": 3, "anomaly_budget": 1, "megafauna_allowed": 0, "anomalies": {"/obj/effect/anomaly": 10}},
            {"mob_chance_mult": 1.3, "mob_upgrade_prob": 20, "spawner_budget": 3, "anomaly_budget": 2, "megafauna_allowed": 1, "anomalies": {"/obj/effect/anomaly": 10}},
            {"mob_chance_mult": 1.6, "mob_upgrade_prob": 40, "spawner_budget": 3, "anomaly_budget": 3, "megafauna_allowed": 1, "anomalies": {"/obj/effect/anomaly": 10}}
          ],
          "dock_strip_rows": 4
        }"#,
    )
    .unwrap();

    // Recipe JSON intentionally omits ore.scan_state so Definition::decode must read
    // /obj/item/ore/iron.scan_state from VM class_defaults, and derives smooth_areas
    // from /area/planet/surface.area_limited_icon_smoothing.
    let doc_json = r#"{
      "recipe": 1,
      "name": "/datum/planet/vm_bridge_test",
      "sizes": {"min": 16, "max": 128},
      "levels": ["surface"],
      "params": {"mountain_height": 0.5, "mob_chance_mult": [1, 1.3, 1.6], "mob_upgrade": [0, 20, 40]},
      "kinds": {"surface": "turfs"},
      "areas": {"surface": "/area/planet/surface", "cave": "/area/planet/cave"},
      "biomes": {
        "surface": {
          "key": "/datum/biome/surface",
          "open": [["/turf/open/floor", 1]],
          "flora": {"chance": 5, "list": [["/obj/structure/flora", 10]]},
          "features": {"chance": 3, "list": [["/obj/structure/ladder", 2], ["/obj/structure/spawner", 1]]},
          "mobs": {"chance": 4, "list": [["megafauna", 1], ["/obj/effect/mob_spawner", 20]]},
          "dangerous": [["/obj/structure/spawner", 1]],
          "megafauna": [["/mob/boss", 1]]
        },
        "cave": {
          "key": "/datum/biome/cave",
          "open": [["/turf/open/floor", 1]],
          "closed": [["/turf/closed/rock", 1]],
          "mobs": {"chance": 4, "list": [["/obj/effect/mob_spawner", 20]]}
        }
      },
      "stages": [
        {
          "stage": "terrain",
          "level": "surface",
          "zoom": 25,
          "mountain_height": "mountain_height",
          "heat_shares": [20, 20, 20, 5, 15, 20],
          "cave_heat_shares": [25, 25, 25, 25],
          "humidity_shares": [20, 20, 20, 20, 20],
          "ca": {"fill": 45, "iterations": 10, "birth": 4, "death": 3},
          "overworld": [
            ["surface","surface","surface","surface","surface"],
            ["surface","surface","surface","surface","surface"],
            ["surface","surface","surface","surface","surface"],
            ["surface","surface","surface","surface","surface"],
            ["surface","surface","surface","surface","surface"],
            ["surface","surface","surface","surface","surface"]
          ],
          "caves": [
            ["cave","cave","cave","cave","cave"],
            ["cave","cave","cave","cave","cave"],
            ["cave","cave","cave","cave","cave"],
            ["cave","cave","cave","cave","cave"]
          ]
        },
        {"stage": "ore", "level": "surface", "chance": [25, 25, 25], "profile": {"/obj/item/ore/iron": [10, 10, 10]}, "spread": {"/obj/item/ore/iron": 15}, "walls": {"/turf/closed/rock": {"specials": [["/turf/closed/special", 4]]}}},
        {"stage": "dock_strip", "level": "surface", "rows": 4},
        {"stage": "rivers", "level": "surface", "turf": "/turf/open/lava", "nodes": 4, "spread": 25, "loss": 11, "detour": 20},
        {"stage": "fauna", "level": "surface", "mode": "classic", "chance": "mob_chance_mult",
         "upgrade": {"chance": "mob_upgrade"},
         "megafauna": {"bands": [1, 2]},
         "spawners": {"budget": [3, 3, 3]},
         "anomalies": {"budget": [1, 2, 3], "list": [["/obj/effect/anomaly", 10]]}}
      ]
    }"#;
    let recipe: serde_json::Value = serde_json::from_str(doc_json).unwrap();
    let extra_defaults = [(
        "/area/planet/surface",
        "area_limited_icon_smoothing",
        TestClassDefault::ClassPath(11, "/area/planet/surface"),
    )];
    verify_vm_bridge_pair("toy", &v2, &recipe, None, &extra_defaults, &[(32, 1, 1042)]);

    // Also verify Definition::decode rejects invalid classic stages through the real entry point.
    let mut all_paths = BTreeSet::new();
    collect_class_paths(&v2, &mut all_paths);
    collect_class_paths(&recipe, &mut all_paths);
    let class_defs = ordered_class_defs(&all_paths);
    let class_refs: Vec<(&str, &str)> = class_defs
        .iter()
        .map(|(p, parent)| (p.as_str(), parent.as_str()))
        .collect();
    let defaults = [
        ("/obj/item/ore/iron", "scan_state", TestClassDefault::Text("rock_Iron")),
        (
            "/area/planet/surface",
            "area_limited_icon_smoothing",
            TestClassDefault::ClassPath(11, "/area/planet/surface"),
        ),
    ];
    with_custom_classes_vm(&class_refs, &defaults, |vm| {
        let frame = vm.standalone_frame(Val::null(), 0);
        let cx = BridgeCx {
            vm,
            frame: &frame,
            depth: 0,
            func: "rd_recipe_define",
        };
        let args = build_recipe_args(&cx, &v2, &recipe, &all_paths);
        let bad_doc = Node::json(&doc_json.replace(r#""loss": 11"#, r#""loss": 0"#)).unwrap();
        let bad_err = Definition::decode(&cx, &bad_doc, &args, 0)
            .err()
            .expect("Definition::decode must reject rivers.loss = 0");
        assert!(
            bad_err.contains("loss: expected value in 10..=100"),
            "unexpected error: {bad_err}"
        );

        // Confirm old side parses via bridge_v2::parse with matching tile_classes/scan_state/smooth_areas.
        let v2_val = build_v2_spec_val(&cx, &v2);
        let old_spec = planet::parse_v2(&cx, v2_val).unwrap();
        let doc = Node::json(doc_json).unwrap();
        let def = Arc::new(Definition::decode(&cx, &doc, &args, 0).unwrap());
        let ctx = def.recipe.classic.as_ref().unwrap();
        assert_eq!(ctx.spec.smooth_areas, [Some(vec![0]), None]);
        assert_eq!(
            ctx.spec.ore.minerals[&vm_cid(&cx, "/obj/item/ore/iron")].scan_state,
            "rock_Iron"
        );
        let rock_tc = &ctx.spec.tile_classes[&vm_cid(&cx, "/turf/closed/rock")];
        assert!(rock_tc.dense && rock_tc.opaque);
        assert_eq!(rock_tc.mineral_floor, Some(vm_cid(&cx, "/turf/open/floor")));
        assert_eq!(rock_tc.mineral_amount, 3);
        assert_eq!(rock_tc.smoothing_flags, 9);
        assert_eq!(rock_tc, &old_spec.tile_classes[&vm_cid(&cx, "/turf/closed/rock")]);
        let params = GenParams {
            levels: 1,
            seed: 1042,
            width: 32,
            height: 32,
            band: 1,
        };
        let old = planet_emit::generate(&old_spec, &params, &NoCx(1042)).unwrap();
        let boxed = def.generate(32, 32, 1, &Inputs::default(), &NoCx(1042)).unwrap();
        let out = boxed.downcast_ref::<Output>().unwrap();
        assert_eq!(out.hash, old.hash);
        assert!(out.generated_levels()[0].scan_states.iter().any(|s| s == "rock_Iron"));

        // Skipped ore (`when: 0`) must not contribute to context or special_ore.
        let skipped_ore_doc = Node::json(&doc_json.replace(
            r#"{"stage": "ore","#,
            r#"{"stage": "ore", "when": 0,"#,
        ))
        .unwrap();
        let skipped_def = Arc::new(Definition::decode(&cx, &skipped_ore_doc, &args, 0).unwrap());
        let skipped_ctx = skipped_def.recipe.classic.as_ref().unwrap();
        assert!(skipped_ctx.spec.ore.walls.is_empty());
        let skipped_out = skipped_def
            .generate(32, 32, 1, &Inputs::default(), &NoCx(1042))
            .unwrap();
        let skipped_out = skipped_out.downcast_ref::<Output>().unwrap();
        assert!(skipped_out.special_ore().is_empty());

        // Band-gated ore (`when: "band == 2"`) must report empty special_ore on band 0
        // and populated special_ore on band 2.
        let gated_ore_doc = Node::json(&doc_json.replace(
            r#"{"stage": "ore","#,
            r#"{"stage": "ore", "when": "band == 2","#,
        ))
        .unwrap();
        let gated_def = Arc::new(Definition::decode(&cx, &gated_ore_doc, &args, 0).unwrap());
        let b0 = gated_def
            .generate(32, 32, 0, &Inputs::default(), &NoCx(1042))
            .unwrap();
        assert!(b0.downcast_ref::<Output>().unwrap().special_ore().is_empty());
        let b2 = gated_def
            .generate(32, 32, 2, &Inputs::default(), &NoCx(1042))
            .unwrap();
        assert!(
            b2.downcast_ref::<Output>()
                .unwrap()
                .special_ore()
                .contains(&vm_cid(&cx, "/turf/closed/special"))
        );

        // Conflicting tile_classes across levels must be rejected instead of first-level-wins.
        let stack_doc_json = r#"{
          "recipe": 1,
          "name": "/datum/planet/vm_conflict_classes",
          "sizes": {"min": 16, "max": 128},
          "levels": ["surface", "caverns"],
          "kinds": {"surface": "turfs", "caverns": "turfs"},
          "areas": {"surface": "/area/planet/surface", "cave": "/area/planet/cave"},
          "biomes": {
            "surface": {"key": "/datum/biome/surface", "open": [["/turf/open/floor", 1]]},
            "cave": {"key": "/datum/biome/cave", "open": [["/turf/open/floor", 1]], "closed": [["/turf/closed/rock", 1]]}
          },
          "stages": [
            {"stage": "terrain", "level": "surface", "zoom": 25, "mountain_height": 0.5,
             "heat_shares": [20,20,20,5,15,20], "cave_heat_shares": [25,25,25,25], "humidity_shares": [20,20,20,20,20],
             "ca": {"fill": 45, "iterations": 4, "birth": 4, "death": 3},
             "overworld": [["surface","surface","surface","surface","surface"],["surface","surface","surface","surface","surface"],["surface","surface","surface","surface","surface"],["surface","surface","surface","surface","surface"],["surface","surface","surface","surface","surface"],["surface","surface","surface","surface","surface"]],
             "caves": [["cave","cave","cave","cave","cave"],["cave","cave","cave","cave","cave"],["cave","cave","cave","cave","cave"],["cave","cave","cave","cave","cave"]]},
            {"stage": "terrain", "level": "caverns", "zoom": 25, "mountain_height": 0.5,
             "heat_shares": [20,20,20,5,15,20], "cave_heat_shares": [25,25,25,25], "humidity_shares": [20,20,20,20,20],
             "ca": {"fill": 50, "iterations": 4, "birth": 4, "death": 3},
             "caves": [["cave","cave","cave","cave","cave"],["cave","cave","cave","cave","cave"],["cave","cave","cave","cave","cave"],["cave","cave","cave","cave","cave"]],
             "cave_only": 1}
          ]
        }"#;
        let stack_doc = Node::json(stack_doc_json).unwrap();
        let mut alt_classes = v2["tile_classes"].clone();
        alt_classes["/turf/open/floor"]["gas"] = serde_json::json!("co2=99");
        let conflict_levels = crate::engine::bridge::make_assoc(
            &cx,
            &[
                (
                    "surface",
                    crate::engine::bridge::make_assoc(
                        &cx,
                        &[
                            ("air", crate::engine::bridge::make_text(&cx, "o2=21")),
                            ("baseturf", vm_cval(&cx, "/turf/open/floor")),
                            ("classes", build_tile_classes_assoc(&cx, &v2["tile_classes"])),
                        ],
                    ),
                ),
                (
                    "caverns",
                    crate::engine::bridge::make_assoc(
                        &cx,
                        &[
                            ("air", crate::engine::bridge::make_text(&cx, "co2=99")),
                            ("baseturf", vm_cval(&cx, "/turf/open/floor")),
                            ("classes", build_tile_classes_assoc(&cx, &alt_classes)),
                        ],
                    ),
                ),
            ],
        );
        let conflict_args = [Val::null(), args[1], conflict_levels, Val::null()];
        let conflict_err = Definition::decode(&cx, &stack_doc, &conflict_args, 0)
            .err()
            .expect("conflicting per-level tile_classes must be rejected");
        assert!(
            conflict_err.contains("conflicting tile class definition"),
            "unexpected error: {conflict_err}"
        );
    });
}

#[test]
fn vm_bridge_parity_real_single_level_lava_big() {
    use crate::runtime::TestClassDefault;

    let v2: serde_json::Value =
        serde_json::from_str(include_str!("recipes/classic/lava_big.v2.json")).unwrap();
    let recipe: serde_json::Value =
        serde_json::from_str(include_str!("recipes/classic/lava_big.recipe.json")).unwrap();
    let sidecar: serde_json::Value =
        serde_json::from_str(include_str!("recipes/classic/lava_big.sidecar.json")).unwrap();
    verify_vm_bridge_pair(
        "lava_big",
        &v2,
        &recipe,
        Some(&sidecar),
        &[],
        &[(123, 1, 1042), (255, 2, 2718), (510, 1, 1042)],
    );

    // Also exercise non-null VM area_limited_icon_smoothing and VM mineral scan_state
    // derivation on the real lava_big spec (strip ore.scan_state from the recipe JSON).
    let mut v2_smooth = v2;
    v2_smooth["smooth_areas"] = serde_json::json!([[0], null]);
    let mut recipe_vm_scans = recipe;
    for stage in recipe_vm_scans["stages"].as_array_mut().unwrap() {
        if stage["stage"] == "ore" {
            stage.as_object_mut().unwrap().remove("scan_state");
        }
    }
    let extra_defaults = [(
        "/area/overmap_encounter/planetoid/lava",
        "area_limited_icon_smoothing",
        TestClassDefault::ClassPath(11, "/area/overmap_encounter/planetoid/lava"),
    )];
    verify_vm_bridge_pair(
        "lava_big_vm_derived_scans_and_smooth",
        &v2_smooth,
        &recipe_vm_scans,
        Some(&sidecar),
        &extra_defaults,
        &[(123, 1, 1042)],
    );
}

#[test]
fn vm_bridge_parity_real_three_level_snow_deep() {
    let v2: serde_json::Value =
        serde_json::from_str(include_str!("recipes/classic/snow_deep.v2.json")).unwrap();
    let recipe: serde_json::Value =
        serde_json::from_str(include_str!("recipes/classic/snow_deep.recipe.json")).unwrap();
    let sidecar: serde_json::Value =
        serde_json::from_str(include_str!("recipes/classic/snow_deep.sidecar.json")).unwrap();
    verify_vm_bridge_pair(
        "snow_deep",
        &v2,
        &recipe,
        Some(&sidecar),
        &[],
        &[(123, 1, 1042), (255, 2, 2718), (510, 1, 1042)],
    );
}

#[test]
fn classic_recipe_job_refuses_authored_commit_options() {
    use crate::engine::{
        bridge::{BridgeCx, make_assoc, make_list},
        jobs::{JobSpec, JobStatus},
        recipe::input::Inputs,
    };
    use crate::runtime::{TestClassDefault, Val, with_custom_classes_vm};

    let recipe: serde_json::Value =
        serde_json::from_str(include_str!("recipes/classic/lava_big.recipe.json")).unwrap();
    let sidecar: serde_json::Value =
        serde_json::from_str(include_str!("recipes/classic/lava_big.sidecar.json")).unwrap();
    let mut all_paths = BTreeSet::new();
    collect_class_paths(&recipe, &mut all_paths);
    collect_class_paths(&sidecar, &mut all_paths);
    let class_defs = ordered_class_defs(&all_paths);
    let class_refs: Vec<(&str, &str)> = class_defs
        .iter()
        .map(|(p, parent)| (p.as_str(), parent.as_str()))
        .collect();
    let defaults: [(&str, &str, TestClassDefault<'_>); 0] = [];
    with_custom_classes_vm(&class_refs, &defaults, |vm| {
        let frame = vm.standalone_frame(Val::null(), 0);
        let cx = BridgeCx {
            vm,
            frame: &frame,
            depth: 0,
            func: "rd_level_commit_begin",
        };
        let doc = Node::json(&recipe.to_string()).unwrap();
        let args = build_recipe_args_from_sidecar(&cx, &recipe, &sidecar);
        let def = Arc::new(Definition::decode(&cx, &doc, &args, 0).unwrap());
        let def_clone = def.clone();
        let handle = vm
            .engine
            .jobs
            .submit(
                0,
                JobSpec {
                    system: "recipe",
                    seed: 1042,
                    deadline_tick: None,
                    latency_ticks: None,
                    bytes_hint: 0,
                    run: Box::new(move |gcx| {
                        def_clone.generate(123, 123, 1, &Inputs::default(), gcx)
                    }),
                },
            )
            .expect("submit classic recipe job");
        while vm.engine.jobs.status(handle).unwrap() != JobStatus::Done {
            vm.engine.jobs.pump(vm);
            std::thread::sleep(Duration::from_millis(2));
        }

        // Passing authored commit options (ordinary_air or a perimeter ring) on a
        // classic recipe job must be refused just like the old v2 route, preventing
        // any reach into perimeter.rs:89.
        let air_opts = make_assoc(&cx, &[("ordinary_air", Val::num(1.))]);
        let err = planet::v2::prepare_level(&cx, handle, 0, 1, 1, 1, &[], Some(air_opts), false)
            .err()
            .expect("classic job must refuse ordinary_air commit options");
        assert_eq!(err, "authored commit options require a recipe job");

        let ring_len = 2 * (123 + 123) + 4;
        let ring = make_list(&cx, &vec![Val::null(); ring_len]);
        let classes = make_assoc(&cx, &[]);
        let perim_opts = make_assoc(
            &cx,
            &[
                ("ring", ring),
                ("classes", classes),
                ("image_multiz", Val::num(1.)),
            ],
        );
        let err = planet::v2::prepare_level(&cx, handle, 0, 1, 1, 1, &[], Some(perim_opts), false)
            .err()
            .expect("classic job must refuse perimeter commit options");
        assert_eq!(err, "authored commit options require a recipe job");
    });
}

// Stored old-route path-canonical hashes captured through the production VM decoder
// (`planet::parse_v2` + `planet_emit::generate`) for real `lava_big` and 3-level `snow_deep`
// across sizes 123, 255, 510 and bands 0..=2, plus the non-null smooth_areas variant.
// Every shared `(planet, size, band, seed)` matches `STORED_OLD_ROUTE_PATH_HASHES`
// from `PreviewPaths::decode` bit-for-bit, proving VM class-id independence.
const STORED_PARSE_V2_LAVA_BIG: &[(u16, u8, u64, u64)] = &[
    (123, 0, 1042, 0xe58de3b45129d872),
    (123, 1, 1042, 0x83c9edc54c2316a7),
    (123, 2, 1042, 0x23b77b3be789ceb1),
    (255, 0, 1042, 0x89011ccc6aa013d6),
    (255, 1, 1042, 0x996b34783232faed),
    (255, 2, 1042, 0x17b91be3b6ed481e),
    (510, 0, 1042, 0x512534cbe5c2ae32),
    (510, 1, 1042, 0x9c5e478de132f54b),
    (510, 2, 1042, 0xdbee1e0d5d567abc),
    (255, 2, 2718, 0x4927ad9b0fa3b957),
];

const STORED_PARSE_V2_SNOW_DEEP: &[(u16, u8, u64, u64)] = &[
    (123, 0, 1042, 0x36cce2be3f2608f2),
    (123, 1, 1042, 0xa17aefdcd00316e8),
    (123, 2, 1042, 0x03dc04ce0c155897),
    (255, 0, 1042, 0x66e48ef3567a67af),
    (255, 1, 1042, 0x66f7b4d6d43a7102),
    (255, 2, 1042, 0x8613f84999991e58),
    (510, 0, 1042, 0xbffc6208aee4aeac),
    (510, 1, 1042, 0x5de7d9749baa9f06),
    (510, 2, 1042, 0x0353fca2060ae36b),
    (255, 2, 2718, 0xa67cdc3fa0bb6609),
];

const STORED_PARSE_V2_LAVA_BIG_SMOOTH: &[(u16, u8, u64, u64)] = &[
    (123, 1, 1042, 0x4b47c9f071154cb8),
];

#[test]
fn stored_parse_v2_path_hashes_lava_big_and_snow_deep() {
    use crate::engine::{
        bridge::BridgeCx,
        planet::spec::{GenParams, emit as planet_emit, levels::stack_hash_by_path},
        recipe::input::Inputs,
    };
    use crate::runtime::{TestClassDefault, Val, with_custom_classes_vm};

    let lava_v2: serde_json::Value =
        serde_json::from_str(include_str!("recipes/classic/lava_big.v2.json")).unwrap();
    let lava_rec: serde_json::Value =
        serde_json::from_str(include_str!("recipes/classic/lava_big.recipe.json")).unwrap();
    let lava_sc: serde_json::Value =
        serde_json::from_str(include_str!("recipes/classic/lava_big.sidecar.json")).unwrap();
    let snow_v2: serde_json::Value =
        serde_json::from_str(include_str!("recipes/classic/snow_deep.v2.json")).unwrap();
    let snow_rec: serde_json::Value =
        serde_json::from_str(include_str!("recipes/classic/snow_deep.recipe.json")).unwrap();
    let snow_sc: serde_json::Value =
        serde_json::from_str(include_str!("recipes/classic/snow_deep.sidecar.json")).unwrap();
    let mut lava_v2_smooth = lava_v2.clone();
    lava_v2_smooth["smooth_areas"] = serde_json::json!([[0], null]);
    let mut lava_rec_vm_scans = lava_rec.clone();
    for stage in lava_rec_vm_scans["stages"].as_array_mut().unwrap() {
        if stage["stage"] == "ore" {
            stage.as_object_mut().unwrap().remove("scan_state");
        }
    }

    let cases: [(&str, serde_json::Value, serde_json::Value, serde_json::Value, Vec<(&str, &str, TestClassDefault<'_>)>, &[(u16, u8, u64, u64)]); 3] = [
        ("lava_big", lava_v2, lava_rec, lava_sc.clone(), vec![], STORED_PARSE_V2_LAVA_BIG),
        ("snow_deep", snow_v2, snow_rec, snow_sc, vec![], STORED_PARSE_V2_SNOW_DEEP),
        (
            "lava_big_vm_derived_scans_and_smooth",
            lava_v2_smooth,
            lava_rec_vm_scans,
            lava_sc,
            vec![(
                "/area/overmap_encounter/planetoid/lava",
                "area_limited_icon_smoothing",
                TestClassDefault::ClassPath(11, "/area/overmap_encounter/planetoid/lava"),
            )],
            STORED_PARSE_V2_LAVA_BIG_SMOOTH,
        ),
    ];

    for (label, v2, recipe, sidecar, extra_defaults, expected_rows) in cases {
        let mut all_paths = BTreeSet::new();
        collect_class_paths(&v2, &mut all_paths);
        collect_class_paths(&recipe, &mut all_paths);
        collect_class_paths(&sidecar, &mut all_paths);
        let class_defs = ordered_class_defs(&all_paths);
        let class_refs: Vec<(&str, &str)> = class_defs
            .iter()
            .map(|(p, parent)| (p.as_str(), parent.as_str()))
            .collect();
        let mut owned_scans: Vec<(String, String)> = Vec::new();
        if let Some(scans) = sidecar.get("mineral_scans").and_then(|m| m.as_object()) {
            for (path, state) in scans {
                if let Some(s) = state.as_str() {
                    owned_scans.push((path.clone(), s.to_owned()));
                }
            }
        }
        let mut defaults: Vec<(&str, &str, TestClassDefault<'_>)> = owned_scans
            .iter()
            .map(|(p, s)| (p.as_str(), "scan_state", TestClassDefault::Text(s.as_str())))
            .collect();
        for (cls, field, val) in &extra_defaults {
            defaults.push((
                *cls,
                *field,
                match val {
                    TestClassDefault::Text(s) => TestClassDefault::Text(s),
                    TestClassDefault::Num(n) => TestClassDefault::Num(*n),
                    TestClassDefault::ClassPath(tag, t) => TestClassDefault::ClassPath(*tag, t),
                },
            ));
        }
        let levels = recipe["levels"].as_array().unwrap().len() as u8;
        with_custom_classes_vm(&class_refs, &defaults, |vm| {
            let frame = vm.standalone_frame(Val::null(), 0);
            let cx = BridgeCx {
                vm,
                frame: &frame,
                depth: 0,
                func: "rd_planet_define",
            };
            let v2_val = build_v2_spec_val(&cx, &v2);
            let old_spec = planet::parse_v2(&cx, v2_val)
                .unwrap_or_else(|e| panic!("{label}: parse_v2 failed: {e}"));
            let doc = Node::json(&recipe.to_string()).unwrap();
            let args = build_recipe_args_from_sidecar(&cx, &recipe, &sidecar);
            let def = Arc::new(
                Definition::decode(&cx, &doc, &args, 0)
                    .unwrap_or_else(|e| panic!("{label}: Definition::decode failed: {e}")),
            );
            let path_of = |id: u32| -> &str { cx.vm.class_paths[id as usize].as_str() };
            for &(size, band, seed, expected) in expected_rows {
                let params = GenParams {
                    levels,
                    seed,
                    width: size,
                    height: size,
                    band,
                };
                let old = planet_emit::generate(&old_spec, &params, &NoCx(seed))
                    .unwrap_or_else(|e| panic!("{label} ({size} b{band} s{seed}): parse_v2 generate failed: {e}"));
                let old_ph = stack_hash_by_path(&old.levels, &path_of);
                assert_eq!(
                    old_ph, expected,
                    "{label} ({size} b{band} s{seed}): parse_v2 path hash drifted: got {old_ph:#018x}, expected {expected:#018x}"
                );
                let boxed = def
                    .generate(size, size, band, &Inputs::default(), &NoCx(seed))
                    .unwrap_or_else(|e| panic!("{label} ({size} b{band} s{seed}): recipe generate failed: {e}"));
                let out = boxed.downcast_ref::<Output>().unwrap();
                let rec_ph = stack_hash_by_path(&out.generated_levels(), &path_of);
                assert_eq!(
                    rec_ph, expected,
                    "{label} ({size} b{band} s{seed}): recipe VM path hash drifted: got {rec_ph:#018x}, expected {expected:#018x}"
                );
            }
        });
    }
}

#[test]
fn planet_define_rejects_retired_v1_spec() {
    let mut v1: serde_json::Value =
        serde_json::from_str(include_str!("recipes/classic/lava_big.v2.json")).unwrap();
    v1["v"] = serde_json::json!(1);
    let mut all_paths = BTreeSet::new();
    collect_class_paths(&v1, &mut all_paths);
    let class_defs = ordered_class_defs(&all_paths);
    let class_refs: Vec<(&str, &str)> = class_defs
        .iter()
        .map(|(p, parent)| (p.as_str(), parent.as_str()))
        .collect();
    crate::with_custom_classes_vm(&class_refs, &[], |vm| {
        let frame = vm.standalone_frame(Val::null(), 0);
        let cx = BridgeCx {
            vm,
            frame: &frame,
            depth: 0,
            func: "rd_planet_define",
        };
        let v1_val = build_v2_spec_val(&cx, &v1);
        let err = planet::parse_v2(&cx, v1_val).err().expect("v1 spec must be rejected");
        assert!(
            err.contains("planet spec version must be an integer in 2..=2"),
            "unexpected error for v1 spec: {err}"
        );
    });
}
