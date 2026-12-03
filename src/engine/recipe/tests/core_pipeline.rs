use super::{
    doc::{Node, Recipe},
    preview::on_workers,
    run::generate,
    seam::{Layers, Placed, Site, Value},
};
use crate::engine::{
    jobs::{GenCx, NoCx},
    random,
};
use serde_json::{Value as Json, json};
use std::sync::Arc;
const FIXTURE: &str = include_str!("recipes/three_level.recipe.json");
fn small(stages: Json) -> Json {
    json!({
        "recipe":1,"name":"small","sizes":{"min":1,"max":255},
        "levels":["top","bottom"],"kinds":{"top":["dust","clay"],"bottom":["salt","silt"]},
        "layers":{"fields":["heat"],"masks":["land"],"sites":["camp"]},
        "palette":{"top":{"dust":{"turf":"dust"},"clay":{"turf":"clay"}},"bottom":{"salt":{"turf":"salt"},"silt":{"turf":"silt"}}},
        "stages":stages
    })
}
fn decode(j: &Json) -> Result<Recipe, String> {
    Recipe::decode(&Node::json(&j.to_string())?)
}

#[test]
fn input_rejects_bad_dimensions_ranges_and_missing_names() {
    use super::{input::Inputs, run::generate_with_inputs};
    let recipe = decode(&small(json!([
        {"stage":"input","level":"top","grid":"kind","sites":["camp"]}
    ])))
    .unwrap();
    for (payload, expected) in [
        (json!({}), "missing input level 'top'"),
        (
            json!({"top":{"sites":{"camp":[]}}}),
            "missing input grid 'top.kind'",
        ),
        (json!({"top":{"kind":[0,1]}}), "expected 4 cells, got 2"),
        (json!({"top":{"kind":[0,1,2,1]}}), "cell 3: 2 outside 0..1"),
        (
            json!({"top":{"kind":[0,1,0,1]}}),
            "missing input site list 'top.camp'",
        ),
        (
            json!({"top":{"kind":[0,1,0,1],"sites":{"camp":[5]}}}),
            "site index 5 outside 1..4",
        ),
        (json!({"top":{"extra":[0]}}), "undeclared grid 'extra'"),
        (
            json!({"top":{"sites":{"typo":[]}}}),
            "undeclared site list 'typo'",
        ),
    ] {
        let supplied = Inputs::from_file_node(&Node::json(&payload.to_string()).unwrap()).unwrap();
        let err = generate_with_inputs(&recipe, 2, 2, 0, &supplied, &NoCx(1)).unwrap_err();
        assert!(err.message.contains(expected), "{}", err.message);
    }
}

#[test]
fn input_kinds_and_points_feed_paint_checks_and_population_on_one_and_eight_workers() {
    use super::{input::Inputs, preview::with_inputs};
    let recipe = Arc::new(decode(&small(json!([
        {"stage":"input","level":"top","grid":"kind","sites":["camp"]},
        {"stage":"input","level":"bottom","grid":"land"},
        {"stage":"paint","level":"bottom","rules":[{"when":"top.kind == clay and land","set":"silt"}]},
        {"stage":"check","name":"camps","count":"camp","min":2,"max":2,"on_fail":"fail"},
        {"stage":"scatter","level":"bottom","where":1,"order":"scan","groups":{"flora":{"cap":8}},
         "tables":[{"kinds":["silt"],"rows":[{"below":1,"place":"plant","group":"flora"}]}]}
    ]))).unwrap());
    let payload = Node::json(
        r#"{
        "top":{"kind":[0,1,1,1,1,0],"sites":{"camp":[6,1]}},
        "bottom":{"land":[1,0,1,1,0,0]}
    }"#,
    )
    .unwrap();
    let mut hashes = vec![];
    for workers in [1, 8] {
        let inputs = Inputs::from_file_node(&payload).unwrap();
        let out = with_inputs(recipe.clone(), 3, 2, 0, 1042, workers, inputs)
            .unwrap()
            .unwrap();
        assert_eq!(out.layers.kinds(0), &[0, 1, 1, 1, 1, 0]);
        assert_eq!(out.layers.kinds(1), &[0, 0, 1, 1, 0, 0]);
        let sites = out
            .layers
            .sites(0)
            .iter()
            .map(|s| (s.level, s.x, s.y))
            .collect::<Vec<_>>();
        assert_eq!(sites, [(0, 3, 2), (0, 1, 1)]);
        assert_eq!(out.layers.objects().len(), 2);
        assert!(out.report.checks[0].ok);
        hashes.push(out.hash);
    }
    assert_eq!(hashes[0], hashes[1]);
}

