use super::*;
use crate::engine::jobs::NoCx;
use serde_json::{Value, json};

fn fixture(stages: Value) -> (Names, Vec<Node>) {
    let doc = json!({
        "levels":["top","bottom"],"kinds":{"top":["floor","wall","air","glass"],"bottom":["floor","wall","air","glass"]},
        "sets":{"ground":["top.floor","top.glass","bottom.floor","bottom.glass"]},
        "layers":{"sites":["p","q","r"],"masks":[{"name":"seen","level":"top"},{"name":"seen","level":"bottom"},"line"],
            "fields":["costs"],"tags":{"t":{"levels":["top"],"values":["off","on"]}}},
        "connectors":{"stair":{"object":"stair","on":"lower","moves":[{"from":[0,0,"lower"],"to":[0,1,"upper"],"both":true}]},
            "lift":{"object":"lift","on":"lower","moves":[{"from":[0,0,"lower"],"to":["adjacent","upper"]}]},
            "net":{"object":"net","on":"lower","catches_fall":true}},
        "stages":stages
    });
    let root = Node::json(&doc.to_string()).unwrap();
    (
        Names::from_doc(&root).unwrap(),
        root.get("stages").unwrap().list().unwrap().to_vec(),
    )
}
fn run(n: &Names, b: &Node, l: &mut Layers, stream: u64) -> Result<(), String> {
    let (w, h) = l.size();
    let e = Env {
        names: n,
        w,
        h,
        band: 0,
        seed: 100,
        stream,
        params: &[],
    };
    decode(b.named("stage")?, b, n)
        .unwrap()?
        .run(l, &e, &NoCx(100))
}
fn point(level: u8, x: u16, y: u16) -> Site {
    Site {
        level,
        x,
        y,
        attrs: [0.; 4],
    }
}
#[test]
fn sites_spacing_append_attrs_and_order() {
    let (n, b) = fixture(json!([
        {"stage":"sites","level":"top","out":"p","region":{"x":[2,9],"y":[2,2],"step":[2,1]},"select":"best","max":3,
        "require":"x > 1","score":"1","with":[["v","x * 3"]],"attrs":[["value","v"]],"spacing":{"self":[5,2],"lists":{"q":2}}},
        {"stage":"sites","level":"top","out":"p","append":true,"select":"scan","max":2,"require":"y == 1","spacing":{"self":1}}
    ]));
    let mut l = Layers::new(&n, 9, 3);
    l.sites_mut(1).push(point(0, 4, 2));
    run(&n, &b[0], &mut l, 10).unwrap();
    assert_eq!(
        l.sites(0)
            .iter()
            .map(|s| (s.x, s.attrs[0]))
            .collect::<Vec<_>>(),
        [(2, 6.), (8, 24.), (6, 18.)]
    );
    run(&n, &b[1], &mut l, 10).unwrap();
    assert_eq!(&l.sites(0)[3..], &[point(0, 1, 1), point(0, 2, 1)]);
}
#[test]
fn sites_score_and_shuffle() {
    let (n, b) = fixture(json!([
        {"stage":"sites","level":"top","out":"p","select":"best","require":"1","score":"x","max":2},
        {"stage":"sites","level":"top","out":"p","select":"shuffled","require":"1","tries":4,"max":10}]));
    let mut l = Layers::new(&n, 9, 9);
    run(&n, &b[0], &mut l, 1).unwrap();
    assert_eq!(l.sites(0), [point(0, 9, 1), point(0, 9, 2)]);
    run(&n, &b[1], &mut l, 7).unwrap();
    let first = l.sites(0).to_vec();
    assert_eq!(first.len(), 4);
    run(&n, &b[1], &mut l, 7).unwrap();
    assert_eq!(l.sites(0), first);
    run(&n, &b[1], &mut l, 8).unwrap();
    assert_ne!(l.sites(0), first);
}
#[test]
fn feature_snapshot_order_bounds_and_nested_steps() {
    let (n, b) = fixture(
        json!([{"stage":"feature","for":"p","attrs":["extent"],"let":[["dxmax","extent + 1"]],"steps":[
            {"paint":{"level":"top","box":[-3,0,"dxmax",0],"margin":1,"with":[["west","kind[-1,0] == wall"]],"rules":[{"when":"west","set":"wall"},{"when":"dx == 0","set":"glass"}]}},
            {"tag":{"level":"top","box":[0,0,1,0],"clamp":{"x":[2,4]},"set":{"t":"if(kind == wall, on, off)"}}},
            {"mask":{"mask":"line","box":[0,0,0,0],"set":"t == on"}},
            {"group":{"when":"line","steps":[{"count":"painted"},{"site":{"list":"q","level":"bottom","at":[1,0],"when":"1"}}]}}
        ]}]),
    );
    let mut l = Layers::new(&n, 7, 3);
    l.kinds_mut(0)[7] = 1;
    let mut p = point(0, 2, 2);
    p.attrs[0] = 3.;
    l.sites_mut(0).push(p);
    // The first site paints x=2 from x=1. The second sees that write at x=2.
    l.sites_mut(0).push(point(0, 3, 2));
    run(&n, &b[0], &mut l, 9).unwrap();
    assert_eq!(&l.kinds(0)[7..14], &[1, 1, 1, 0, 0, 0, 0]);
    assert_eq!(l.counter(0), 2);
    assert_eq!(l.sites(1), [point(1, 3, 2), point(1, 4, 2)]);
}
fn network(no_square: bool) -> Value {
    json!({"stage":"network","out":"line","level":"top","nodes":["p","q"],"order":"nearest_tree",
        "passable":"kind != wall","cost":"1 + costs","cheap_on_out":0.25,"no_2x2":no_square})
}
#[test]
fn network_cost_ties_joins_and_impossible_square() {
    let (n, b) = fixture(json!([network(true), network(false)]));
    let mut l = Layers::new(&n, 5, 3);
    l.sites_mut(0).push(point(0, 1, 2));
    l.sites_mut(1).push(point(0, 5, 2));
    l.field_mut(0)[6..9].fill(20.);
    run(&n, &b[0], &mut l, 1).unwrap();
    assert_eq!(
        l.mask(mask(&n, None, "line").unwrap()),
        [1, 1, 1, 1, 1, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0]
    );
    let mut l = Layers::new(&n, 2, 2);
    for (x, y) in [(1, 1), (1, 2), (2, 1), (2, 2)] {
        l.sites_mut(0).push(point(0, x, y));
    }
    assert!(run(&n, &b[0], &mut l, 1).unwrap_err().contains("no path"));
    run(&n, &b[1], &mut l, 1).unwrap();
    assert_eq!(l.mask(mask(&n, None, "line").unwrap()), [1; 4]);
}
fn reach(start: Value, falls: &str, connectors: Value) -> Value {
    json!({"stage":"reach","start":start,"walk":{"top":"ground","bottom":"ground"},"open":{"top":["air"],"bottom":["air"]},
        "falls":falls,"connectors":connectors,"out":"seen","require":[]})
}
#[test]
fn reach_falls_only_into_open_air_with_a_valid_landing() {
    let start = json!({"level":"top","x":1,"y":1});
    let (n, b) = fixture(json!([
        reach(start.clone(), "any", json!({})),
        reach(start.clone(), "caught_only", json!({"net":["p"]})),
        reach(start, "none", json!({"net":["p"]}))
    ]));
    let mut l = Layers::new(&n, 3, 1);
    l.kinds_mut(0).copy_from_slice(&[0, 2, 3]);
    let lower = mask(&n, Some(1), "seen").unwrap();
    run(&n, &b[0], &mut l, 1).unwrap();
    assert_eq!(l.mask(lower), [1; 3]);
    run(&n, &b[1], &mut l, 1).unwrap();
    assert_eq!(l.mask(lower), [0; 3]);
    l.sites_mut(0).push(point(1, 2, 1));
    run(&n, &b[1], &mut l, 1).unwrap();
    assert_eq!(l.mask(lower), [1; 3]);
    run(&n, &b[2], &mut l, 1).unwrap();
    assert_eq!(l.mask(lower), [0; 3]);
    l.kinds_mut(0)[1] = 3;
    run(&n, &b[0], &mut l, 1).unwrap();
    assert_eq!(l.mask(lower), [0; 3]);
}
#[test]
fn reach_connector_offsets_reverse_and_adjacent_direction() {
    let from_bottom = json!({"level":"bottom","x":2,"y":2});
    let from_top = json!({"level":"top","x":2,"y":3});
    let (n, b) = fixture(json!([
        reach(from_bottom.clone(), "none", json!({"stair":["p"]})),
        reach(from_top.clone(), "none", json!({"stair":["p"]})),
        reach(from_bottom, "none", json!({"lift":["p"]})),
        reach(from_top, "none", json!({"lift":["p"]}))
    ]));
    let mut l = Layers::new(&n, 3, 3);
    l.sites_mut(0).push(point(1, 2, 2));
    l.kinds_mut(0).copy_from_slice(&[1, 0, 1, 0, 1, 0, 1, 0, 1]);
    let top = mask(&n, Some(0), "seen").unwrap();
    let bottom = mask(&n, Some(1), "seen").unwrap();
    run(&n, &b[0], &mut l, 1).unwrap();
    assert_eq!(l.mask(top), [0, 0, 0, 0, 0, 0, 0, 1, 0]);
    run(&n, &b[1], &mut l, 1).unwrap();
    assert_eq!(l.mask(bottom), [1; 9]);
    run(&n, &b[2], &mut l, 1).unwrap();
    assert_eq!(l.mask(top), [0, 1, 0, 1, 0, 1, 0, 1, 0]);
    run(&n, &b[3], &mut l, 1).unwrap();
    assert_eq!(l.mask(bottom), [0; 9]);
}
#[test]
fn reach_corridor_width_and_cheapest_then_reflood() {
    let mut r = reach(json!({"level":"bottom","x":1,"y":3}), "none", json!({}));
    r["require"] = json!(["p"]);
    r["repair"] = json!({"mode":"corridor","level":"bottom","kind":"floor","width":3});
    let mut cheapest = r.clone();
    cheapest["repair"]["mode"] = json!("cheapest");
    cheapest["repair"]["width"] = json!(1);
    let (n, b) = fixture(json!([r, cheapest]));
    let mut l = Layers::new(&n, 7, 5);
    l.sites_mut(0).push(point(1, 7, 3));
    l.kinds_mut(1).fill(1);
    l.kinds_mut(1)[14] = 0;
    l.kinds_mut(1)[20] = 0;
    let mut thin = l.clone();
    run(&n, &b[0], &mut l, 1).unwrap();
    assert_eq!(&l.kinds(1)[7..28], &[0; 21]);
    assert_eq!(&l.kinds(1)[..7], &[1; 7]);
    thin.kinds_mut(1)[7..14].fill(0);
    thin.kinds_mut(1)[7] = 1;
    run(&n, &b[1], &mut thin, 1).unwrap();
    assert_eq!(thin.kinds(1).iter().filter(|&&v| v == 0).count(), 9);
    assert_eq!(thin.mask(mask(&n, Some(1), "seen").unwrap())[20], 1);
}

