//! Compare an independent read of the live world's turf types against the exact grid sent to the artist.
use super::options::Options;
use crate::engine::planet::preview::Level;
use serde_json::{Value, json};
use std::collections::BTreeMap;

fn indices<'a>(record: &'a Value, count: usize) -> Result<Vec<&'a str>, String> {
    let palette = record["palette"]
        .as_array()
        .ok_or("missing truth palette")?;
    let runs = record["runs"].as_array().ok_or("missing truth runs")?;
    let mut cells = Vec::with_capacity(count);
    for pair in runs {
        let pair = pair
            .as_array()
            .filter(|p| p.len() == 2)
            .ok_or("invalid truth run")?;
        let n = pair[0]
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or("invalid run length")?;
        let path = pair[1]
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .and_then(|n| palette.get(n))
            .and_then(Value::as_str)
            .ok_or("invalid truth palette index")?;
        if n == 0 || n > count - cells.len() {
            return Err("truth runs exceed expected dimensions or contain a zero length".into());
        }
        cells.resize(cells.len() + n, path);
    }
    if cells.len() != count {
        return Err("incomplete truth grid".into());
    }
    Ok(cells)
}

fn rect_mask(rows: &Value, w: usize, h: usize) -> Result<Vec<bool>, String> {
    let mut mask = vec![false; w * h];
    for r in rows.as_array().ok_or("missing placed ruin rectangles")? {
        let get = |k: &str| {
            r[k].as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or("invalid ruin rectangle")
        };
        let (x, y, rw, rh) = (get("x")?, get("y")?, get("width")?, get("height")?);
        if x >= w || y >= h || rw == 0 || rh == 0 || rw > w - x || rh > h - y {
            return Err("placed ruin is outside the truth grid".into());
        }
        for row in y..y + rh {
            mask[row * w + x..row * w + x + rw].fill(true);
        }
    }
    Ok(mask)
}

pub(super) fn compare(
    record: &Value,
    level: &Level,
    options: &Options,
    area_types: &Value,
) -> Result<Value, String> {
    let planet = options.planet.as_deref().ok_or("missing planet")?;
    let (w, h) = (level.width as usize, level.height as usize);
    if record["planet"] != planet
        || record["seed"] != options.seed
        || record["band"] != options.band
        || record["width"] != w
        || record["height"] != h
        || record["depth"] != 1
    {
        return Err(
            "truth planet, seed, zone band, dimensions or depth differs from this preview".into(),
        );
    }
    let cells = w * h;
    let ruins = rect_mask(&record["ruins"], w, h)?;
    let grids = &record["grids"];
    let early = indices(&grids["before_ruins"], cells)?;
    let middle = indices(&grids["before_population"], cells)?;
    let end = indices(&grids["final"], cells)?;
    let areas = indices(&grids["areas"], cells)?;
    let surface = area_types[0].as_str().ok_or("missing surface area type")?;
    let cave = area_types[1].as_str().ok_or("missing cave area type")?;
    let mut area_mismatches = 0usize;
    let mut outside_area_mismatches = 0usize;
    let mut pre = 0;
    let mut pop = 0;
    let mut within = 0;
    let mut outside = 0;
    let mut between_ruins = 0;
    let mut after_population = 0;
    let mut transitions = BTreeMap::new();
    let mut sample = Vec::new();
    for (i, cell) in level.cells.iter().enumerate() {
        let path = level.looks[cell.look].turf.as_str();
        let area = if cell.cave { cave } else { surface };
        if area != areas[i] {
            area_mismatches += 1;
            outside_area_mismatches += usize::from(!ruins[i]);
        }
        pre += usize::from(path != early[i]);
        pop += usize::from(path != middle[i]);
        between_ruins += usize::from(early[i] != middle[i]);
        after_population += usize::from(middle[i] != end[i]);
        if path != end[i] {
            if ruins[i] {
                within += 1;
            } else {
                outside += 1;
            }
            *transitions.entry((path, end[i], ruins[i])).or_insert(0) += 1;
            if sample.len() < 20 {
                sample.push(
                    json!({"x":i%w,"y":i/w,"preview":path,"before_ruins":early[i],
                    "before_population":middle[i],"final":end[i],"in_placed_ruin":ruins[i]}),
                );
            }
        }
    }
    Ok(json!({
        "planet":planet,"seed":options.seed,"band":options.band_name(),"cells":cells,
        "coordinates":"zero-based from southwest","origin":record["origin"],
        "mismatches_before_ruins":pre,"mismatches_before_population":pop,
        "mismatches_final":within+outside,"inside_placed_ruins":within,"outside_placed_ruins":outside,
        "final_area_mismatches":area_mismatches,"final_area_mismatches_outside_ruins":outside_area_mismatches,
        "world_changes_between_ruins_and_population_snapshots":between_ruins,
        "world_changes_after_before_population_snapshot":after_population,
        "world_ruins":record["ruins"],"world_docks":record["docks"],"examples":sample,
        "final_type_changes":transitions.into_iter().map(|((a,b,in_ruin),n)|
            json!({"preview":a,"final":b,"in_placed_ruin":in_ruin,"count":n})).collect::<Vec<_>>()
    }))
}
