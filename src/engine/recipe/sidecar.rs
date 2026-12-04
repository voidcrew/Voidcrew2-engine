//! Standalone offline loader for classic recipe documents plus their exported sidecar JSON.
//!
//! A classic recipe document carries stage parameters, biomes, and palette keys, while
//! the live DM bridge supplies compiled class tables, area smoothing filters, ore scan states,
//! and DM type ancestry (`spawn_classes` / `ancestors`). The sidecar JSON exported by
//! `/datum/planet/proc/rd_classic_recipe_sidecar()` records exactly those VM-side tables so
//! offline tests and tools can decode and generate a classic recipe without `.v2.json`.
use super::{
    doc::{Node, Recipe},
    stage::classic::ClassicContext,
};
use crate::engine::planet::spec::{Spawn, TileClass, TypeId};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

type Result<T> = std::result::Result<T, String>;

fn array<'a>(value: &'a Value, key: &str) -> Result<&'a [Value]> {
    value
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| format!("sidecar.{key}: expected JSON array"))
}

fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value
        .as_str()
        .ok_or_else(|| format!("sidecar.{key}: expected JSON string"))
}

fn integer<T: TryFrom<i64>>(value: &Value, key: &str) -> Result<T> {
    value
        .as_f64()
        .filter(|v| v.fract() == 0. && v.abs() < (1u64 << 53) as f64)
        .and_then(|v| T::try_from(v as i64).ok())
        .ok_or_else(|| format!("sidecar.{key}: invalid integer {value}"))
}

fn flag(value: &Value, key: &str) -> Result<bool> {
    match (value.as_bool(), value.as_f64()) {
        (Some(v), _) => Ok(v),
        (_, Some(0.)) => Ok(false),
        (_, Some(1.)) => Ok(true),
        _ => Err(format!("sidecar.{key}: expected boolean or 0/1")),
    }
}

fn assoc_entries<'a>(value: &'a Value, key: &str) -> Result<Vec<(&'a str, &'a Value)>> {
    // BYOND json_encode / rd_preview_json serializes empty assoc lists as [].
    if value.as_array().is_some_and(Vec::is_empty) {
        return Ok(Vec::new());
    }
    let map = value
        .as_object()
        .ok_or_else(|| format!("sidecar.{key}: expected JSON object"))?;
    Ok(map.iter().map(|(k, v)| (k.as_str(), v)).collect())
}

fn tag_from_name(name: &str, key: &str) -> Result<u8> {
    match name {
        "mob" => Ok(8),
        "obj" => Ok(9),
        "turf" => Ok(10),
        "area" => Ok(11),
        "datum" => Ok(32),
        _ => Err(format!("sidecar.palette.{key}: unknown type tag '{name}'")),
    }
}

struct Interner {
    ids: HashMap<String, TypeId>,
    names: Vec<String>,
}

impl Interner {
    fn new() -> Self {
        Self {
            ids: HashMap::new(),
            names: Vec::new(),
        }
    }

    fn intern(&mut self, path: &str) -> Result<TypeId> {
        if !path.starts_with('/') {
            return Err(format!("sidecar: invalid DM path {path:?}"));
        }
        if let Some(&id) = self.ids.get(path) {
            return Ok(id);
        }
        let id = u32::try_from(self.names.len()).map_err(|_| "sidecar: too many classes")?;
        self.names.push(path.to_owned());
        self.ids.insert(path.to_owned(), id);
        Ok(id)
    }

    fn id_to_path(&self) -> BTreeMap<TypeId, String> {
        self.names
            .iter()
            .enumerate()
            .map(|(i, p)| (i as TypeId, p.clone()))
            .collect()
    }
}

