//! Offline entry point. The catalog supplies one generator adapter and a separate appearance library.
mod options;
mod render;
mod stats;
mod truth;

use crate::engine::planet::preview;
use options::Options;
use render::{Atlas, Image};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::{env, fs};

fn read_json(path: &Path) -> Result<Value, String> {
    let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_slice(bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes))
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn game_root(options: &Options) -> Result<PathBuf, String> {
    if let Some(root) = &options.game {
        if root.join("tgstation.dme").is_file() {
            return Ok(root.clone());
        }
        return Err(format!("{} has no tgstation.dme", root.display()));
    }
    let cwd = env::current_dir().map_err(|e| e.to_string())?;
    let settings = options.settings.as_ref().map(|p| cwd.join(p));
    for base in settings.iter().chain(std::iter::once(&cwd)) {
        if let Some(root) = base.ancestors().find(|p| p.join("tgstation.dme").is_file()) {
            return Ok(root.to_path_buf());
        }
    }
    Err("run from the game checkout or supply --game DIR to find its sprites".into())
}

struct Catalog {
    path: PathBuf,
    data: Value,
}

impl Catalog {
    fn open(path: PathBuf) -> Result<Self, String> {
        let data = read_json(&path)?;
        if data["version"] != 1 || !data["planets"].is_object() || !data["appearances"].is_object()
        {
            return Err(format!(
                "{} is not a version 1 planet settings catalog",
                path.display()
            ));
        }
        Ok(Self { path, data })
    }
    fn planet(&self, name: &str) -> Result<&Value, String> {
        self.data["planets"].get(name).ok_or_else(|| {
            format!("unknown native planet {name:?} in {}. Use --list for available names. Mycelial Abyss uses a DM generator.", self.path.display())
        })
    }
}

fn write_json(path: &Path, v: &Value) -> Result<(), String> {
    let mut bytes = serde_json::to_vec_pretty(v).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    fs::write(path, bytes).map_err(|e| format!("{}: {e}", path.display()))
}

fn save(
    out: &Path,
    stem: &str,
    image: &Image,
    stats: Value,
    paths: &mut Vec<PathBuf>,
) -> Result<(), String> {
    let png = out.join(format!("{stem}.png"));
    let json = png.with_extension("json");
    image.save(&png)?;
    write_json(&json, &stats)?;
    paths.extend([png, json]);
    Ok(())
}

struct Panel {
    label: String,
    image: Image,
    stats: Value,
}

fn output_panel(
    out: &Path,
    stem: &str,
    group: String,
    panel: Panel,
    sheets: Option<&mut BTreeMap<String, Vec<Panel>>>,
    paths: &mut Vec<PathBuf>,
) -> Result<(), String> {
    if let Some(sheets) = sheets {
        sheets.entry(group).or_default().push(Panel {
            image: panel.image.thumbnail(512)?,
            ..panel
        });
    } else {
        save(
            out,
            &format!("{stem}-{group}"),
            &panel.image,
            panel.stats,
            paths,
        )?;
    }
    Ok(())
}

