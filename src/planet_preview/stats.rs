use super::options::Options;
use crate::engine::planet::preview::{Level, Scene};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(super) fn level_stats(
    level: &Level,
    scene: &Scene,
    options: &Options,
    seed: u64,
    depth: usize,
) -> Value {
    let mut turfs = BTreeMap::new();
    let mut ores = BTreeMap::new();
    let mut objects = BTreeMap::new();
    let mut cave = 0usize;
    let mut river = 0usize;
    for cell in &level.cells {
        *turfs.entry(&level.looks[cell.look].turf).or_insert(0usize) += 1;
        if let Some(ore) = cell.ore {
            *ores.entry(&level.ores[ore]).or_insert(0usize) += 1;
        }
        cave += usize::from(cell.cave);
        river += usize::from(cell.river);
    }
    for marker in &level.markers {
        *objects.entry(marker.kind).or_insert(0usize) += 1;
    }
    let sites = |sites: &[crate::engine::planet::preview::Site]| {
        sites
            .iter()
            .map(|s| json!({"name":s.name,"x":s.x,"y":s.y,"width":s.width,"height":s.height}))
            .collect::<Vec<_>>()
    };
    json!({
        "worker_hash":format!("{:016x}",scene.worker_hash),
        "planet": options.planet, "seed":seed, "band":options.band_name(), "depth":depth,
        "width":level.width,"height":level.height,"pixels_per_tile":options.scale,
        "coordinates":"zero-based from southwest; depth 1 is the surface",
        "turfs":turfs, "cave_tiles":cave, "cave_share":cave as f64 / level.cells.len() as f64,
        "river_tiles":river, "ore_walls":ores, "placements":objects,
        "spawners":level.markers.iter().filter(|m| m.kind == "spawner").map(|m| json!({"type":m.path,"x":m.x,"y":m.y})).collect::<Vec<_>>(),
        "ruins":sites(&level.ruins), "docks":sites(&level.docks),
        "links_to_next_depth":level.links.iter().map(|s| json!({"x":s.x,"y":s.y,"type":s.path})).collect::<Vec<_>>(),
        "generation_ms":scene.stage_ms,
    })
}
