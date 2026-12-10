//! VM boundary for recipe definitions. Jobs own the decoded types and have no VM references.
#[path = "emit.rs"]
pub(crate) mod emit;
#[path = "perimeter.rs"]
pub(crate) mod perimeter;
use super::{
    bridge::{self as api, BridgeCx, BridgeEntry, BridgeOut, BridgeResult},
    jobs::{GenCx, JobOutput, JobSpec},
    planet::bridge::{self as planet, v2::Output},
    random,
    recipe::{
        doc::{Node, Recipe},
        input::Inputs,
        run,
        seam::{Site, Value},
    },
};
use crate::runtime::Val;
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    hash::{DefaultHasher, Hash, Hasher},
    sync::Arc,
    time::Instant,
};

pub(crate) struct Definition {
    recipe: Recipe,
    levels: Vec<emit::Level>,
    paths: emit::Paths,
    pad_names: BTreeSet<String>,
    stage_names: Arc<[String]>,
    fingerprint: u64,
    is_classic: bool,
}

pub(crate) struct Details {
    definition: Arc<Definition>,
    meta: Vec<emit::LevelMeta>,
    report: run::Report,
    stage_names: Arc<[String]>,
    sites: BTreeMap<String, Vec<Site>>,
    pub object_order: Vec<(usize, usize)>,
    pub object_cursor: Cell<usize>,
}

impl Details {
    /// Slot 1 in DM is numeric zero (the level area). Named keys follow in commit order.
    pub(crate) fn areas(&self, cx: &BridgeCx) -> Val {
        let levels = self
            .meta
            .iter()
            .map(|m| {
                let mut row = vec![Val::num(0.)];
                row.extend(m.areas.iter().map(|s| api::make_text(cx, s)));
                api::make_list(cx, &row)
            })
            .collect::<Vec<_>>();
        api::make_list(cx, &levels)
    }
}

fn named(cx: &BridgeCx, value: Val) -> Result<Vec<(String, Val)>, String> {
    api::assoc_items(cx, value)?
        .into_iter()
        .map(|(k, v)| Ok((api::arg_text(cx, &[k], 0)?, v)))
        .collect()
}

// DM gives both [] and {} the same empty list. Resolve that case from its schema position.
fn empty_map(key: &str) -> bool {
    matches!(
        key,
        "params"
            | "layers"
            | "sets"
            | "kinds"
            | "tags"
            | "areas"
            | "biomes"
            | "connectors"
            | "palette"
            | "preview"
            | "spacing"
            | "vars"
            | "groups"
            | "region"
            | "objects"
            | "walk"
            | "profile"
            | "spread"
            | "walls"
            | "scan_state"
    )
}

fn document(
    cx: &BridgeCx,
    v: Val,
    key: &str,
    parents: &mut BTreeSet<u32>,
    budget: &mut usize,
) -> Result<Node, String> {
    *budget = budget
        .checked_sub(1)
        .ok_or("recipe document exceeds node limit")?;
    match v.tag {
        0 => Ok(Node::Null),
        0x2a if v.as_f32().is_finite() => Ok(Node::Num(f64::from(v.as_f32()))),
        6 => Ok(Node::Text(cx.vm.string_of(v.data))),
        0x28 => {
            if parents.len() >= 128 || !parents.insert(v.data) {
                return Err("cyclic or overnested recipe document".into());
            }
            let items = api::list_items(cx, v)?;
            let mut entries = vec![];
            let mut seq = vec![];
            for item in items {
                if let Some(value) = cx.frame.lists().get(v.data, item) {
                    let k = api::arg_text(cx, &[item], 0)
                        .map_err(|_| "recipe object keys must be text")?;
                    let child = document(cx, value, &k, parents, budget)?;
                    entries.push((k, child));
                } else {
                    seq.push(document(cx, item, "", parents, budget)?);
                }
            }
            parents.remove(&v.data);
            if !seq.is_empty() && !entries.is_empty() {
                return Err("recipe mixes array entries and object keys".into());
            }
            Ok(if !entries.is_empty() || seq.is_empty() && empty_map(key) {
                Node::Map(entries)
            } else {
                Node::List(seq)
            })
        }
        _ => Err("expected JSON data in recipe document".into()),
    }
}