pub(crate) fn run(args: impl Iterator<Item = String>) -> Result<(), String> {
    let args: Vec<_> = args.collect();
    if args.is_empty() || args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{}", options::HELP);
        return Ok(());
    }
    let options = Options::parse(args.into_iter())?;
    let game = game_root(&options)?;
    let settings = options
        .settings
        .clone()
        .unwrap_or_else(|| game.join("tools/planet_preview/settings.json"));
    let first = Catalog::open(settings)?;
    if options.list {
        for name in first.data["planets"].as_object().unwrap().keys() {
            println!("{name}");
        }
        return Ok(());
    }
    let planet = options.planet.as_deref().unwrap();
    let size = match options.size {
        Some(size) => size,
        None => first.planet(planet)?["size"]
            .as_u64()
            .filter(|size| (123..=510).contains(size))
            .ok_or("exported planet size must be 123..510")? as u16,
    };
    let mut catalogs = vec![first];
    if let Some(file) = &options.compare {
        catalogs.push(Catalog::open(file.clone())?);
    }
    let multiple = options.seeds.is_some() || options.compare.is_some();
    let mut sheets = BTreeMap::new();
    let mut paths = Vec::new();
    let stem = format!("{planet}-{}-{}-{}", options.seed, options.band_name(), size);
    let count = options.seeds.unwrap_or(1);
    fs::create_dir_all(&options.out).map_err(|e| format!("{}: {e}", options.out.display()))?;
    for (i, catalog) in catalogs.iter().enumerate() {
        let spec = catalog.planet(planet)?;
        let looks = &catalog.data["appearances"];
        // Contact panels are reduced to 512 px. Avoid allocating huge intermediate maps.
        let scale = if multiple {
            options.scale.min(512usize.div_ceil(size as usize))
        } else {
            options.scale
        };
        let mut atlas = Atlas::new(&game, looks, scale)?;
        for seed in options.seed..options.seed + count as u64 {
            let scene = preview::generate(spec, looks, seed, size, options.band)?;
            let label = if options.compare.is_some() {
                if i == 0 {
                    "BEFORE".into()
                } else {
                    "AFTER".into()
                }
            } else {
                format!("SEED {seed}")
            };
            let mut summaries = Vec::new();
            for (di, level) in scene.levels.iter().enumerate() {
                let group = format!("level-{}", di + 1);
                let mut meta = stats::level_stats(level, &scene, &options, seed, di + 1);
                meta["settings"] = json!(catalog.path);
                meta["effective_seed"] = json!(scene.effective_seed);
                meta["legend"] = json!(render::LEGEND);
                meta["pixels_per_tile"] = json!(scale);
                let img = atlas.level(level)?;
                meta["sprite_fallbacks_seen"] = json!(atlas.warnings);
                summaries.push(meta.clone());
                output_panel(
                    &options.out,
                    &stem,
                    group,
                    Panel {
                        label: label.clone(),
                        image: img,
                        stats: meta,
                    },
                    multiple.then_some(&mut sheets),
                    &mut paths,
                )?;
            }
            if scene.levels.len() > 1 {
                let image = atlas.connections(&scene.levels)?;
                let meta =
                    json!({"planet":planet,"seed":seed,"levels":summaries,"legend":render::LEGEND});
                output_panel(
                    &options.out,
                    &stem,
                    "connections".into(),
                    Panel {
                        label: label.clone(),
                        image,
                        stats: meta,
                    },
                    multiple.then_some(&mut sheets),
                    &mut paths,
                )?;
            }
            if let Some(path) = &options.truth {
                let result = truth::compare(
                    &read_json(path)?,
                    &scene.levels[0],
                    &options,
                    &spec["areas"],
                )?;
                let output = options.out.join(format!("{stem}-truth.json"));
                write_json(&output, &result)?;
                println!(
                    "World turf mismatches: {} / {} ({} inside stamped ruins, {} outside).",
                    result["mismatches_final"],
                    result["cells"],
                    result["inside_placed_ruins"],
                    result["outside_placed_ruins"]
                );
                paths.push(output);
            }
        }
    }
    for (group, panels) in sheets {
        let columns = if options.compare.is_some() {
            2
        } else {
            (panels.len() as f64).sqrt().ceil() as usize
        };
        let mut images = Vec::new();
        let mut stats = Vec::new();
        for panel in panels {
            stats.push(json!({"label":panel.label,"level":panel.stats}));
            images.push((panel.label, panel.image));
        }
        let image = render::sheet(&images, columns)?;
        let mode = if options.compare.is_some() {
            "compare"
        } else {
            "seeds"
        };
        save(
            &options.out,
            &format!("{stem}-{mode}-{group}"),
            &image,
            json!({"panels":stats,"legend":render::LEGEND}),
            &mut paths,
        )?;
    }
    for path in paths {
        println!("{}", path.display());
    }
    Ok(())
}