#[test]
fn diagnostics_include_the_stage_and_offending_key() {
    let paint = json!({"stage":"paint","level":"top","rules":[{"set":"clay"}]});
    let baseline = small(json!([paint]));
    let check = |doc: &Json, words: &[&str]| {
        let err = decode(doc).err().expect("invalid recipe accepted");
        for word in words {
            assert!(err.contains(word), "{err} (expected {word})");
        }
        println!("{err}");
    };
    let mut d = baseline.clone();
    d["stages"][0]["rules"][0]["colour"] = json!(3);
    check(&d, &["stage 1 (paint)", "rules[0]", "colour"]);
    let mut d = baseline.clone();
    d["stages"][0] = json!({"stage":"smooth","masks":["fog"],"passes":1,"on":3,"off":1});
    check(&d, &["stage 1 (smooth)", "masks", "unknown layer 'fog'"]);
    let mut d = baseline.clone();
    d["stages"][0]["rules"][0]["set"] = json!("salt");
    check(&d, &["stage 1 (paint)", "rules[0].set", "top", "salt"]);
    let mut d = baseline.clone();
    d["palette"]["top"].as_object_mut().unwrap().remove("clay");
    check(&d, &["stage 1 (paint)", "palette.top.clay", "missing"]);
    let types = ["dust", "salt", "silt"].map(String::from);
    let err = Recipe::decode_with(
        &Node::json(&baseline.to_string()).unwrap(),
        Some(&types),
        &[],
    )
    .err()
    .unwrap();
    assert!(
        err.contains("stage 1 (paint)") && err.contains("missing game palette entry 'clay'"),
        "{err}"
    );
    let mut d = baseline;
    d["stages"][0]["when"] = json!("x == 0");
    check(&d, &["stage 1 (paint)", "when"]);
}
#[test]
fn ordered_fields_read_neighbors_from_the_snapshot() {
    let j = small(json!([
        {"stage":"fields","set":[["heat","x"]]},
        {"stage":"fields","set":[["heat","heat + 3"],["land","heat == 5 and heat[-1,0] == 1"]]},
        {"stage":"paint","level":"top","rules":[{"when":"land","set":"clay"}]},
        {"stage":"paint","level":"top","rules":[{"when":"kind[-1,0] == clay","set":"clay"}]},
        {"stage":"point","when":"band == 2","level":"bottom","out":"camp","count":1,"x":[1,1],"y":[1,1]}
    ]));
    let out = generate(&decode(&j).unwrap(), 6, 2, 0, &NoCx(41)).unwrap();
    assert_eq!(out.layers.kinds(0), &[0, 1, 1, 0, 0, 0, 0, 1, 1, 0, 0, 0]);
    assert!(out.report.stages[4].skipped);
    assert_eq!(out.report.sites["camp"], 0);
}
#[test]
fn smoothing_checks_and_bounded_retries() {
    let mut j = small(json!([
        {"stage":"fields","set":[["land","x==3 and y==3"]]},
        {"stage":"smooth","masks":["land"],"grow":1},
        {"stage":"check","name":"cross","level":"top","some":"land","min":5,"on_fail":"fail"},
        {"stage":"smooth","masks":["land"],"shrink":1},
        {"stage":"point","level":"top","out":"camp","count":1,"x":[2,2],"y":[3,3]}
    ]));
    j["checks"] = json!({"retries":2,"list":[
        {"name":"centre","level":"top","some":"land","min":1,"on_fail":"fail"},
        {"name":"report only","count":"camp","min":2},
        {"name":"seed changed","level":"top","some":"seed != 41","on_fail":"retry"}
    ]});
    let r = decode(&j).unwrap();
    let o = generate(&r, 5, 5, 0, &NoCx(41)).unwrap();
    assert_eq!(o.report.attempt, 1);
    assert_eq!(o.report.checks.len(), 8);
    assert_eq!(o.report.checks[0].value, 5);
    assert_eq!(o.report.checks[1].value, 1);
    assert!(!o.report.checks[2].ok);
    assert!(!o.report.checks[3].ok);
    assert!(o.report.checks[7].ok);
    assert_eq!(o.report.sites["camp"], 1);
    let next = generate(&r, 5, 5, 0, &NoCx(random::stream(41, 1))).unwrap();
    assert_eq!(next.hash, o.hash);
    j["checks"]["list"][2]["some"] = json!("0");
    let err = generate(&decode(&j).unwrap(), 5, 5, 0, &NoCx(41)).unwrap_err();
    assert_eq!(err.report.attempt, 2);
    assert_eq!(err.report.checks.len(), 12);
    assert!(err.message.contains("seed changed"));
    j["stages"][2]["min"] = json!(6);
    let err = generate(&decode(&j).unwrap(), 5, 5, 0, &NoCx(41)).unwrap_err();
    assert_eq!(err.report.attempt, 0);
    assert_eq!(err.report.stages.len(), 3);
    assert_eq!(err.report.sites["camp"], 0);
}
#[test]
fn fixed_order_hash_includes_all_plans_and_attributes() {
    let d = decode(&small(json!([]))).unwrap();
    let mut l = Layers::new(&d.names, 2, 2);
    let site = Site {
        level: 1,
        x: 1,
        y: 2,
        attrs: [0.; 4],
    };
    let mut hashes = vec![l.hash()];
    l.sites_mut(0).push(site);
    hashes.push(l.hash());
    l.sites_mut(0)[0].attrs[3] = 1.;
    hashes.push(l.hash());
    let p = Placed {
        level: 1,
        x: 1,
        y: 2,
        name: 3,
        vars: vec![
            (1, Value::Text("a".into())),
            (2, Value::Num(4.)),
            (
                3,
                Value::Light {
                    range: 2.,
                    power: 1.,
                    color: "#abcdef".into(),
                },
            ),
        ],
    };
    l.objects_mut().push(p.clone());
    hashes.push(l.hash());
    l.connectors_mut().push(p.clone());
    hashes.push(l.hash());
    l.mobs_mut().push(p);
    hashes.push(l.hash());
    l.pads_mut().push((1, site));
    hashes.push(l.hash());
    let n = hashes.len();
    hashes.sort_unstable();
    hashes.dedup();
    assert_eq!(n, hashes.len());
}
#[test]
fn three_level_matches_serial_on_real_job_workers() {
    let r = Arc::new(Recipe::decode(&Node::json(FIXTURE).unwrap()).unwrap());
    for size in [123, 255] {
        let serial = generate(&r, size, size, 0, &NoCx(1042)).unwrap();
        if size == 123 {
            assert_eq!(serial.hash, 0x3e8b23c6dcc105e3);
        }
        for level in 0..3 {
            for k in 0..3 {
                assert!(serial.layers.kinds(level).contains(&k));
            }
        }
        assert_eq!(serial.report.checks.len(), 1);
        assert!(serial.report.checks[0].ok);
        println!(
            "recipe size={size} NoCx hash={:016x} ms={:.3}",
            serial.hash, serial.report.gen_ms
        );
        for workers in [1, 4, 8] {
            let o = on_workers(r.clone(), size, size, 0, 1042, workers)
                .unwrap()
                .unwrap();
            println!(
                "recipe size={size} workers={workers} hash={:016x} ms={:.3}",
                o.hash, o.report.gen_ms
            );
            assert_eq!(o.hash, serial.hash);
            assert_eq!(o.report.sites["spring"], 1);
        }
    }
}
#[test]
fn generation_observes_cancellation_mid_stage() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Cancel(AtomicUsize);
    impl GenCx for Cancel {
        fn cancelled(&self) -> bool {
            self.0.fetch_add(1, Ordering::SeqCst) >= 5
        }
        fn set_progress(&self, _: u8) {}
        fn seed(&self) -> u64 {
            1
        }
        fn par_for(
            &self,
            n: usize,
            c: usize,
            body: &(dyn Fn(usize, std::ops::Range<usize>) + Sync),
        ) {
            NoCx(1).par_for(n, c, body);
        }
    }
    let j = small(json!([{"stage":"fields","set":[["heat","rand()"]]}]));
    let e = generate(
        &decode(&j).unwrap(),
        10,
        20,
        0,
        &Cancel(AtomicUsize::new(0)),
    )
    .unwrap_err();
    assert!(e.message.contains("cancelled"));
    assert_eq!(e.report.attempt, 0);
}