fn decode_tile_class(
    interner: &mut Interner,
    ancestors_map: &BTreeMap<String, Vec<TypeId>>,
    turf_path: &str,
    row: &Value,
) -> Result<TileClass> {
    let groups = |key: &str| -> Result<Vec<i32>> {
        array(&row[key], key)?
            .iter()
            .map(|v| integer(v, key))
            .collect()
    };
    let mut variants = Vec::new();
    for variant in array(&row["icon_variants"], "icon_variants")? {
        let [_, state] = array(variant, "icon_variants[]")? else {
            return Err("sidecar.icon_variants: expected [image, state]".into());
        };
        variants.push((0, text(state, "icon_variants[][1]")?.into()));
    }
    let ancestors = ancestors_map
        .get(turf_path)
        .cloned()
        .ok_or_else(|| format!("sidecar.ancestors: missing ancestry for turf '{turf_path}'"))?;
    Ok(TileClass {
        dense: flag(&row["dense"], "dense")?,
        opaque: flag(&row["opaque"], "opaque")?,
        gas: row["gas"].as_str().map(str::to_owned),
        turf_flags: integer(&row["turf_flags"], "turf_flags")?,
        mineral_floor: row
            .get("mineral_floor")
            .and_then(Value::as_str)
            .map(|p| interner.intern(p))
            .transpose()?,
        mineral_amount: row
            .get("mineral_amount")
            .and_then(|v| (!v.is_null()).then_some(v))
            .map(|v| integer(v, "mineral_amount"))
            .transpose()?
            .unwrap_or(0),
        scan_state: row
            .get("scan_state")
            .and_then(Value::as_str)
            .map(str::to_owned),
        indestructible_floor: flag(&row["indestructible_floor"], "indestructible_floor")?,
        smoothing_flags: integer(&row["smoothing_flags"], "smoothing_flags")?,
        smoothing_groups: groups("smoothing_groups")?,
        can_smooth_with: groups("can_smooth_with")?,
        base_icon_state: text(&row["base_icon_state"], "base_icon_state")?.into(),
        image: 0,
        icon_variants: variants,
        ancestors,
    })
}

pub(crate) struct LoadedClassic {
    pub recipe: Arc<Recipe>,
    pub id_to_path: BTreeMap<TypeId, String>,
}

impl LoadedClassic {
    pub(crate) fn path_of(&self, id: TypeId) -> &str {
        self.id_to_path
            .get(&id)
            .map(String::as_str)
            .unwrap_or_else(|| panic!("sidecar: unmapped TypeId {id}"))
    }