/// Preserve exact ordered keys, associations, scalar tags and paths in the VM-local registry key.
/// List identity never enters the key, so independently rebuilt class rows deduplicate.
fn identity(
    cx: &BridgeCx,
    v: Val,
    parents: &mut BTreeSet<u32>,
    budget: &mut usize,
) -> Result<Node, String> {
    *budget = budget
        .checked_sub(1)
        .ok_or("recipe arguments exceed node limit")?;
    if v.tag != 0x28 {
        return Ok(Node::List(vec![
            Node::Num(v.tag as f64),
            if v.tag == 6 {
                Node::Text(cx.vm.string_of(v.data))
            } else {
                Node::Num(f64::from(v.data))
            },
        ]));
    }
    if parents.len() >= 128 || !parents.insert(v.data) {
        return Err("cyclic or overnested recipe arguments".into());
    }
    let mut rows = vec![];
    for k in api::list_items(cx, v)? {
        let assoc = cx.frame.lists().get(v.data, k);
        let mut row = vec![identity(cx, k, parents, budget)?];
        if let Some(value) = assoc {
            row.push(identity(cx, value, parents, budget)?);
        }
        rows.push(Node::List(row));
    }
    parents.remove(&v.data);
    Ok(Node::List(vec![Node::Num(40.), Node::List(rows)]))
}

// A replay trace identifies definitions by content, independent of registration order.
fn fingerprint(key: &Node) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    fn add(node: &Node, h: &mut DefaultHasher) {
        std::mem::discriminant(node).hash(h);
        match node {
            Node::Null => (),
            Node::Num(v) => v.to_bits().hash(h),
            Node::Text(s) => s.hash(h),
            Node::List(items) => {
                items.len().hash(h);
                for item in items {
                    add(item, h)
                }
            }
            Node::Map(rows) => {
                rows.len().hash(h);
                for (name, v) in rows {
                    name.hash(h);
                    add(v, h)
                }
            }
        }
    }
    let mut h = DefaultHasher::new();
    add(key, &mut h);
    h.finish()
}

fn validate_stage_paths(node: &Node, stage: &str, paths: &emit::Paths) -> Result<(), String> {
    let check = |key: &str, name: &str, tag: u8| {
        if paths.get(name).is_some_and(|p| p.0 == tag) {
            Ok(())
        } else {
            Err(format!("{key}: wrong type for palette path '{name}'"))
        }
    };
    match node {
        Node::Map(_) => {
            for (key, v) in node.entries()? {
                let tag = match key.as_str() {
                    "place" | "object" => Some(9),
                    "mob" => Some(8),
                    "prefab" => Some(32),
                    "default" if stage == "fauna" => Some(8),
                    _ => None,
                };
                if let (Some(tag), Node::Text(s)) = (tag, v) {
                    check(key, s, tag)?;
                }
                if key == "objects" && stage == "decorate" {
                    for (k, s) in v.entries()? {
                        check(k, s.text()?, 9)?;
                    }
                }
                if key != "vars" {
                    validate_stage_paths(v, stage, paths)?;
                }
            }
        }
        Node::List(items) => {
            for item in items {
                validate_stage_paths(item, stage, paths)?;
            }
        }
        _ => (),
    }
    Ok(())
}

/// Non-mineral images store the final icon_state directly. Resolve registered
/// junction states through the same gas and certification checks as base variants.
pub(crate) fn smooth_images(
    cx: &BridgeCx,
    id: u32,
    row: &super::planet::spec::TileClass,
) -> Result<BTreeMap<String, u16>, String> {
    use super::level::bridge::{class_field, resolve_planet_images};
    let Some(tiles) = cx.vm.world.tiles.as_deref() else {
        return Ok(BTreeMap::new());
    };
    let field = cx.vm.alloc_name("icon_state");
    let states: BTreeSet<_> = tiles
        .class_images(id)
        .into_iter()
        .filter_map(|image| {
            let v = tiles
                .image_value(image, field)
                .or_else(|| class_field(cx.vm, id, "icon_state"))?;
            (v.tag == 6).then(|| cx.vm.string_of(v.data))
        })
        .collect();
    if states.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut candidates = super::planet::spec::TileClass {
        gas: row.gas.clone(),
        icon_variants: states.into_iter().map(|state| (0, state)).collect(),
        ..Default::default()
    };
    resolve_planet_images(cx.vm, id, &mut candidates)?;
    Ok(candidates
        .icon_variants
        .into_iter()
        .filter(|(image, _)| *image != 0)
        .map(|(image, state)| (state, image))
        .collect())
}

