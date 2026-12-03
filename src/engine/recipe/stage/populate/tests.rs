use super::*;
use crate::engine::jobs::{JobSpec, JobSystem, NoCx};
use crate::engine::recipe::stage;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

fn fixture(text: &str) -> (Node, Names) {
    let root = Node::json(text).unwrap();
    let names = Names::from_doc(&root).unwrap();
    (root, names)
}
fn small(body: &str) -> (Node, Names) {
    fixture(&format!(
        r#"{{"levels":["s","d"],"kinds":{{"s":["ground","hole"],"d":["rock"]}},
        "sets":{{"land":["s.ground"]}},
        "layers":{{"sites":["points"],"masks":["path"],"tags":{{"tint":{{"levels":["s"],"values":["red","blue"]}}}}}},
        "connectors":{{"ladder":{{"object":"rungs","dir":"north","on":"upper"}}}},
        "stages":[{body}]}}"#
    ))
}
fn steps(root: &Node) -> &[Node] {
    root.req("stages").unwrap().list().unwrap()
}
fn decode_stage(b: &Node, n: &Names) -> Box<dyn Stage> {
    stage::decode(b.named("stage").unwrap(), b, n).unwrap()
}
fn run(b: &Node, n: &Names, l: &mut Layers) {
    let (w, h) = l.size();
    decode_stage(b, n)
        .run(
            l,
            &Env {
                names: n,
                w,
                h,
                band: 0,
                seed: 123,
                stream: 357,
                params: &[],
            },
            &NoCx(123),
        )
        .unwrap();
}
fn site(level: Level, x: u16, y: u16) -> Site {
    Site {
        level,
        x,
        y,
        attrs: [0.; 4],
    }
}

#[test]
fn scatter_cap_and_visit_order() {
    let body = r#"{"stage":"scatter","level":"s","where":1,"order":"SCAN","groups":{"g":{"cap":12}},
        "tables":[{"kinds":["ground"],"rows":[{"below":1,"place":"plant","group":"g"}]}]}"#;
    for order in ["scan", "hashed"] {
        let (r, n) = small(&body.replace("SCAN", order));
        let mut l = Layers::new(&n, 24, 24);
        run(&steps(&r)[0], &n, &mut l);
        assert_eq!(l.objects().len(), 12);
        if order == "scan" {
            assert!(
                l.objects()
                    .iter()
                    .enumerate()
                    .all(|(i, p)| p.y == 1 && p.x as usize == i + 1)
            );
        } else {
            assert!(l.objects().first().unwrap().y <= 6 && l.objects().last().unwrap().y >= 18);
            assert!(
                l.objects()
                    .iter()
                    .map(|p| p.y)
                    .collect::<BTreeSet<_>>()
                    .len()
                    >= 6
            );
        }
    }
}

#[test]
fn scatter_spacing_and_one_roll_across_tables() {
    let (r, n) = small(
        r#"{"stage":"scatter","level":"s","where":1,"order":"scan","groups":{"g":{"cap":64,"spacing":3}},
        "tables":[{"kinds":["ground"],"rows":[{"above":1,"place":"never"}]},
                  {"kinds":["ground"],"rows":[{"below":1,"place":"tree","group":"g"}]},
                  {"kinds":["ground"],"rows":[{"below":1,"place":"fallback"}]}]}"#,
    );
    let mut l = Layers::new(&n, 9, 8);
    run(&steps(&r)[0], &n, &mut l);
    assert_eq!(l.objects().len(), 9);
    for (i, p) in l.objects().iter().enumerate() {
        assert_eq!(p.name, n.palette_id("tree").unwrap());
        assert!(
            l.objects()[..i]
                .iter()
                .all(|q| p.x.abs_diff(q.x).pow(2) + p.y.abs_diff(q.y).pow(2) >= 9)
        );
    }
}
#[test]
fn scatter_guard_argument_and_variables() {
    let (r, n) = small(
        r#"{"stage":"scatter","level":"s","where":"y == 1","order":"scan",
        "tables":[{"kinds":["ground"],"where":"x <= 2","rows":[{"below":1,"place":"tree","unless":"x == 1",
                  "arg":"x+4","vars":{"icon_state":"bloom","dir":8,"scale":{"expr":"x*3"}}},
                  {"below":1,"place":"fallback"}]}]}"#,
    );
    let mut l = Layers::new(&n, 3, 2);
    run(&steps(&r)[0], &n, &mut l);
    assert_eq!(l.objects().len(), 1);
    let p = &l.objects()[0];
    assert_eq!((p.x, p.y), (2, 1));
    let value = |s| {
        &p.vars
            .iter()
            .find(|v| v.0 == n.palette_id(s).unwrap())
            .unwrap()
            .1
    };
    assert_eq!(value("arg"), &Value::Num(6.));
    assert_eq!(value("icon_state"), &Value::Text("bloom".into()));
    assert_eq!(value("dir"), &Value::Num(8.));
    assert_eq!(value("scale"), &Value::Num(6.));
}

