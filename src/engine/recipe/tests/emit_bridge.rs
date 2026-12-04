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

#[test]
fn classic_definition_decode_and_generate_derives_vm_classes_scans_smoothing_and_spawns() {
    use crate::engine::{
        bridge::{BridgeCx, make_assoc, make_list, make_text},
        planet::spec::{
            BiomePopulation, BiomeSpec, CaParams, GenParams, Mineral, OrePick, OreProfile, OreSpec,
            PlanetSpec, PlanetSpecV2, RiverSpec, Spawn, ZoneBand, emit as planet_emit,
        },
        recipe::input::Inputs,
    };
    use crate::runtime::{TestClassDefault, Val, with_custom_classes_vm};

    let extra_classes: &[(&str, &str)] = &[
        ("/datum/biome", "/datum"),
        ("/datum/biome/surface", "/datum/biome"),
        ("/datum/biome/cave", "/datum/biome"),
        ("/area/planet", "/area"),
        ("/area/planet/surface", "/area/planet"),
        ("/area/planet/cave", "/area/planet"),
        ("/turf/open", "/turf"),
        ("/turf/open/floor", "/turf/open"),
        ("/turf/open/lava", "/turf/open"),
        ("/turf/closed", "/turf"),
        ("/turf/closed/rock", "/turf/closed"),
        ("/turf/closed/special", "/turf/closed"),
        ("/obj/structure", "/obj"),
        ("/obj/structure/flora", "/obj/structure"),
        ("/obj/structure/ladder", "/obj/structure"),
        ("/obj/structure/spawner", "/obj/structure"),
        ("/obj/item", "/obj"),
        ("/obj/item/ore", "/obj/item"),
        ("/obj/item/ore/iron", "/obj/item/ore"),
        ("/obj/effect", "/obj"),
        ("/obj/effect/mob_spawner", "/obj/effect"),
        ("/obj/effect/anomaly", "/obj/effect"),
        ("/mob/boss", "/mob"),
    ];
    let extra_defaults: &[(&str, &str, TestClassDefault<'_>)] = &[
        ("/obj/item/ore/iron", "scan_state", TestClassDefault::Text("rock_Iron")),
        (
            "/area/planet/surface",
            "area_limited_icon_smoothing",
            TestClassDefault::ClassPath(11, "/area/planet/surface"),
        ),
    ];

    with_custom_classes_vm(extra_classes, extra_defaults, |vm| {
        let frame = vm.standalone_frame(Val::null(), 0);
        let cx = BridgeCx {
            vm,
            frame: &frame,
            depth: 0,
            func: "rd_recipe_define",
        };
        let cid = |path: &str| -> u32 {
            cx.vm
                .class_paths
                .iter()
                .position(|p| p == path)
                .unwrap_or_else(|| panic!("missing class {path}")) as u32
        };
        let cval = |path: &str| -> Val {
            let id = cid(path);
            Val {
                tag: cx.frame.world.class_tags[id as usize],
                data: id,
            }
        };

        let make_class_row = |cx: &BridgeCx,
                              dense: bool,
                              opaque: bool,
                              gas: Option<&str>,
                              smoothing_flags: u8,
                              groups: &[i32],
                              can_smooth: &[i32],
                              base_state: &str,
                              mineral_floor: Option<&str>,
                              mineral_amount: u8,
                              scan_state: Option<&str>|
         -> Val {
            let g_list = make_list(
                cx,
                &groups.iter().map(|&n| Val::num(n as f32)).collect::<Vec<_>>(),
            );
            let c_list = make_list(
                cx,
                &can_smooth
                    .iter()
                    .map(|&n| Val::num(n as f32))
                    .collect::<Vec<_>>(),
            );
            let mut pairs = vec![
                ("dense", Val::num(u8::from(dense) as f32)),
                ("opaque", Val::num(u8::from(opaque) as f32)),
                ("gas", gas.map_or_else(Val::null, |s| make_text(cx, s))),
                ("turf_flags", Val::num(0.)),
                ("indestructible_floor", Val::num(0.)),
                ("smoothing_flags", Val::num(f32::from(smoothing_flags))),
                ("smoothing_groups", g_list),
                ("can_smooth_with", c_list),
                ("base_icon_state", make_text(cx, base_state)),
                ("image", Val::num(0.)),
                ("icon_variants", make_list(cx, &[])),
            ];
            if let Some(floor) = mineral_floor {
                pairs.push(("mineral_floor", cval(floor)));
                pairs.push(("mineral_amount", Val::num(f32::from(mineral_amount))));
                pairs.push((
                    "scan_state",
                    scan_state.map_or_else(Val::null, |s| make_text(cx, s)),
                ));
            }
            make_assoc(cx, &pairs)
        };

        // Palette mapping every symbolic name to its real VM type Val.
        let palette_paths = [
            "/datum/biome/surface",
            "/datum/biome/cave",
            "/area/planet/surface",
            "/area/planet/cave",
            "/turf/open/floor",
            "/turf/open/lava",
            "/turf/closed/rock",
            "/turf/closed/special",
            "/obj/structure/flora",
            "/obj/structure/ladder",
            "/obj/structure/spawner",
            "/obj/item/ore/iron",
            "/obj/effect/mob_spawner",
            "/obj/effect/anomaly",
            "/mob/boss",
        ];
        let palette_pairs: Vec<(&str, Val)> = palette_paths.iter().map(|&p| (p, cval(p))).collect();
        let palette_val = make_assoc(&cx, &palette_pairs);

        // Build classes assoc list keyed by turf type Val.
        let classes_list = make_list(&cx, &[]);
        for (path, row) in [
            (
                "/turf/open/floor",
                make_class_row(
                    &cx,
                    false,
                    false,
                    Some("o2=21"),
                    0,
                    &[0],
                    &[0],
                    "floor",
                    None,
                    0,
                    None,
                ),
            ),
            (
                "/turf/open/lava",
                make_class_row(
                    &cx,
                    false,
                    false,
                    Some("o2=21"),
                    9,
                    &[2],
                    &[2],
                    "lava",
                    None,
                    0,
                    None,
                ),
            ),
            (
                "/turf/closed/rock",
                make_class_row(
                    &cx,
                    true,
                    true,
                    None,
                    9,
                    &[57],
                    &[57],
                    "rock",
                    Some("/turf/open/floor"),
                    3,
                    Some(""),
                ),
            ),
            (
                "/turf/closed/special",
                make_class_row(
                    &cx,
                    true,
                    true,
                    None,
                    9,
                    &[57],
                    &[57],
                    "special",
                    Some("/turf/open/floor"),
                    1,
                    Some("rock_Special"),
                ),
            ),
        ] {
            cx.frame.lists().set(classes_list.data, cval(path), row);
        }
        let surface_table = make_assoc(
            &cx,
            &[
                ("air", make_text(&cx, "o2=21")),
                ("baseturf", cval("/turf/open/floor")),
                ("classes", classes_list),
            ],
        );
        let levels_val = make_assoc(&cx, &[("surface", surface_table)]);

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
          "layers": {
            "fields": ["heat", "humidity", "height"],
            "masks": ["cave", "closed"],
            "tags": {
              "heat_band": {"levels": ["surface"], "values": ["a", "b", "c", "d", "e", "f"]},
              "cave_band": {"levels": ["surface"], "values": ["a", "b", "c", "d"]},
              "humid_band": {"levels": ["surface"], "values": ["a", "b", "c", "d", "e"]},
              "biome": {"levels": ["surface"], "values": "biomes"}
            }
          },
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
            {"stage": "classic_climate", "level": "surface", "zoom": 25, "out": {"heat": "heat", "humidity": "humidity", "height": "height"}},
            {"stage": "automaton", "level": "surface", "out": "closed", "fill": 45, "iterations": 10, "birth": 4, "death": 3},
            {"stage": "fields", "level": "surface", "set": [["cave", "height > mountain_height"]]},
            {"stage": "bands", "level": "surface", "out": "heat_band", "field": "heat", "shares": [20, 20, 20, 5, 15, 20]},
            {"stage": "bands", "level": "surface", "out": "cave_band", "field": "heat", "shares": [25, 25, 25, 25]},
            {"stage": "bands", "level": "surface", "out": "humid_band", "field": "humidity", "shares": [20, 20, 20, 20, 20]},
            {"stage": "biome", "level": "surface", "out": "biome", "rules": [
              {"when": "cave", "rows": "cave_band", "cols": "humid_band", "table": [
                ["cave","cave","cave","cave","cave"],
                ["cave","cave","cave","cave","cave"],
                ["cave","cave","cave","cave","cave"],
                ["cave","cave","cave","cave","cave"]
              ]},
              {"rows": "heat_band", "cols": "humid_band", "table": [
                ["surface","surface","surface","surface","surface"],
                ["surface","surface","surface","surface","surface"],
                ["surface","surface","surface","surface","surface"],
                ["surface","surface","surface","surface","surface"],
                ["surface","surface","surface","surface","surface"],
                ["surface","surface","surface","surface","surface"]
              ]}
            ]},
            {"stage": "terrain", "level": "surface", "biome": "biome", "closed": "closed", "cave": "cave", "areas": {"surface": "surface", "cave": "cave"}},
            {"stage": "ore", "level": "surface", "chance": [25, 25, 25], "profile": {"/obj/item/ore/iron": [10, 10, 10]}, "spread": {"/obj/item/ore/iron": 15}, "amount": [1, 3], "walls": {"/turf/closed/rock": {"specials": [["/turf/closed/special", 4]]}}},
            {"stage": "dock_strip", "level": "surface", "rows": 4},
            {"stage": "rivers", "level": "surface", "turf": "/turf/open/lava", "nodes": 4, "spread": 25, "loss": 11, "detour": 20},
            {"stage": "fauna", "level": "surface", "mode": "classic", "where": "1", "chance": "biome.mobs.chance * mob_chance_mult", "pick": "biome.mobs.list",
             "upgrade": {"chance": "mob_upgrade", "pick": "biome.dangerous"},
             "megafauna": {"marker": "megafauna", "bands": [1, 2], "rerolls": 10, "pick": "biome.megafauna", "max": 1},
             "spawners": {"parent": "/obj/structure/spawner", "budget": [3, 3, 3], "spacing": 24},
             "anomalies": {"budget": [1, 2, 3], "spacing": 20, "tries": 400, "list": [["/obj/effect/anomaly", 10]]},
             "avoid": "no_ruin"}
          ]
        }"#;
        let doc = Node::json(doc_json).unwrap();
        let args = [Val::null(), palette_val, levels_val, Val::null()];
        let def = Arc::new(
            Definition::decode(&cx, &doc, &args, 0)
                .expect("Definition::decode must accept valid classic recipe"),
        );
        assert!(def.is_classic);
        let ctx = def.recipe.classic.as_ref().expect("classic context");
        // Verify VM area_limited_icon_smoothing derivation.
        assert_eq!(ctx.spec.smooth_areas, [Some(vec![0]), None]);
        // Verify VM scan_state derivation.
        assert_eq!(
            ctx.spec.ore.minerals[&cid("/obj/item/ore/iron")].scan_state,
            "rock_Iron"
        );
        // Verify VM tile_classes decoding (dense, smoothing, mineral_floor/amount).
        let rock_tc = &ctx.spec.tile_classes[&cid("/turf/closed/rock")];
        assert!(rock_tc.dense && rock_tc.opaque);
        assert_eq!(rock_tc.mineral_floor, Some(cid("/turf/open/floor")));
        assert_eq!(rock_tc.mineral_amount, 3);
        assert_eq!(rock_tc.smoothing_flags, 9);

        // Verify Definition::decode rejects invalid classic stages through the real entry point.
        let bad_doc = Node::json(&doc_json.replace(r#""loss": 11"#, r#""loss": 0"#)).unwrap();
        let bad_err = Definition::decode(&cx, &bad_doc, &args, 0)
            .err()
            .expect("Definition::decode must reject rivers.loss = 0");
        assert!(bad_err.contains("loss"), "unexpected error: {bad_err}");

        let boxed = def
            .generate(32, 32, 1, &Inputs::default(), &NoCx(1042))
            .expect("Definition::generate must succeed");
        let recipe_out = boxed
            .downcast_ref::<Output>()
            .expect("classic Definition::generate returns v2::Output");
        assert!(!recipe_out.is_authored());
        assert!(recipe_out.recipe.is_some());
        assert!(recipe_out.special_ore().contains(&cid("/turf/closed/special")));

        // Build matching old-route PlanetSpecV2 directly using the same VM class IDs and compare.
        let mut old_spec = PlanetSpecV2::new(PlanetSpec {
            v: 2,
            name: "/datum/planet/vm_bridge_test".into(),
            mountain_height: 0.5,
            perlin_zoom: 25.,
            heat_shares: vec![20., 20., 20., 5., 15., 20.],
            cave_heat_shares: vec![25.; 4],
            humidity_shares: vec![20.; 5],
            ca: CaParams {
                initial_closed_chance: 45,
                iterations: 10,
                birth_limit: 4,
                death_limit: 3,
            },
            biomes: vec![
                BiomeSpec {
                    key: cid("/datum/biome/surface"),
                    open: vec![(cid("/turf/open/floor"), 1)],
                    closed: vec![],
                },
                BiomeSpec {
                    key: cid("/datum/biome/cave"),
                    open: vec![(cid("/turf/open/floor"), 1)],
                    closed: vec![(cid("/turf/closed/rock"), 1)],
                },
            ],
            overworld: vec![vec![0; 5]; 6],
            caves: vec![vec![1; 5]; 4],
        })
        .unwrap();
        old_spec.tile_classes = ctx.spec.tile_classes.clone();
        old_spec.smooth_areas = [Some(vec![0]), None];
        old_spec.dock_strip_rows = 4;
        old_spec.rivers = Some(RiverSpec {
            turf_type: cid("/turf/open/lava"),
            node_count: 4,
            spread_chance: 25.,
            spread_loss: 11.,
            detour_chance: 20.,
            biomes: None,
        });
        let ore_profiles = std::array::from_fn(|_| OreProfile {
            chance: 25,
            choices: vec![
                (OrePick::Mineral(cid("/obj/item/ore/iron")), 10),
                (OrePick::SpecialTurf(cid("/turf/closed/special")), 4),
            ],
        });
        old_spec.ore = OreSpec {
            walls: BTreeMap::from([(cid("/turf/closed/rock"), ore_profiles)]),
            minerals: BTreeMap::from([(
                cid("/obj/item/ore/iron"),
                Mineral {
                    spread_chance: 15,
                    scan_state: "rock_Iron".into(),
                },
            )]),
        };
        let mut parents = BTreeMap::new();
        for p in [
            "/obj/structure/flora",
            "/obj/structure/ladder",
            "/obj/structure/spawner",
            "/obj/effect/mob_spawner",
        ] {
            let id = cid(p);
            parents.insert(id, planet::v2::ancestry(&cx, id));
        }
        old_spec.structure_parents = parents;
        old_spec.population.insert(
            cid("/datum/biome/surface"),
            BiomePopulation {
                flora: vec![(Spawn::Structure(cid("/obj/structure/flora")), 10)],
                features: vec![
                    (Spawn::Ladder(cid("/obj/structure/ladder")), 2),
                    (Spawn::Spawner(cid("/obj/structure/spawner")), 1),
                ],
                mobs: vec![
                    (Spawn::Megafauna, 1),
                    (Spawn::Type(cid("/obj/effect/mob_spawner")), 20),
                ],
                dangerous: vec![(Spawn::Spawner(cid("/obj/structure/spawner")), 1)],
                megafauna: vec![(cid("/mob/boss"), 1)],
                flora_chance: 5.,
                feature_chance: 3.,
                mob_chance: 4.,
            },
        );
        old_spec.population.insert(
            cid("/datum/biome/cave"),
            BiomePopulation {
                mobs: vec![(Spawn::Type(cid("/obj/effect/mob_spawner")), 20)],
                mob_chance: 4.,
                ..BiomePopulation::default()
            },
        );
        old_spec.bands = ZoneBand::defaults();
        for b in &mut old_spec.bands {
            b.anomalies = vec![(cid("/obj/effect/anomaly"), 10)];
        }
        let params = GenParams {
            levels: 1,
            seed: 1042,
            width: 32,
            height: 32,
            band: 1,
        };
        let old = planet_emit::generate(&old_spec, &params, &NoCx(1042)).unwrap();
        assert_eq!(recipe_out.hash, old.hash);
        assert_eq!(recipe_out.generated_levels().len(), old.levels.len());
        assert_eq!(recipe_out.generated_levels()[0], &old.levels[0]);
        assert!(
            recipe_out.generated_levels()[0]
                .scan_states
                .iter()
                .any(|s| s == "rock_Iron"),
            "VM-derived scan_state must appear in generated level"
        );
    });
}