impl Definition {
    fn decode(cx: &BridgeCx, doc: &Node, args: &[Val], fingerprint: u64) -> Result<Self, String> {
        let mut paths = emit::Paths::new();
        for (name, v) in named(cx, args[1])? {
            let what = match v.tag {
                8 => "mob",
                9 => "object",
                10 => "turf",
                11 => "area",
                32 => "datum",
                _ => return Err(format!("palette.{name}: expected a game type path")),
            };
            paths.insert(name, (v.tag, planet::class(cx, v, v.tag, what)?));
        }
        let params = if args[3].tag == 0 {
            vec![]
        } else {
            named(cx, args[3])?
                .into_iter()
                .map(|(k, v)| {
                    if v.tag == 42 && v.as_f32().is_finite() {
                        Ok((k, v.as_f32()))
                    } else {
                        Err(format!("game_params.{k}: expected a finite number"))
                    }
                })
                .collect::<Result<_, _>>()?
        };
        let mut recipe = Recipe::decode_with(
            doc,
            Some(&paths.keys().cloned().collect::<Vec<_>>()),
            &params,
        )?;
        super::recipe::stage::populate::register_counters(doc, &mut recipe.names)?;
        let lookup = |symbol: u32, tag: u8, kind: &str| {
            let name = &recipe.names.palette[symbol as usize];
            paths
                .get(name)
                .and_then(|&(actual, id)| (actual == tag).then_some(id))
                .ok_or_else(|| format!("palette.{name}: expected {kind} type path"))
        };
        for &area in recipe.areas.values() {
            lookup(area, 11, "area")?;
        }
        for connector in recipe.names.connectors.values() {
            lookup(connector.object, 9, "object")?;
        }
        let mut pad_names = BTreeSet::new();
        let mut stage_names = Vec::new();
        for (i, stage) in doc.req("stages")?.list()?.iter().enumerate() {
            let kind = stage.named("stage")?;
            stage_names.push(
                stage
                    .get("name")
                    .map(Node::text)
                    .transpose()?
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("stage {}", i + 1)),
            );
            if kind == "landmarks" {
                for pad in stage.req("pads")?.list()? {
                    pad_names.insert(pad.named("name")?.to_owned());
                }
            }
            let is_classic_stage = kind == "fauna"
                && stage.get("mode").and_then(|v| v.text().ok()) == Some("classic");
            if !is_classic_stage
                && matches!(
                    kind,
                    "scatter" | "fauna" | "landmarks" | "decorate" | "place"
                )
            {
                validate_stage_paths(stage, kind, &paths)
                    .map_err(|e| format!("stage {} ({kind}): {e}", i + 1))?;
            }
        }
        let is_classic = super::recipe::stage::classic::ClassicContext::is_classic_doc(doc);
        let inputs = named(cx, args[2])?;
        if inputs.len() != recipe.names.levels.len() {
            return Err("levels: supply one class table per recipe depth".into());
        }
        let mut levels = vec![];
        for (depth, (name, row)) in inputs.into_iter().enumerate() {
            if name != recipe.names.levels[depth] {
                return Err(format!(
                    "levels: expected '{}' at depth {}",
                    recipe.names.levels[depth],
                    depth + 1
                ));
            }
            let [air, base, table] = planet::record(cx, row, ["air", "baseturf", "classes"])?;
            if air.tag != 0 {
                api::arg_text(cx, &[air], 0)
                    .map_err(|_| format!("levels.{name}.air: expected gas string or null"))?;
            }
            planet::class(cx, base, 10, "baseturf")?;
            let mut classes = BTreeMap::new();
            for (k, v) in api::assoc_items(cx, table)? {
                let id = planet::class(cx, k, 10, "turf")?;
                classes.insert(
                    id,
                    planet::v2::tile_class(cx, id, v).map_err(|e| {
                        format!(
                            "levels.{name}.classes.{}: {e}",
                            cx.vm.class_paths[id as usize]
                        )
                    })?,
                );
            }
            let mut junction_images = BTreeMap::new();
            let mut smoothed_classes = BTreeSet::new();
            let mut see_through_classes = BTreeSet::new();
            if !is_classic {
                let tiles_ref = cx.vm.world.tiles.as_deref();
                for (&id, class) in &classes {
                    if tiles_ref.is_some_and(|tiles| tiles.see_through.is_class(id)) {
                        see_through_classes.insert(id);
                    }
                    if tiles_ref.is_some_and(|tiles| {
                        tiles.certified.is_smoothed(&cx.vm.class_paths[id as usize])
                    }) {
                        smoothed_classes.insert(id);
                    } else if class.smoothing_flags & 3 != 0
                        && !super::level::bridge::mineral(&cx.vm.class_paths[id as usize])
                    {
                        junction_images.insert(id, smooth_images(cx, id, class)?);
                    }
                }
            }
            let mut tiles = vec![];
            let mut areas = vec![];
            for (i, tile) in recipe.palette[depth].iter().enumerate() {
                let mut total = 0.;
                let mut choices = vec![];
                for &(symbol, weight) in &tile.turfs {
                    let path = lookup(symbol, 10, "turf")?;
                    if !classes.contains_key(&path) {
                        return Err(format!(
                            "levels.{name}.classes: missing {}",
                            cx.vm.class_paths[path as usize]
                        ));
                    }
                    total += f64::from(weight);
                    choices.push((path, total));
                }
                let area = if tile.area.is_some() {
                    let kind = &recipe.names.kinds[depth][i];
                    let key = doc.req("palette")?.req(&name)?.req(kind)?.named("area")?;
                    let index = areas.iter().position(|s| s == key).unwrap_or_else(|| {
                        areas.push(key.to_owned());
                        areas.len() - 1
                    });
                    u8::try_from(index + 1)
                        .map_err(|_| format!("levels.{name}: more than 255 extra areas"))?
                } else {
                    0
                };
                tiles.push(emit::Tile {
                    choices,
                    area,
                    vertical: tile.vertical,
                });
            }
            levels.push(emit::Level {
                smoothed_classes,
                see_through_classes,
                junction_images,
                tiles,
                areas,
                classes,
            });
        }
        if is_classic {
            let mut merged_classes: BTreeMap<u32, super::planet::spec::TileClass> = BTreeMap::new();
            for (depth, lv) in levels.iter().enumerate() {
                for (&id, cls) in &lv.classes {
                    if let Some(prev) = merged_classes.get(&id) {
                        if prev != cls {
                            return Err(format!(
                                "levels.{}.classes.{}: conflicting tile class definition across levels",
                                recipe.names.levels[depth],
                                cx.vm.class_paths[id as usize]
                            ));
                        }
                    } else {
                        merged_classes.insert(id, cls.clone());
                    }
                }
            }
            let mut mineral_scans = BTreeMap::new();
            for &(tag, id) in paths.values() {
                if tag == 9
                    && let Some(v) = super::level::bridge::class_field(cx.vm, id, "scan_state")
                    && v.tag == 6
                {
                    mineral_scans.insert(id, cx.vm.string_of(v.data));
                }
            }
            let area_ids = [
                recipe
                    .areas
                    .get("surface")
                    .and_then(|&sym| lookup(sym, 11, "area").ok()),
                recipe
                    .areas
                    .get("cave")
                    .and_then(|&sym| lookup(sym, 11, "area").ok()),
            ];
            let mut smooth_areas: [Option<Vec<u8>>; 2] = [None, None];
            for (idx, area_opt) in area_ids.iter().enumerate() {
                if let Some(area_id) = *area_opt
                    && let Some(filter) = super::level::bridge::class_field(
                        cx.vm,
                        area_id,
                        "area_limited_icon_smoothing",
                    )
                    && filter.tag == 11
                {
                    let mut matches = Vec::new();
                    for (neighbor_idx, neighbor_opt) in area_ids.iter().enumerate() {
                        if let Some(nid) = *neighbor_opt
                            && planet::v2::ancestry(cx, nid).contains(&filter.data)
                        {
                            matches.push(neighbor_idx as u8);
                        }
                    }
                    smooth_areas[idx] = Some(matches);
                }
            }
            let ctx = super::recipe::stage::classic::ClassicContext::build(
                doc,
                &recipe,
                &paths,
                merged_classes,
                smooth_areas,
                mineral_scans,
                &mut |id, parents| planet::v2::spawn_from_id(cx, id, parents),
            )?;
            recipe.classic = Some(Arc::new(ctx));
        }
        Ok(Self {
            recipe,
            levels,
            paths,
            pad_names,
            stage_names: stage_names.into(),
            fingerprint,
            is_classic,
        })
    }

    fn generate(
        self: &Arc<Self>,
        w: u16,
        h: u16,
        band: u8,
        inputs: &Inputs,
        cx: &dyn GenCx,
    ) -> Result<JobOutput, String> {
        let start = Instant::now();
        let mut out = run::generate_with_inputs(&self.recipe, w, h, band, inputs, cx)
            .map_err(|e| e.to_string())?;
        let names = &self.recipe.names;
        let seed = if out.report.attempt == 0 {
            cx.seed()
        } else {
            random::stream(cx.seed(), u64::from(out.report.attempt))
        };
        if self.is_classic {
            let ctx = self
                .recipe
                .classic
                .as_ref()
                .ok_or("missing classic recipe context")?;
            let (levels, hash, ruin_plan_micros, special_ore) =
                super::recipe::stage::classic::encode_classic(&mut out.layers, ctx, seed, band, cx)?;
            let details = Details {
                definition: self.clone(),
                meta: vec![],
                report: out.report,
                stage_names: self.stage_names.clone(),
                sites: BTreeMap::new(),
                object_order: vec![],
                object_cursor: Cell::new(0),
            };
            let gen_micros = start.elapsed().as_micros() as u64;
            let output = Output::from_generated(
                levels,
                hash,
                gen_micros,
                ruin_plan_micros,
                special_ore,
                Some(details),
                cx,
            )?;
            return Ok(Box::new(output));
        }
        let mut levels = vec![];
        let mut meta = vec![];
        for (d, level) in self.levels.iter().enumerate() {
            let (generated, m) = emit::level(&out.layers, d as u8, names, level, seed, cx)?;
            levels.push(generated);
            meta.push(m);
        }
        emit::placements(&mut levels, &out.layers, names, &self.paths, cx)?;
        let hash = emit::output_hash(out.hash, &levels, &meta);
        let mut order: Vec<_> = levels
            .iter()
            .enumerate()
            .flat_map(|(d, l)| {
                l.plans
                    .recipe
                    .as_ref()
                    .unwrap()
                    .objects
                    .iter()
                    .enumerate()
                    .map(move |(i, row)| (row.cell / u32::from(w), d, i))
            })
            .collect();
        order.sort_unstable();
        let mut sites: BTreeMap<_, _> = names
            .sites
            .iter()
            .enumerate()
            .map(|(i, s)| (s.clone(), out.layers.sites(i).to_vec()))
            .collect();
        for name in &self.pad_names {
            sites.entry(name.clone()).or_default();
        }
        for (id, site) in out.layers.pads() {
            sites
                .entry(names.palette[*id as usize].clone())
                .or_default()
                .push(*site);
        }
        let details = Details {
            definition: self.clone(),
            meta,
            report: out.report,
            stage_names: self.stage_names.clone(),
            sites,
            object_order: order.into_iter().map(|(_, d, i)| (d, i)).collect(),
            object_cursor: Cell::new(0),
        };
        let mut output = Output::from_recipe(levels, hash, 0, details)?;
        output.gen_micros = start.elapsed().as_micros() as u64;
        Ok(Box::new(output))
    }
}