#[test]
fn junction_matches_all_47_tg_states_and_conditional_lights() {
    let (r, n) = small(
        r##"{"stage":"decorate","level":"s","kind":"junction","from":"path","object":"vein",
        "state":"v-{junction}","light":{"when":"junction == 0","range":2,"power":0.7,"color":"#abc"}}"##,
    );
    // All 256 raw neighborhoods on one hand-built mask, separated by gutters.
    // Bits here follow tg's published N,S,E,W,NE,SE,SW,NW constants.
    let mut l = Layers::new(&n, 64, 64);
    let m = mask(&n, 0, "path").unwrap();
    let offsets = [
        (0, 1),
        (0, -1),
        (1, 0),
        (-1, 0),
        (1, 1),
        (1, -1),
        (-1, -1),
        (-1, 1),
    ];
    let mut expected = BTreeMap::new();
    for raw in 0..=255u16 {
        let (x, y) = ((raw % 16) * 4 + 2, (raw / 16) * 4 + 2);
        l.mask_mut(m)[cell_index(64, x, y)] = 1;
        for (i, (dx, dy)) in offsets.into_iter().enumerate() {
            if raw & (1 << i) != 0 {
                l.mask_mut(m)[cell_index(
                    64,
                    x.checked_add_signed(dx).unwrap(),
                    y.checked_add_signed(dy).unwrap(),
                )] = 1;
            }
        }
        // Independently remove unsupported corner bits from the raw neighborhood.
        let mut want = raw;
        for (corner, required) in [(16, 5), (32, 6), (64, 10), (128, 9)] {
            if raw & required != required {
                want &= !corner;
            }
        }
        expected.insert((x, y), want);
    }
    assert_eq!(expected.values().collect::<BTreeSet<_>>().len(), 47);
    run(&steps(&r)[0], &n, &mut l);
    assert_eq!(
        l.objects().len(),
        l.mask(m).iter().filter(|&&v| v != 0).count()
    );
    for p in l.objects() {
        if let Some(want) = expected.remove(&(p.x, p.y)) {
            assert_eq!(p.vars[0].1, Value::Text(format!("v-{want}")));
            assert_eq!(p.vars.len(), 1 + usize::from(want == 0));
            if want == 0 {
                assert_eq!(
                    p.vars[1],
                    (
                        n.palette_id("light").unwrap(),
                        Value::Light {
                            range: 2.,
                            power: 0.7,
                            color: "#abc".into()
                        }
                    )
                );
            }
        }
    }
    assert!(expected.is_empty());
}