#[test]
fn network_reuses_weighted_trunk_without_leaving_gaps() {
    let mut expensive = network(true);
    expensive.as_object_mut().unwrap().remove("cheap_on_out");
    expensive["cost"] = json!("if(y == 1, 1.2, 1)");
    let mut cheap = expensive.clone();
    cheap["cheap_on_out"] = json!(0.1);
    let (n, b) = fixture(json!([expensive, cheap]));
    let mut l = Layers::new(&n, 5, 6);
    l.kinds_mut(0)[6] = 1;
    l.sites_mut(0)
        .extend([point(0, 1, 1), point(0, 5, 1), point(0, 3, 6)]);
    let out = mask(&n, None, "line").unwrap();
    run(&n, &b[0], &mut l, 1).unwrap();
    assert_eq!(&l.mask(out)[5..8], &[1, 0, 0]);
    run(&n, &b[1], &mut l, 1).unwrap();
    assert_eq!(&l.mask(out)[5..8], &[0, 0, 1]);
}
#[test]
fn document_binds_named_attributes_and_palette_open_classes() {
    let root = Node::json(
        r#"{
        "palette":{"top":{"floor":{},"pit":{"vertical":"open"},"glass":{"vertical":"window"}}},
        "stages":[{"stage":"sites","out":"p","attrs":[["length","3"]]},
                  {"stage":"feature","for":"p"},{"stage":"reach","falls":"any"}]
    }"#,
    )
    .unwrap();
    let bound = declarations::SolverDeclarations::resolve(root).unwrap();
    let stages = bound.get("stages").unwrap().list().unwrap();
    assert_eq!(
        stages[1].get("attrs").unwrap(),
        &Node::json(r#"["length"]"#).unwrap()
    );
    assert_eq!(
        stages[2].get("open").unwrap(),
        &Node::json(r#"{"top":["pit"]}"#).unwrap()
    );
}
#[test]
fn feature_masks_and_tags_read_a_single_step_snapshot() {
    let (n, b) = fixture(json!([{"stage":"feature","for":"p","steps":[
        {"mask":{"mask":"line","box":[0,0,4,0],"set":"line or line[-1,0]"}},
        {"tag":{"level":"top","box":[0,0,4,0],"set":{"t":"if(t[-1,0] == on, on, off)"}}}
    ]}]));
    let mut l = Layers::new(&n, 5, 1);
    let id = mask(&n, None, "line").unwrap();
    l.mask_mut(id)[0] = 1;
    l.tag_mut(0)[0] = 1;
    l.sites_mut(0).push(point(0, 1, 1));
    run(&n, &b[0], &mut l, 7).unwrap();
    assert_eq!(l.mask(id), [1, 1, 0, 0, 0]);
    assert_eq!(l.tag(0), [0, 1, 0, 0, 0]);
}

#[test]
fn repair_routes_around_protected_tiles() {
    let mut r = reach(json!({"level":"top","x":1,"y":2}), "none", json!({}));
    r["repair"] = json!({"level":"top","mode":"cheapest","kind":"floor","width":1,"through":"kind == wall and y == 1"});
    r["require"] = json!(["p"]);
    let (n, b) = fixture(json!([r]));
    let mut l = Layers::new(&n, 5, 3);
    l.kinds_mut(0).fill(1);
    l.kinds_mut(0)[5] = 0;
    l.kinds_mut(0)[9] = 0;
    l.sites_mut(0).push(point(0, 5, 2));
    run(&n, &b[0], &mut l, 1).unwrap();
    assert_eq!(l.kinds(0), [0, 0, 0, 0, 0, 0, 1, 1, 1, 0, 1, 1, 1, 1, 1]);
}
#[test]
fn fall_passes_through_stacked_shafts() {
    let node=Node::json(r#"{"levels":["a","b","c"],"kinds":{"a":["land","hole"],"b":["land","hole"],"c":["land"]},
        "sets":{"land":["a.land","b.land","c.land"]},
        "layers":{"masks":[{"level":"a","name":"seen"},{"level":"b","name":"seen"},{"level":"c","name":"seen"}]}}"#).unwrap();
    let n = Names::from_doc(&node).unwrap();
    let mut l = Layers::new(&n, 2, 1);
    l.kinds_mut(0)[1] = 1;
    l.kinds_mut(1)[1] = 1;
    let b=Node::json(r#"{"stage":"reach","start":{"level":"a","x":1,"y":1},"walk":{"a":"land","b":"land","c":"land"},
        "falls":"any","open":{"a":["hole"],"b":["hole"]},"out":"seen","require":[]}"#).unwrap();
    run(&n, &b, &mut l, 1).unwrap();
    assert_eq!(l.mask(mask(&n, Some(1), "seen").unwrap()), [0, 0]);
    assert_eq!(l.mask(mask(&n, Some(2), "seen").unwrap()), [1, 1]);
}