fn check(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let result = document(cx, args[0], "", &mut BTreeSet::new(), &mut 1_000_000)
        .and_then(|doc| Definition::decode(cx, &doc, args, 0));
    let problems = result
        .err()
        .into_iter()
        .map(|s| api::make_text(cx, &s))
        .collect::<Vec<_>>();
    Ok(BridgeOut::Value(api::make_list(cx, &problems)))
}

fn value(cx: &BridgeCx, r: Result<Val, String>) -> BridgeResult {
    Ok(BridgeOut::Value(
        r.unwrap_or_else(|e| api::make_text(cx, &e)),
    ))
}
fn define(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    value(
        cx,
        (|| {
            let doc = document(cx, args[0], "", &mut BTreeSet::new(), &mut 1_000_000)?;
            let mut key = vec![doc];
            let mut budget = 1_000_000;
            for &v in &args[1..] {
                key.push(identity(cx, v, &mut BTreeSet::new(), &mut budget)?);
            }
            let key = Node::List(key);
            // Trace the input using the same content key used to deduplicate definitions.
            let mut registry = cx.vm.engine.recipes.borrow_mut();
            let build_doc = key.list()?[0].clone();
            let fingerprint = fingerprint(&key);
            let handle = registry.define(key, || {
                Definition::decode(cx, &build_doc, args, fingerprint)
            })?;
            Ok(Val::num(handle as f32))
        })(),
    )
}
/// Snapshot positional arrays without looking up or dispatching an individual DM cell.
fn snapshot_inputs(cx: &BridgeCx, root: Val) -> Result<Inputs, String> {
    let lists = cx.frame.lists();
    Inputs::decode(
        root,
        |v| named(cx, v),
        |v, limit| {
            if v.tag != 0x28 || !lists.is_live(v.data) || lists.has_associations(v.data) {
                return Err("expected a positional list of integers".into());
            }
            if lists.len(v.data) > limit {
                return Err("input snapshot exceeds 64 MiB".into());
            }
            lists
                .items(v.data)
                .into_iter()
                .map(|v| planet::uint(v, "input value", 0, u32::MAX))
                .collect()
        },
    )
}