#[test]
fn edge_sides_borders_tags_and_rule_order() {
    let (r, n) = small(
        r#"{"stage":"decorate","level":"s","kind":"edge","from":["hole"],"against":"land",
        "sides":["n","w","e","s"],"object":"cliff","state":"edge-{side}"},
        {"stage":"decorate","level":"s","kind":"tag","from":"tint","objects":{"blue":"pool"},"state":"pool-{tint}"}"#,
    );
    let mut l = Layers::new(&n, 3, 3);
    l.kinds_mut(0)[0] = 1;
    l.kinds_mut(0)[4] = 1;
    l.tag_mut(tag(&n, 0, "tint").unwrap())[0] = 1;
    for b in steps(&r) {
        run(b, &n, &mut l);
    }
    let rows: Vec<_> = l
        .objects()
        .iter()
        .map(|p| (p.x, p.y, &p.vars[0].1))
        .collect();
    let expected = [
        (1, 1, "edge-n"),
        (1, 1, "edge-e"),
        (1, 1, "pool-blue"),
        (2, 2, "edge-n"),
        (2, 2, "edge-w"),
        (2, 2, "edge-e"),
        (2, 2, "edge-s"),
    ];
    assert_eq!(rows.len(), expected.len());
    for ((x, y, state), (ex, ey, es)) in rows.into_iter().zip(expected) {
        assert_eq!((x, y, state), (ex, ey, &Value::Text(es.into())));
    }
}

#[test]
fn pads_reserve_whole_boxes_and_report_misses() {
    let (r, mut n) = small(
        r#"{"stage":"landmarks","pads":[
        {"name":"a","prefab":"hut","level":"s","at":"points","reserve":[3,3]},
        {"name":"b","prefab":"hut","level":"s","region":{"x":[2,13],"y":[2,2]},"require":"kind == ground","spacing":5,"reserve":[3,3]},
        {"name":"blocked","prefab":"hut","level":"s","at":"points","reserve":[3,3]}]},
        {"stage":"scatter","level":"s","where":"not reserved","order":"scan","tables":[{"kinds":["ground"],"rows":[{"below":1,"place":"fern"}]}]}"#,
    );
    register_counters(&r, &mut n).unwrap();
    let mut l = Layers::new(&n, 13, 3);
    let m = mask(&n, 0, "reserved").unwrap();
    l.mask_mut(m)[0] = 1;
    l.sites_mut(0)
        .extend([site(1, 4, 2), site(0, 1, 2), site(0, 2, 2), site(0, 4, 2)]);
    for b in steps(&r) {
        run(b, &n, &mut l);
    }
    assert_eq!(
        l.pads()
            .iter()
            .map(|(k, s)| (&n.palette[*k as usize], s.x))
            .collect::<Vec<_>>(),
        vec![(&"a".to_owned(), 4), (&"b".to_owned(), 9)]
    );
    assert_eq!(l.counter(n.counter("landmarks_missed").unwrap()), 1);
    assert_eq!(l.mask(m).iter().filter(|&&v| v != 0).count(), 19);
    assert_eq!(l.objects().len(), 20);
    for p in l.objects() {
        assert_eq!(l.mask(m)[cell_index(13, p.x, p.y)], 0);
    }
}

#[test]
fn place_connector_alias_direction_and_object_offsets() {
    let (r, n) = small(
        r#"{"stage":"place","at":"points","connector":"ladder"},
        {"stage":"place","at":"points","object":"lamp","level":"s","offsets":[[-1,0],[1,0]]}"#,
    );
    let mut l = Layers::new(&n, 4, 2);
    l.sites_mut(0).extend([site(1, 4, 2), site(0, 1, 1)]);
    for b in steps(&r) {
        run(b, &n, &mut l);
    }
    assert_eq!(l.connectors().len(), 2);
    for (p, s) in l.connectors().iter().zip([site(0, 1, 1), site(1, 4, 2)]) {
        assert_eq!(
            (p.name, p.level, p.x, p.y),
            (n.palette_id("rungs").unwrap(), s.level, s.x, s.y)
        );
        assert_eq!(p.vars, vec![(n.palette_id("dir").unwrap(), Value::Num(1.))]);
    }
    assert_eq!(
        l.objects()
            .iter()
            .map(|p| (p.level, p.x, p.y))
            .collect::<Vec<_>>(),
        [(0, 2, 1), (0, 3, 2)]
    );
}

