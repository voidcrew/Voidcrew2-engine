//! Resolve a finished kind grid to the immutable rows consumed by banded install.
use crate::engine::{
    jobs::GenCx,
    planet::spec::{
        LevelResult, NO_RUINS, TileClass, TypeId,
        emit::{self, Cell, ColumnData, GeneratedLevel, LevelData, LookKey, Palette, Plans},
        smooth,
    },
    random,
    recipe::{
        doc::{Grid, Names, Vertical},
        seam::{Layers, Placed, Value},
    },
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Row {
    pub cell: u32,
    pub path: TypeId,
    pub vars: Vec<(String, Value)>,
}

#[derive(Clone, Default, Debug, PartialEq)]
pub(crate) struct Placements {
    pub objects: Vec<Row>,
    pub connectors: Vec<Row>,
    pub mobs: Vec<Row>,
}

pub(super) struct Tile {
    /// Cumulative, positive weights in document order.
    pub choices: Vec<(TypeId, f64)>,
    pub area: u8,
    pub vertical: Vertical,
}
impl Tile {
    fn choose(&self, seed: u64, cell: usize) -> TypeId {
        if self.choices.len() == 1 {
            return self.choices[0].0;
        }
        let unit = (random::mix(seed ^ cell as u64) >> 11) as f64 / (1u64 << 53) as f64;
        let needle = unit * self.choices.last().unwrap().1;
        self.choices[self
            .choices
            .partition_point(|(_, end)| *end <= needle)
            .min(self.choices.len() - 1)]
        .0
    }
}

pub(super) struct Level {
    pub smoothed_classes: BTreeSet<TypeId>,
    pub see_through_classes: BTreeSet<TypeId>,
    pub junction_images: BTreeMap<TypeId, BTreeMap<String, u16>>,
    pub tiles: Vec<Tile>,
    pub classes: BTreeMap<TypeId, TileClass>,
    /// Named areas indexed by definition-local id minus one.
    pub areas: Vec<String>,
}

pub(crate) struct LevelMeta {
    /// Dense install keys. Zero is always the default. Extras start at one.
    pub areas: Vec<String>,
    pub vertical: Vec<Vertical>,
}

pub(super) fn level(
    layers: &Layers,
    depth: u8,
    names: &Names,
    spec: &Level,
    seed: u64,
    cx: &dyn GenCx,
) -> Result<(GeneratedLevel, LevelMeta), String> {
    let (width, height) = layers.size();
    let kinds = layers.kinds(depth);
    let mut terrain = LevelResult {
        width,
        height,
        turf: Vec::with_capacity(kinds.len()),
        area: Vec::with_capacity(kinds.len()),
        biome: vec![],
    };
    let seed = random::stream(seed, u64::from(depth));
    let draw = random::stream(seed, 0x70616c);
    let mut used = vec![None; spec.areas.len() + 1];
    used[0] = Some(0);
    let mut meta = LevelMeta {
        areas: vec![],
        vertical: Vec::with_capacity(kinds.len()),
    };
    for (i, &kind) in kinds.iter().enumerate() {
        if i % usize::from(width) == 0 && cx.cancelled() {
            return Err("recipe emit cancelled".into());
        }
        let tile = spec
            .tiles
            .get(usize::from(kind))
            .ok_or("unknown emitted kind")?;
        terrain.turf.push(tile.choose(draw, i));
        let area = *used[usize::from(tile.area)].get_or_insert_with(|| {
            meta.areas
                .push(spec.areas[usize::from(tile.area) - 1].clone());
            meta.areas.len() as u8
        });
        terrain.area.push(area);
        meta.vertical.push(tile.vertical);
    }
    let visuals = smooth::bake(
        &smooth::Surface {
            level: &terrain,
            classes: &spec.classes,
        },
        &[],
        false,
        seed,
        cx,
    )?;
    let (mut classes, mut looks) = (Palette::new(), Palette::new());
    let (mut gas, mut scans, mut floors) = (Palette::new(), Palette::new(), Palette::new());
    let (mut flags, mut air, mut scan, mut floor, mut amounts, mut junctions, mut adjacent) =
        (vec![], vec![], vec![], vec![], vec![], vec![], vec![]);
    let mut cells = Vec::with_capacity(kinds.len());
    let mut states = vec![];
    let mut plans = Plans {
        recipe: Some(Placements::default()),
        ..Plans::default()
    };
    let mask = |name| -> Result<&[u8], String> {
        let Grid::Mask(id) = names.grid(Some(depth), name)? else {
            return Err(format!("missing {name} mask"));
        };
        Ok(layers.mask(id))
    };
    let landing = mask("landing")?;
    let no_ruin = mask("no_ruin")?;
    for (i, v) in visuals.into_iter().enumerate() {
        if i % usize::from(width) == 0 && cx.cancelled() {
            return Err("recipe emit cancelled".into());
        }
        let id = terrain.turf[i];
        let class = &spec.classes[&id];
        let image = if v.variant == 0 {
            class.image
        } else {
            class.icon_variants[usize::from(v.variant) - 1].0
        };
        let look = looks.index(LookKey {
            class: id,
            image,
            junction: v.junction,
            variant: v.variant,
        })?;
        if usize::from(look) == states.len() {
            let state = smooth::icon_state(class, v);
            if let Some(images) = spec.junction_images.get(&id) {
                looks.values[usize::from(look)].image = images.get(&state).copied().unwrap_or(0);
            }
            states.push(state);
        }
        let image = looks.values[usize::from(look)].image;
        if image == 0
            || v.deferred
            || smooth::corner(class, v.junction)
            || (meta.vertical[i] != Vertical::Solid && !spec.see_through_classes.contains(&id))
            || landing[i] != 0
        {
            plans.eager.push((i as u32, id));
        }
        cells.push(Cell {
            class: classes.index(id)?,
            image,
            area: u16::from(terrain.area[i]),
            look,
            flags: u8::from(class.dense) | (u8::from(class.opaque) << 1),
        });
        let turf_flags = class.turf_flags | if no_ruin[i] != 0 { NO_RUINS } else { 0 };
        flags.extend(turf_flags.to_le_bytes());
        gas.write_optional(class.gas.as_deref(), &mut air)?;
        scans.write_optional(class.scan_state.as_deref(), &mut scan)?;
        floors.write_optional(class.mineral_floor, &mut floor)?;
        amounts.push(class.mineral_amount);
        junctions.push(v.junction);
        adjacent.push(v.adjacent);
    }
    let n = cells.len();
    let columns = [
        ("turf_flags", flags),
        ("planet_river", vec![0; n.div_ceil(8)]),
        ("mineralType", vec![0; n * 2]),
        ("mineralAmt", amounts),
        ("scan_state", scan),
        ("turf_type", floor),
        ("smoothing_junction", junctions),
        ("air", air),
        ("atmos_adjacent_turfs", adjacent),
    ]
    .into_iter()
    .map(|(name, bytes)| ColumnData { name, bytes })
    .collect();
    let junction_classes = classes
        .values
        .iter()
        // A certified image owns its junction. An eager fallback must still
        // have the class default so its first DM smoothing pass runs normally.
        .map(|id| spec.classes[id].smoothing_flags & 3 != 0 && !spec.smoothed_classes.contains(id))
        .collect();
    let data = LevelData {
        width,
        height,
        classes: classes.values,
        area_keys: (0..=meta.areas.len() as u8).collect(),
        looks: looks.values,
        cells,
        columns,
    };
    Ok((
        GeneratedLevel {
            data,
            plans,
            image_candidates: vec![false; n],
            biome_keys: vec![],
            gas_strings: gas.values.into_iter().map(str::to_owned).collect(),
            mineral_types: vec![],
            scan_states: scans.values.into_iter().map(str::to_owned).collect(),
            mineral_floors: floors.values,
            icon_states: states,
            junction_classes: Some(junction_classes),
        },
        meta,
    ))
}

pub(super) type Paths = BTreeMap<String, (u8, TypeId)>;

pub(super) fn placements(
    levels: &mut [GeneratedLevel],
    layers: &Layers,
    names: &Names,
    paths: &Paths,
    cx: &dyn GenCx,
) -> Result<(), String> {
    let (w, h) = layers.size();
    for (kind, rows, tag) in [
        ("objects", layers.objects(), 9),
        ("connectors", layers.connectors(), 9),
        ("mobs", layers.mobs(), 8),
    ] {
        for Placed {
            level,
            x,
            y,
            name,
            vars,
        } in rows
        {
            if cx.cancelled() {
                return Err("recipe emit cancelled".into());
            }
            if !(1..=w).contains(x) || !(1..=h).contains(y) {
                return Err(format!("{kind}: placement outside footprint"));
            }
            let p = &mut levels
                .get_mut(usize::from(*level))
                .ok_or("invalid placement depth")?
                .plans
                .recipe
                .as_mut()
                .unwrap();
            let symbol = names
                .palette
                .get(*name as usize)
                .ok_or("unknown placement symbol")?;
            let &(actual, path) = paths
                .get(symbol)
                .ok_or_else(|| format!("unbound {kind} path '{symbol}'"))?;
            if actual != tag {
                return Err(format!("invalid type for {kind} path '{symbol}'"));
            }
            let vars = vars
                .iter()
                .map(|(id, v)| {
                    Ok((
                        names
                            .palette
                            .get(*id as usize)
                            .ok_or("unknown plan variable")?
                            .clone(),
                        v.clone(),
                    ))
                })
                .collect::<Result<_, String>>()?;
            let row = Row {
                cell: u32::from(*y - 1) * u32::from(w) + u32::from(*x - 1),
                path,
                vars,
            };
            match kind {
                "objects" => p.objects.push(row),
                "connectors" => p.connectors.push(row),
                _ => p.mobs.push(row),
            }
        }
    }
    Ok(())
}

/// Include resolved paths and variable names as well as the pipeline's layer digest.
pub(super) fn output_hash(mut hash: u64, levels: &[GeneratedLevel], meta: &[LevelMeta]) -> u64 {
    for (level, meta) in levels.iter().zip(meta) {
        hash = random::stream(hash, emit::hash_level(level));
        let mut bytes = |v: &[u8]| {
            hash = random::stream(hash, v.len() as u64);
            for &b in v {
                hash = (hash ^ u64::from(b)).wrapping_mul(0x100000001b3);
            }
        };
        for name in &meta.areas {
            bytes(name.as_bytes());
        }
        for vertical in &meta.vertical {
            bytes(&[*vertical as u8]);
        }
        let plans = level.plans.recipe.as_ref().unwrap();
        for rows in [&plans.objects, &plans.connectors, &plans.mobs] {
            bytes(&(rows.len() as u64).to_le_bytes());
            for row in rows {
                bytes(&row.path.to_le_bytes());
                // Coordinates and values are already included in the layer digest.
                for (name, _) in &row.vars {
                    bytes(name.as_bytes());
                }
            }
        }
    }
    hash
}