fn submit(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    value(
        cx,
        (|| {
            let id = planet::uint(args[0], "recipe handle", 1, 0xffffff)?;
            let def: Arc<Definition> = cx
                .vm
                .engine
                .recipes
                .borrow()
                .get(id)
                .ok_or("unknown recipe handle")?;
            let ([seed, w, h, band, deadline], options) = planet::record_with_options(
                cx,
                args[1],
                ["seed", "width", "height", "band", "deadline"],
                &["inputs"],
            )?;
            let seed = u64::from(planet::uint(seed, "seed", 1, 0xffffff)?);
            let (min, max) = def.recipe.sizes;
            let w = planet::uint(w, "width", min.into(), max.into())? as u16;
            let h = planet::uint(h, "height", min.into(), max.into())? as u16;
            let band = planet::uint(band, "band", 0, 2)? as u8;
            let now = cx.vm.now.get();
            let deadline_tick = if deadline.tag == 0 {
                None
            } else {
                if deadline.tag != 42 || !deadline.as_f32().is_finite() {
                    return Err("deadline must be finite or null".into());
                }
                let remaining = f64::from(deadline.as_f32()) - cx.vm.world.time.get();
                Some(now.saturating_add(
                    (remaining / f64::from(cx.vm.world.tick_lag.get())).ceil() as u64
                ))
            };
            let inputs = match options.get("inputs") {
                None | Some(Val { tag: 0, .. }) => Inputs::default(),
                Some(&root) => snapshot_inputs(cx, root)?,
            };
            let mut input = [seed, u64::from(w), u64::from(h), u64::from(band)]
                .into_iter()
                .fold(def.fingerprint, random::stream);
            if !inputs.is_empty() {
                let mut digest = DefaultHasher::new();
                inputs.hash(&mut digest);
                input = random::stream(input, digest.finish());
            }
            let n = &def.recipe.names;
            let bytes_hint = usize::from(w)
                * usize::from(h)
                * (n.field_count * 4 + n.mask_count + n.tag_values.len() + n.levels.len() * 114);
            let spec = JobSpec {
                system: "recipe",
                seed,
                deadline_tick,
                latency_ticks: None,
                bytes_hint: bytes_hint + inputs.bytes(),
                run: Box::new(move |cx| def.generate(w, h, band, &inputs, cx)),
            };
            let handle = cx.vm.engine.jobs.submit_traced(now, spec, input, |a| {
                a.downcast_ref::<Output>().map(|o| o.hash)
            });
            Ok(Val::num(handle.map_or(0, |h| h.0) as f32))
        })(),
    )
}