    /// Load and validate a classic recipe document solely from `(recipe_json, sidecar_json)`
    /// with its own independent TypeId interning table (zero `.v2.json` dependency).
    pub(crate) fn from_sidecar(recipe_json: &str, sidecar_json: &str) -> Result<Self> {
        let sidecar: Value = serde_json::from_str(sidecar_json)
            .map_err(|e| format!("sidecar JSON parse failed: {e}"))?;
        let version: u32 = integer(&sidecar["sidecar"], "sidecar")?;
        if version != 1 {
            return Err(format!("unsupported sidecar version {version}"));
        }

        let doc = Node::json(recipe_json)?;
        let mut interner = Interner::new();

        // 1. Decode palette keys -> (tag, TypeId).
        let mut paths = BTreeMap::new();
        for (key, tag_val) in assoc_entries(&sidecar["palette"], "palette")? {
            let tag = tag_from_name(text(tag_val, &format!("palette.{key}"))?, key)?;
            let id = interner.intern(key)?;
            paths.insert(key.to_owned(), (tag, id));
        }

        // 2. Decode compiled ancestry chains.
        let mut ancestors_map: BTreeMap<String, Vec<TypeId>> = BTreeMap::new();
        for (path, chain_val) in assoc_entries(&sidecar["ancestors"], "ancestors")? {
            let mut chain = Vec::new();
            for ancestor in array(chain_val, &format!("ancestors.{path}"))? {
                chain.push(interner.intern(text(ancestor, "ancestors[]")?)?);
            }
            ancestors_map.insert(path.to_owned(), chain);
        }

        // 3. Decode classic recipe document using the sidecar palette keys.
        let palette_keys: Vec<String> = paths.keys().cloned().collect();
        let mut recipe = Recipe::decode_with(&doc, Some(&palette_keys), &[])?;

        // 4. Decode per-level class tables and check cross-level consistency (same rule as bridge.rs).
        let levels_obj = sidecar
            .get("levels")
            .and_then(Value::as_object)
            .ok_or_else(|| "sidecar.levels: expected JSON object".to_owned())?;
        if levels_obj.len() != recipe.names.levels.len() {
            return Err(format!(
                "sidecar.levels: expected {} levels, got {}",
                recipe.names.levels.len(),
                levels_obj.len()
            ));
        }
        let mut merged_classes: BTreeMap<TypeId, TileClass> = BTreeMap::new();
        for lv_name in &recipe.names.levels {
            let lv = levels_obj
                .get(lv_name)
                .ok_or_else(|| format!("sidecar.levels: missing level '{lv_name}'"))?;
            let baseturf = text(&lv["baseturf"], &format!("levels.{lv_name}.baseturf"))?;
            interner.intern(baseturf)?;
            for (turf_path, row) in assoc_entries(&lv["classes"], &format!("levels.{lv_name}.classes"))? {
                let id = interner.intern(turf_path)?;
                let cls = decode_tile_class(&mut interner, &ancestors_map, turf_path, row)?;
                if let Some(prev) = merged_classes.get(&id) {
                    if prev != &cls {
                        return Err(format!(
                            "sidecar.levels.{lv_name}.classes.{turf_path}: conflicting tile class definition across levels"
                        ));
                    }
                } else {
                    merged_classes.insert(id, cls);
                }
            }
        }

        // 5. Decode smooth_areas ([surface, cave]).
        let smooth_raw = array(&sidecar["smooth_areas"], "smooth_areas")?;
        if smooth_raw.len() != 2 {
            return Err("sidecar.smooth_areas: expected 2 entries".into());
        }
        let mut smooth_areas: [Option<Vec<u8>>; 2] = [None, None];
        for (i, item) in smooth_raw.iter().enumerate() {
            if !item.is_null() {
                let mut indices = Vec::new();
                for n in array(item, &format!("smooth_areas[{i}]"))? {
                    indices.push(integer::<u8>(n, "smooth_areas[][]")?);
                }
                smooth_areas[i] = Some(indices);
            }
        }

        // 6. Decode mineral_scans.
        let mut mineral_scans: BTreeMap<TypeId, String> = BTreeMap::new();
        for (ore_path, scan_val) in assoc_entries(&sidecar["mineral_scans"], "mineral_scans")? {
            let id = interner.intern(ore_path)?;
            mineral_scans.insert(id, text(scan_val, &format!("mineral_scans.{ore_path}"))?.to_owned());
        }

        // 7. Decode spawn_classes (kind + ancestors).
        let mut spawn_table: BTreeMap<TypeId, (String, Vec<TypeId>)> = BTreeMap::new();
        for (spawn_path, entry) in assoc_entries(&sidecar["spawn_classes"], "spawn_classes")? {
            let id = interner.intern(spawn_path)?;
            let kind = text(&entry["kind"], &format!("spawn_classes.{spawn_path}.kind"))?.to_owned();
            let mut chain = Vec::new();
            for anc in array(&entry["ancestors"], &format!("spawn_classes.{spawn_path}.ancestors"))? {
                chain.push(interner.intern(text(anc, "spawn_classes.ancestors[]")?)?);
            }
            spawn_table.insert(id, (kind, chain));
        }

        let mut classify_spawn = |id: TypeId, parents: &mut BTreeMap<TypeId, Vec<TypeId>>| -> Spawn {
            let Some((kind, chain)) = spawn_table.get(&id) else {
                parents.insert(id, vec![id]);
                return Spawn::Type(id);
            };
            parents.insert(id, chain.clone());
            match kind.as_str() {
                "ladder" => Spawn::Ladder(id),
                "spawner" => Spawn::Spawner(id),
                "structure" => Spawn::Structure(id),
                _ => Spawn::Type(id),
            }
        };

        let ctx = ClassicContext::build(
            &doc,
            &recipe,
            &paths,
            merged_classes,
            smooth_areas,
            mineral_scans,
            &mut classify_spawn,
        )?;
        recipe.classic = Some(Arc::new(ctx));
        Ok(Self {
            recipe: Arc::new(recipe),
            id_to_path: interner.id_to_path(),
        })
    }
}
