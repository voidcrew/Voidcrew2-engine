//! Exercise the authored document through the ordinary worker job and serial entry points.
use super::*;
use crate::engine::recipe::{doc::Recipe, preview};
use serde_json::{Value, json};
use std::{collections::VecDeque, fs, path::Path, sync::Arc};

fn cut() -> Value {
    let mut doc: Value = serde_json::from_str(include_str!(
        "../../tests/recipes/mycelial_abyss.recipe.json"
    ))
    .unwrap();
    let stages = doc["stages"].as_array_mut().unwrap();
    let finish = stages.iter().rposition(|s| s["stage"] == "reach").unwrap();
    stages.truncate(finish + 1);
    doc
}
fn geometry(l: &Layers, n: &Names) -> Value {
    let (w, h) = l.size();
    let list = |s| l.sites(n.site(s).unwrap());
    let vein = l.mask(mask(n, Some(2), "vein").unwrap());
    let root = list("vein_root")[0];
    let start = index(w, h, root.x.into(), root.y.into()).unwrap();
    let mut connected = vec![false; vein.len()];
    let mut queue = VecDeque::from([start]);
    connected[start] = vein[start] != 0;
    while let Some(i) = queue.pop_front() {
        for j in neighbors(w, h, i) {
            if vein[j] != 0 && !connected[j] {
                connected[j] = true;
                queue.push_back(j);
            }
        }
    }
    assert!(connected[start]);
    assert_eq!(
        connected.iter().filter(|v| **v).count(),
        vein.iter().filter(|&&v| v != 0).count()
    );
    let coords = |s| list(s).iter().map(|p| [p.x, p.y]).collect::<Vec<_>>();
    assert!(
        !list("tap_roots").is_empty(),
        "no tap roots on this fixture seed"
    );
    for s in list("tap_roots").iter().chain(list("shores")) {
        assert!(
            connected[index(w, h, s.x.into(), s.y.into()).unwrap()],
            "vein misses site at {},{}",
            s.x,
            s.y
        );
    }
    let kind = |level, name, x, y| {
        let i = index(w, h, x, y).unwrap();
        l.kinds(level)[i] == n.kind(level, name).unwrap()
    };
    let mut upper_pools = 0;
    let mut lower_pools = 0;
    for s in list("waterfalls") {
        let (x, y) = (i32::from(s.x), i32::from(s.y));
        let drop = if x < i32::from(w / 2) { 6 } else { -5 };
        for dx in 0..=1 {
            if kind(0, "open", x + dx, y - 2) && kind(1, "water", x + dx, y - 2) {
                upper_pools += 1;
            }
            if kind(1, "open", x + drop + dx, y - 6) && kind(2, "water", x + drop + dx, y - 6) {
                lower_pools += 1;
            }
        }
    }
    let points = vein
        .iter()
        .enumerate()
        .filter_map(|(i, &v)| (v != 0).then(|| xy(w, i)))
        .collect::<Vec<_>>();
    json!({"waterfalls":coords("waterfalls"),"upper_pool_columns":upper_pools,"lower_pool_columns":lower_pools,
        "vein_root":coords("vein_root"),"tap_roots":coords("tap_roots"),"shores":coords("shores"),"vein":points})
}
fn save(dir: &Path, name: &str, v: &Value) {
    fs::write(dir.join(name), serde_json::to_vec_pretty(v).unwrap()).unwrap();
}
#[test]
fn mycelial_twenty_seed_worker_parity() {
    let doc = cut();
    let node = Node::json(&doc.to_string()).unwrap();
    let declarations = declarations::SolverDeclarations::read(&node).unwrap();
    for stage in node.req("stages").unwrap().list().unwrap() {
        assert_eq!(
            declarations.bind(stage).unwrap(),
            *stage,
            "fixture declarations diverged"
        );
    }
    let recipe = Arc::new(Recipe::decode(&node).unwrap());
    let evidence = std::env::var_os("RUSTDREAM_SOLVER_EVIDENCE").map(std::path::PathBuf::from);
    if let Some(dir) = &evidence {
        fs::create_dir_all(dir).unwrap();
        save(dir, "cut.recipe.json", &doc);
    }
    for seed in 1..=20 {
        let serial = preview::on_workers(recipe.clone(), 123, 123, 0, seed, 0).unwrap();
        let pooled = preview::on_workers(recipe.clone(), 123, 123, 0, seed, 8).unwrap();
        let a = serial.unwrap_or_else(|e| panic!("seed {seed} serial: {e}"));
        let b = pooled.unwrap_or_else(|e| panic!("seed {seed} workers: {e}"));
        assert_eq!(a.hash, b.hash, "seed {seed}");
        assert_eq!(a.report.attempt, b.report.attempt);
        let g = geometry(&b.layers, &recipe.names);
        if let Some(dir) = &evidence {
            let mut report = b.report.json();
            report["seed"] = json!(seed);
            report["serial_hash"] = json!(format!("{:016x}", a.hash));
            report["worker_hash"] = json!(format!("{:016x}", b.hash));
            report["serial_ms"] = json!(a.report.gen_ms);
            save(dir, &format!("seed-{seed:02}.json"), &report);
            if seed <= 3 {
                save(dir, &format!("geometry-{seed:02}.json"), &g);
            }
        }
    }
    if let Some(dir) = &evidence {
        let out = preview::on_workers(recipe.clone(), 255, 255, 0, 1, 8)
            .unwrap()
            .unwrap();
        save(dir, "size-255.json", &out.report.json());
    }
}