pub(crate) fn vars(cx: &BridgeCx, vars: &[(String, Value)]) -> Val {
    if vars.is_empty() {
        return Val::null();
    }
    let mut flat = Vec::with_capacity(vars.len() * 2);
    for (k, v) in vars {
        flat.push(api::make_text(cx, k));
        flat.push(match v {
            Value::Num(n) => Val::num(*n),
            Value::Text(s) => api::make_text(cx, s),
            Value::Light {
                range,
                power,
                color,
            } => api::make_list(
                cx,
                &[
                    Val::num(*range),
                    Val::num(*power),
                    api::make_text(cx, color),
                ],
            ),
        });
    }
    api::make_list(cx, &flat)
}

fn finished(
    cx: &BridgeCx,
    id: Val,
    f: impl FnOnce(&Output, &Details) -> Result<Val, String>,
) -> BridgeResult {
    value(
        cx,
        (|| {
            let h = planet::job(cx, id)?;
            cx.vm.engine.jobs.with_output(h, |out: &Output| {
                f(out, out.recipe.as_ref().ok_or("expected a recipe job")?)
            })?
        })(),
    )
}
fn report(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    finished(cx, args[0], |out, d| {
        let r = &d.report;
        let stages = r
            .stages
            .iter()
            .map(|s| {
                api::make_list(
                    cx,
                    &[
                        api::make_text(cx, &d.stage_names[s.position - 1]),
                        api::make_text(cx, &s.kind),
                        api::make_num(s.ms),
                    ],
                )
            })
            .collect::<Vec<_>>();
        let checks = r
            .checks
            .iter()
            .map(|c| {
                api::make_list(
                    cx,
                    &[
                        api::make_text(cx, &c.name),
                        Val::num(c.value as f32),
                        Val::num(u8::from(c.ok) as f32),
                    ],
                )
            })
            .collect::<Vec<_>>();
        let counters = r
            .counters
            .iter()
            .map(|(k, v)| (k.as_str(), Val::num(*v as f32)))
            .collect::<Vec<_>>();
        let sites = d
            .sites
            .iter()
            .map(|(k, v)| (k.as_str(), Val::num(v.len() as f32)))
            .collect::<Vec<_>>();
        Ok(api::make_assoc(
            cx,
            &[
                ("hash", api::make_text(cx, &format!("{:016x}", out.hash))),
                ("gen_ms", api::make_num(out.gen_micros as f64 / 1000.)),
                ("attempt", Val::num(r.attempt as f32)),
                ("stages", api::make_list(cx, &stages)),
                ("counters", api::make_assoc(cx, &counters)),
                ("sites", api::make_assoc(cx, &sites)),
                ("checks", api::make_list(cx, &checks)),
            ],
        ))
    })
}
fn sites(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    finished(cx, args[0], |_, d| {
        let name = api::arg_text(cx, args, 1)?;
        let sites = d
            .sites
            .get(&name)
            .ok_or_else(|| format!("unknown site or pad '{name}'"))?;
        let rows = sites
            .iter()
            .map(|s| {
                api::make_list(
                    cx,
                    &[
                        Val::num(f32::from(s.x) - 1.),
                        Val::num(f32::from(s.y) - 1.),
                        Val::num(f32::from(s.level) + 1.),
                        Val::num(s.attrs[0]),
                        Val::num(s.attrs[1]),
                        Val::num(s.attrs[2]),
                        Val::num(s.attrs[3]),
                    ],
                )
            })
            .collect::<Vec<_>>();
        Ok(api::make_list(cx, &rows))
    })
}
pub(crate) fn entries() -> &'static [BridgeEntry] {
    const fn entry(name: &'static str, n: u8, call: api::BridgeFn) -> BridgeEntry {
        BridgeEntry {
            name,
            system: "recipe",
            min_args: n,
            max_args: n,
            call,
        }
    }
    const ENTRIES: &[BridgeEntry] = &[
        entry("rd_recipe_check", 4, check),
        entry("rd_recipe_define", 4, define),
        entry("rd_recipe_submit", 2, submit),
        entry("rd_recipe_report", 1, report),
        entry("rd_recipe_sites", 2, sites),
    ];
    ENTRIES
}

#[cfg(test)]
#[path = "tests/emit_bridge.rs"]
mod tests;