#[test]
fn cancelled_pad_leaves_the_input_intact() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct CancelAfter(AtomicUsize);
    impl GenCx for CancelAfter {
        fn seed(&self) -> u64 {
            0
        }
        fn set_progress(&self, _: u8) {}
        fn cancelled(&self) -> bool {
            self.0.fetch_add(1, Ordering::Relaxed) >= 6
        }
        fn par_for(
            &self,
            n: usize,
            chunk: usize,
            f: &(dyn Fn(usize, std::ops::Range<usize>) + Sync),
        ) {
            NoCx(0).par_for(n, chunk, f)
        }
    }
    let (r, n) = small(
        r#"{"stage":"landmarks","pads":[{"name":"house","level":"s","at":"points","reserve":[3,3],"prefab":"hut"}]}"#,
    );
    let mut l = Layers::new(&n, 8, 7);
    l.sites_mut(0).push(site(0, 4, 4));
    l.mask_mut(mask(&n, 0, "reserved").unwrap())[0] = 1;
    let before = l.hash();
    let e = Env {
        names: &n,
        w: 8,
        h: 7,
        seed: 0,
        stream: 0,
        band: 0,
        params: &[],
    };
    let error = decode_stage(&steps(&r)[0], &n)
        .run(&mut l, &e, &CancelAfter(AtomicUsize::new(0)))
        .unwrap_err();
    assert!(error.contains("cancelled"));
    assert_eq!(before, l.hash());
}

#[test]
fn missing_pad_counter_reaches_the_recipe_report() {
    use crate::engine::recipe::{doc::Recipe, run::generate};
    let root = Node::json(
        r#"{"recipe":1,"name":"pads","sizes":{"min":1,"max":8},"levels":["s"],
        "kinds":{"s":["floor"]},"palette":{"s":{"floor":{"turf":"floor"}}},
        "stages":[{"stage":"landmarks","pads":[
        {"name":"hut","prefab":"hut_kit","level":"s","reserve":[1,1]},
        {"name":"camp","prefab":"camp_kit","level":"s","reserve":[3,3]}]}]}"#,
    )
    .unwrap();
    let mut recipe = Recipe::decode(&root).unwrap();
    register_counters(&root, &mut recipe.names).unwrap();
    register_counters(&root, &mut recipe.names).unwrap();
    let output = generate(&recipe, 1, 1, 0, &NoCx(10)).unwrap();
    assert_eq!(output.layers.pads().len(), 1);
    assert_eq!(output.report.json()["counters"]["landmarks_missed"], 1);
    assert_eq!(recipe.names.counters.len(), 1);
}

#[test]
fn fauna_grid_chance_cap_and_default() {
    let body = r#"{"stage":"fauna","level":"s","where":"x >= 3","step":[2,2],"chance":CHANCE,"cap":3,
        "tables":[{"kinds":["ground"],"default":"moth","rows":[{"below":"if(y==1,1,0)","mob":"beetle"}]}]}"#;
    for chance in ["0", "1"] {
        let (r, n) = small(&body.replace("CHANCE", chance));
        let mut l = Layers::new(&n, 5, 5);
        run(&steps(&r)[0], &n, &mut l);
        let rows: Vec<_> = l
            .mobs()
            .iter()
            .map(|p| (p.x, p.y, n.palette[p.name as usize].as_str()))
            .collect();
        if chance == "1" {
            assert_eq!(rows, [(3, 1, "beetle"), (5, 1, "beetle"), (3, 3, "moth")]);
        } else {
            assert!(rows.is_empty());
        }
    }
}