#[test]
fn reached_counts_game_parameters_and_report_only_checks() {
    let mut j = small(json!([
        {"stage":"point","level":"top","out":"camp","count":1,"x":[2,2],"y":[2,2]},
        {"stage":"fields","level":"top","set":[["reached","x == 2 and y == 2 and difficulty == 7"]]}
    ]));
    j["layers"]["masks"] = json!([{"name":"reached","level":"top"}]);
    j["checks"] = json!({"list":[{"name":"camp accessible","reached":"camp","on_fail":"fail"},
                               {"name":"clear edge","level":"top","none":"reached and edge == 0","on_fail":"fail"}]});
    let n = Node::json(&j.to_string()).unwrap();
    let r = Recipe::decode_with(&n, None, &[("difficulty".into(), 7.)]).unwrap();
    let o = generate(&r, 5, 5, 2, &NoCx(0)).unwrap();
    assert_eq!(o.report.checks[0].value, 1);
    assert_eq!(o.report.checks[1].value, 0);
    assert!(o.report.checks.iter().all(|c| c.ok));
}
#[test]
fn declaration_notes_duplicates_and_nested_unknown_keys() {
    let mut j = small(json!([]));
    j["layers"]["note"] = json!("documented");
    j["palette"]["top"]["note"] = json!("palette note");
    assert!(decode(&j).is_ok());
    let duplicate = j
        .to_string()
        .replace("\"recipe\":1", "\"recipe\":1,\"recipe\":1");
    assert!(
        Recipe::decode(&Node::json(&duplicate).unwrap())
            .err()
            .unwrap()
            .contains("duplicate key 'recipe'")
    );
    j["connectors"] = json!({"ramp":{"object":"stairs","on":"lower","moves":[{"from":[0,0,"lower"],"to":[0,1,"upper"],"typo":1}]}});
    let err = decode(&j).err().unwrap();
    assert!(
        err.contains("connectors.ramp") && err.contains("typo"),
        "{err}"
    );
}
