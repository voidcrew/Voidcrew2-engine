//! File input and rendering for the no-world preview. draw_level only needs
//! the resulting kind grid and colour table, independent of job execution.
use super::{
    doc::{Node, Recipe},
    input::Inputs,
    run::{Failure, Output, generate_with_inputs},
    seam::{Kind, Level},
};
use crate::engine::jobs::{JobSpec, JobSystem, NoCx};
use serde_json::json;
use std::{
    fs::{self, File},
    io::BufWriter,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
};

#[cfg(test)]
pub(crate) fn on_workers(
    recipe: Arc<Recipe>,
    w: u16,
    h: u16,
    band: u8,
    seed: u64,
    workers: usize,
) -> Result<Result<Output, Failure>, String> {
    with_inputs(recipe, w, h, band, seed, workers, Inputs::default())
}

pub(crate) fn with_inputs(
    recipe: Arc<Recipe>,
    w: u16,
    h: u16,
    band: u8,
    seed: u64,
    workers: usize,
    inputs: Inputs,
) -> Result<Result<Output, Failure>, String> {
    if workers == 0 {
        return Ok(generate_with_inputs(
            &recipe,
            w,
            h,
            band,
            &inputs,
            &NoCx(seed),
        ));
    }
    let jobs = JobSystem::new(workers);
    // Receive the owned pure result directly. VM-thread publication needs
    // a world tick, which a preview does not have.
    let (tx, rx) = mpsc::channel();
    jobs.submit(
        0,
        JobSpec {
            system: "recipe",
            seed,
            deadline_tick: None,
            latency_ticks: None,
            bytes_hint: 0,
            run: Box::new(move |cx| {
                let result = generate_with_inputs(&recipe, w, h, band, &inputs, cx);
                tx.send(result).map_err(|_| "preview receiver closed")?;
                Ok(Box::new(()))
            }),
        },
    )
    .ok_or("recipe job refused")?;
    rx.recv()
        .map_err(|_| "recipe worker stopped without a result".into())
}
fn kind_colour(name: &str) -> [u8; 3] {
    let hash = crc32fast::hash(name.as_bytes()).to_le_bytes();
    [hash[0], hash[1], hash[2]].map(|b| 48 + (b % 160))
}
fn draw_level(
    path: &Path,
    w: u16,
    h: u16,
    kinds: &[Kind],
    colours: &[[u8; 3]],
) -> Result<(), String> {
    let mut rgb = Vec::with_capacity(kinds.len() * 3);
    for row in kinds.chunks_exact(usize::from(w)).rev() {
        for &k in row {
            rgb.extend(colours[k as usize]);
        }
    }
    let mut encoder = png::Encoder::new(
        BufWriter::new(File::create(path).map_err(|e| e.to_string())?),
        w.into(),
        h.into(),
    );
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(&rgb).map_err(|e| e.to_string())?;
    writer.finish().map_err(|e| e.to_string())
}
const USAGE: &str = "recipe-preview RECIPE.json [--inputs FILE.json] [--out DIR] [--size N] [--seed N] [--band 0|1|2] [--workers N]";
pub(crate) fn command(args: &[String]) -> Result<(), String> {
    if args.first().is_some_and(|s| s == "--help" || s == "-h") {
        println!("{USAGE}");
        return Ok(());
    }
    let input = args.first().ok_or(USAGE)?;
    let mut output = PathBuf::from("recipe-preview");
    let mut inputs_file = None;
    let mut size = None;
    let mut seed = 1042u64;
    let mut band = 0u8;
    let mut workers = 4usize;
    let mut flags = args[1..].iter();
    while let Some(flag) = flags.next() {
        let val = flags
            .next()
            .ok_or_else(|| format!("{flag} needs a value. {USAGE}"))?;
        match flag.as_str() {
            "--inputs" => inputs_file = Some(val),
            "--out" => output = val.into(),
            "--size" => size = Some(val.parse::<u16>().map_err(|_| "invalid --size")?),
            "--seed" => seed = val.parse().map_err(|_| "invalid --seed")?,
            "--band" => band = val.parse().map_err(|_| "invalid --band")?,
            "--workers" => {
                workers = val.parse().map_err(|_| "invalid --workers")?;
                if workers > 256 {
                    return Err("--workers must be 0..256".into());
                }
            }
            _ => return Err(format!("unknown option {flag}. {USAGE}")),
        }
    }
    let doc = Node::json(&fs::read_to_string(input).map_err(|e| format!("{input}: {e}"))?)?;
    let recipe = Arc::new(Recipe::decode(&doc)?);
    let size = size.unwrap_or(123u16.clamp(recipe.sizes.0, recipe.sizes.1));
    fs::create_dir_all(&output).map_err(|e| e.to_string())?;
    let inputs = match inputs_file {
        Some(path) => {
            let node = Node::json(&fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?)?;
            Inputs::from_file_node(&node)?
        }
        None => Inputs::default(),
    };
    let result = with_inputs(recipe.clone(), size, size, band, seed, workers, inputs)?;
    let mut report = match &result {
        Ok(o) => o.report.json(),
        Err(e) => e.report.json(),
    };
    report["recipe"] = json!(recipe.name);
    report["size"] = json!([size, size]);
    report["seed"] = json!(seed);
    report["band"] = json!(band);
    report["workers"] = json!(workers);
    match &result {
        Ok(o) => {
            report["hash"] = json!(format!("{:016x}", o.hash));
            let mut images = vec![];
            for (i, level) in recipe.names.levels.iter().enumerate() {
                let l = i as Level;
                let colours = recipe.names.kinds[i]
                    .iter()
                    .enumerate()
                    .map(|(k, name)| {
                        recipe
                            .preview
                            .get(&(l, k as Kind))
                            .copied()
                            .unwrap_or_else(|| kind_colour(name))
                    })
                    .collect::<Vec<_>>();
                let slug: String = level
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || c == '-' {
                            c
                        } else {
                            '_'
                        }
                    })
                    .collect();
                let file = format!("{:02}-{slug}.png", i + 1);
                draw_level(&output.join(&file), size, size, o.layers.kinds(l), &colours)?;
                let mut counts = vec![0u32; colours.len()];
                for &k in o.layers.kinds(l) {
                    counts[k as usize] += 1;
                }
                let counts: std::collections::BTreeMap<_, _> =
                    recipe.names.kinds[i].iter().zip(counts).collect();
                images.push(json!({"level":level,"file":file,"kinds":counts}));
            }
            report["levels"] = json!(images);
        }
        Err(e) => report["error"] = json!(e.message),
    }
    let path = output.join("report.json");
    fs::write(
        &path,
        serde_json::to_vec_pretty(&report).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    println!("{}", path.display());
    result.map(|_| ()).map_err(|e| e.message)
}