// Same 56-stage source document as WP-81. Keep stage positions when exercising
// its population tail, since position selects the random stream.
struct Example {
    names: Names,
    stages: Vec<(usize, String, Box<dyn Stage>)>,
    root: Node,
}
impl Example {
    fn new() -> Self {
        let (root, names) = fixture(include_str!("mycelial_abyss.recipe.json"));
        let all = steps(&root);
        let first = all
            .iter()
            .position(|s| s.named("stage") == Ok("landmarks"))
            .unwrap();
        let stages: Vec<_> = all
            .iter()
            .enumerate()
            .skip(first)
            .map(|(i, b)| {
                (
                    i,
                    b.named("stage").unwrap().to_owned(),
                    decode_stage(b, &names),
                )
            })
            .collect();
        assert_eq!((first, stages.len()), (36, 20));
        Self {
            names,
            stages,
            root,
        }
    }
    fn terrain(&self, side: u16) -> Layers {
        let n = &self.names;
        let mut l = Layers::new(n, side, side);
        for (level, tiles) in [
            &["moss", "amber", "loam", "stone", "open", "water"][..],
            &["lichen", "humus", "crystal", "open", "bridge_open"][..],
            &["carpet", "basalt", "basalt", "wall"][..],
        ]
        .into_iter()
        .enumerate()
        {
            let level = level as Level;
            let kinds: Vec<_> = tiles.iter().map(|s| n.kind(level, s).unwrap()).collect();
            let wf = tag(n, level, "wf").unwrap();
            let mode = tag(n, level, "wf_mode").unwrap();
            let reserved = mask(n, level, "reserved").unwrap();
            for y in 1..=side {
                for x in 1..=side {
                    let i = cell_index(side, x, y);
                    l.kinds_mut(level)[i] =
                        kinds[(usize::from(x / 13) + usize::from(y / 17)) % kinds.len()];
                    if (x % 37) == 0 && y % 11 < 4 {
                        l.tag_mut(wf)[i] = 1 + ((y / 11) % 5) as u8;
                        l.tag_mut(mode)[i] = ((y + u16::from(level)) % 4) as u8;
                        l.mask_mut(reserved)[i] = 1;
                    }
                }
            }
        }
        let vein = mask(n, 2, "vein").unwrap();
        let reserved = mask(n, 2, "reserved").unwrap();
        for y in 2..side {
            for x in 2..side {
                if x % 47 == 3 || y % 31 == 3 {
                    let i = cell_index(side, x, y);
                    l.mask_mut(vein)[i] = 1;
                    l.mask_mut(reserved)[i] = 1;
                }
            }
        }
        for (name, level, x, y) in [
            ("sanctum", 2, side / 2, (side / 2 / 31) * 31 + 15),
            ("tap_roots", 2, 29, 20),
            ("tap_roots", 2, 21, 18),
            ("ramps_ct", 1, 30, 15),
            ("ramps_ct", 1, 21, 15),
            ("ramps_ta", 2, 22, 21),
            ("cushions", 1, 42, 36),
            ("updrafts_abyss", 2, 25, 25),
            ("updrafts_abyss", 2, 35, 35),
            ("updrafts_terraces", 1, 16, 32),
        ] {
            l.sites_mut(n.site(name).unwrap()).push(site(level, x, y));
            if name != "sanctum" {
                let reserved = mask(n, level, "reserved").unwrap();
                l.mask_mut(reserved)[cell_index(side, x, y)] = 1;
            }
        }
        l
    }
    fn run(&self, l: &mut Layers, seed: u64, cx: &dyn GenCx) -> Vec<Duration> {
        let (w, h) = l.size();
        let band = (seed % 3) as u8;
        let params: Vec<_> = self
            .names
            .defaults
            .iter()
            .map(|v| v[usize::from(band)])
            .collect();
        self.stages
            .iter()
            .map(|(pos, _, stage)| {
                let env = Env {
                    names: &self.names,
                    w,
                    h,
                    band,
                    seed,
                    stream: random::stream(seed, 1000 + *pos as u64),
                    params: &params,
                };
                let now = Instant::now();
                stage.run(l, &env, cx).unwrap();
                now.elapsed()
            })
            .collect()
    }
    fn check_counts(&self, l: &Layers, print: bool) {
        let n = &self.names;
        for rows in [l.objects(), l.connectors(), l.mobs()] {
            assert!(
                rows.windows(2)
                    .all(|p| (p[0].level, p[0].y, p[0].x) <= (p[1].level, p[1].y, p[1].x))
            );
        }
        assert_eq!(l.pads().len(), 6);
        assert!(
            l.pads()
                .windows(2)
                .all(|p| (p[0].1.level, p[0].1.y, p[0].1.x) <= (p[1].1.level, p[1].1.y, p[1].1.x))
        );
        for level in 0..3 {
            let count = |rows: &[Placed]| rows.iter().filter(|p| p.level == level).count();
            let (objects, connectors, mobs) =
                (count(l.objects()), count(l.connectors()), count(l.mobs()));
            let list = &steps(&self.root);
            let stage = |kind| {
                list.iter()
                    .find(|s| {
                        s.named("stage") == Ok(kind)
                            && s.named("level") == Ok(&n.levels[level as usize])
                    })
                    .unwrap()
            };
            let fauna_cap = stage("fauna")
                .req("cap")
                .unwrap()
                .integer(u32::MAX)
                .unwrap() as usize;
            assert_eq!(mobs, fauna_cap);
            assert_eq!(connectors, [0, 4, 3][level as usize]);
            assert!(objects > 0);
            if print {
                println!(
                    "{} objects={objects} connectors={connectors} mobs={mobs}/{fauna_cap}",
                    n.levels[level as usize]
                );
            }
            let scatter = stage("scatter");
            for (group, def) in scatter.req("groups").unwrap().entries().unwrap() {
                let cap = def.req("cap").unwrap().integer(u32::MAX).unwrap() as usize;
                let members: BTreeSet<_> = scatter
                    .req("tables")
                    .unwrap()
                    .list()
                    .unwrap()
                    .iter()
                    .flat_map(|t| t.req("rows").unwrap().list().unwrap())
                    .filter(|r| r.named("group") == Ok(group.as_str()))
                    .map(|r| n.palette_id(r.named("place").unwrap()).unwrap())
                    .collect();
                let used = l
                    .objects()
                    .iter()
                    .filter(|p| p.level == level && members.contains(&p.name))
                    .count();
                assert!(
                    used <= cap,
                    "{} {group}: {used} > {cap}",
                    n.levels[level as usize]
                );
                if print {
                    println!("  {group} {used}/{cap}");
                }
            }
        }
    }
}

// Execute on the production worker pool, including its normal par_for path.
fn eight_workers(test: impl FnOnce(&dyn GenCx) + Send + 'static) {
    let pool = JobSystem::new(8);
    let (tx, rx) = std::sync::mpsc::channel();
    pool.submit(
        0,
        JobSpec {
            system: "recipe-population-test",
            seed: 0,
            deadline_tick: None,
            latency_ticks: None,
            bytes_hint: 0,
            run: Box::new(move |cx| {
                test(cx);
                tx.send(()).unwrap();
                Ok(Box::new(()))
            }),
        },
    )
    .unwrap();
    rx.recv().expect("population worker failed");
}

#[test]
fn mycelial_twenty_stages_twenty_seeds_serial_and_eight_workers() {
    eight_workers(|cx| {
        let example = Example::new();
        let input = example.terrain(123);
        let mut hashes = BTreeSet::new();
        for seed in 0..20 {
            let mut serial = input.clone();
            let mut parallel = input.clone();
            example.run(&mut serial, seed, &NoCx(seed));
            example.run(&mut parallel, seed, cx);
            assert_eq!(serial.hash(), parallel.hash(), "seed {seed}");
            assert_eq!(serial.objects(), parallel.objects());
            assert_eq!(serial.connectors(), parallel.connectors());
            assert_eq!(serial.mobs(), parallel.mobs());
            assert_eq!(serial.pads(), parallel.pads());
            example.check_counts(&parallel, false);
            hashes.insert(parallel.hash());
        }
        assert_eq!(hashes.len(), 20);
    });
}

#[test]
#[ignore = "standalone eight-worker timing run"]
fn population_single_runs() {
    eight_workers(|cx| {
        let example = Example::new();
        for side in [123, 255] {
            let mut l = example.terrain(side);
            let times = example.run(&mut l, 1042, cx);
            let mut by_kind = BTreeMap::<&str, Duration>::new();
            for ((_, kind, _), t) in example.stages.iter().zip(&times) {
                *by_kind.entry(kind).or_default() += *t;
            }
            println!(
                "side={side} seed=1042 hash={:016x} worker_ms={:.3}",
                l.hash(),
                times.iter().sum::<Duration>().as_secs_f64() * 1000.
            );
            for (kind, d) in by_kind {
                println!("  {kind} {:.3} ms", d.as_secs_f64() * 1000.);
            }
            example.check_counts(&l, true);
        }
    });
}
