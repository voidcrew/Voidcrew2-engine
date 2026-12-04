//! Resolve the version-two DM JSON export to the same worker input as the live bridge.
//! Local type IDs are sufficient: random draws use ordered weighted tickets and cell
//! coordinates. Hierarchy tests use the exported parent chains (including reparenting).
use super::super::spec::decode::{self as spec_decode, SpecReader};
use super::super::spec::*;
use super::Site;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::marker::PhantomData;

type Result<T> = std::result::Result<T, String>;

fn array<'a>(value: &'a Value, name: &str) -> Result<&'a [Value]> {
    value
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| format!("{name} must be an array"))
}

fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value.as_str().ok_or_else(|| format!("{key} must be text"))
}

fn number(value: &Value, key: &str) -> Result<f32> {
    value
        .as_f64()
        .map(|n| n as f32)
        .filter(|n| n.is_finite())
        .ok_or_else(|| format!("{key} must be a finite number"))
}

pub(super) fn integer<T: TryFrom<i64>>(value: &Value, key: &str) -> Result<T> {
    value
        .as_f64()
        .filter(|v| v.fract() == 0. && v.abs() < (1u64 << 53) as f64)
        .and_then(|v| T::try_from(v as i64).ok())
        .ok_or_else(|| format!("invalid integer for {key}: {value}"))
}

fn flag(value: &Value, key: &str) -> Result<bool> {
    match (value.as_bool(), value.as_f64()) {
        (Some(v), _) => Ok(v),
        (_, Some(0.)) => Ok(false),
        (_, Some(1.)) => Ok(true),
        _ => Err(format!("{key} must be boolean or zero/one")),
    }
}

fn entries(value: &Value) -> Result<impl Iterator<Item = (&String, &Value)>> {
    // BYOND json_encode encodes a zero-length associative list as [].
    if !value.is_object() && !value.as_array().is_some_and(Vec::is_empty) {
        return Err("expected an associative list (JSON object)".into());
    }
    Ok(value.as_object().into_iter().flatten())
}

fn weighted<T>(value: &Value, mut resolve: impl FnMut(&str) -> Result<T>) -> Result<Weighted<T>> {
    entries(value)?
        .map(|(path, weight)| {
            let weight = integer(weight, "weight")?;
            if weight == 0 {
                return Err(format!("zero weight for {path}"));
            }
            Ok((resolve(path)?, weight))
        })
        .collect()
}

fn numbers(value: &Value, name: &str) -> Result<Vec<f32>> {
    array(value, name)?
        .iter()
        .map(|v| number(v, name))
        .collect()
}

pub(crate) struct Paths<'a> {
    appearances: &'a Value,
    ids: HashMap<String, TypeId>,
    names: Vec<String>,
}

impl<'a> Paths<'a> {
    pub(crate) fn new(appearances: &'a Value) -> Self {
        Self {
            appearances,
            ids: HashMap::new(),
            names: Vec::new(),
        }
    }

    pub(crate) fn name(&self, id: TypeId) -> &str {
        &self.names[id as usize]
    }

    #[cfg(test)]
    pub(crate) fn all_paths(&self) -> impl Iterator<Item = (&str, TypeId)> {
        self.names
            .iter()
            .enumerate()
            .map(|(i, s)| (s.as_str(), i as TypeId))
    }

    fn intern(&mut self, path: &str) -> Result<TypeId> {
        if !path.starts_with('/') {
            return Err(format!("invalid class path {path:?}"));
        }
        if let Some(id) = self.ids.get(path) {
            return Ok(*id);
        }
        let id = u32::try_from(self.names.len()).map_err(|_| "too many distinct classes")?;
        self.names.push(path.into());
        self.ids.insert(path.into(), id);
        Ok(id)
    }

    fn id(&mut self, value: &Value, key: &str) -> Result<TypeId> {
        self.intern(text(value, key)?)
    }

    fn ids(&mut self, value: &Value, key: &str) -> Result<Vec<TypeId>> {
        array(value, key)?.iter().map(|v| self.id(v, key)).collect()
    }

    fn ancestors(&mut self, path: &str) -> Result<Vec<TypeId>> {
        let appearances = self.appearances;
        let chain = appearances
            .get(path)
            .and_then(|v| v.get("ancestors"))
            .ok_or_else(|| format!("missing compiled ancestor list for {path}"))?;
        self.ids(chain, "ancestors")
    }

    fn spawn(&mut self, parents: &mut BTreeMap<TypeId, Vec<TypeId>>, path: &str) -> Result<Spawn> {
        if path == "megafauna" {
            return Ok(Spawn::Megafauna);
        }
        let id = self.intern(path)?;
        if let std::collections::btree_map::Entry::Vacant(entry) = parents.entry(id) {
            entry.insert(self.ancestors(path)?);
        }
        Ok(parents[&id]
            .iter()
            .find_map(|&parent| match self.name(parent) {
                "/obj/structure/ladder" => Some(Spawn::Ladder(id)),
                "/obj/structure/spawner" => Some(Spawn::Spawner(id)),
                "/obj/structure" => Some(Spawn::Structure(id)),
                _ => None,
            })
            .unwrap_or(Spawn::Type(id)))
    }

    fn tile_class(&mut self, path: &str, row: &Value) -> Result<TileClass> {
        let groups = |key| -> Result<Vec<i32>> {
            array(&row[key], key)?
                .iter()
                .map(|v| integer(v, key))
                .collect()
        };
        let mut variants = Vec::new();
        for variant in array(&row["icon_variants"], "icon_variants")? {
            let [_, state] = array(variant, "icon variant")? else {
                return Err("expected [image,state]".into());
            };
            // Eager-vs-certified scheduling has no effect on the worker's look.
            variants.push((0, text(state, "variant state")?.into()));
        }
        Ok(TileClass {
            dense: flag(&row["dense"], "dense")?,
            opaque: flag(&row["opaque"], "opaque")?,
            gas: row["gas"].as_str().map(str::to_owned),
            turf_flags: integer(&row["turf_flags"], "turf_flags")?,
            mineral_floor: row["mineral_floor"]
                .as_str()
                .map(|p| self.intern(p))
                .transpose()?,
            mineral_amount: row
                .get("mineral_amount")
                .map(|v| integer(v, "mineral_amount"))
                .transpose()?
                .unwrap_or(0),
            scan_state: row["scan_state"].as_str().map(str::to_owned),
            indestructible_floor: flag(&row["indestructible_floor"], "indestructible_floor")?,
            smoothing_flags: integer(&row["smoothing_flags"], "smoothing_flags")?,
            smoothing_groups: groups("smoothing_groups")?,
            can_smooth_with: groups("can_smooth_with")?,
            base_icon_state: text(&row["base_icon_state"], "base_icon_state")?.into(),
            image: 0,
            icon_variants: variants,
            ancestors: self.ancestors(path)?,
        })
    }

    pub(crate) fn decode(&mut self, input: &Value) -> Result<PlanetSpecV2> {
        let mut indices = HashMap::new();
        let mut biomes = Vec::new();
        let mut population = BTreeMap::new();
        let mut parents = BTreeMap::new();
        for row in array(&input["biomes"], "biomes")? {
            let path = text(&row["key"], "biome key")?;
            let i = u16::try_from(biomes.len()).map_err(|_| "too many biomes")?;
            if indices.insert(path, i).is_some() {
                return Err(format!("duplicate biome {path}"));
            }
            let key = self.intern(path)?;
            let mut pop_fields = BTreeMap::new();
            for &opt in spec_decode::BIOME_POP_KEYS {
                if let Some(v) = row.get(opt) {
                    pop_fields.insert(opt.to_owned(), JsonVal::Val(v));
                }
            }
            population.insert(
                key,
                spec_decode::decode_population(&mut JsonReader::new(self), pop_fields, &mut parents)?,
            );
            biomes.push(BiomeSpec {
                key,
                open: weighted(&row["open"], |p| self.intern(p))?,
                closed: weighted(&row["closed"], |p| self.intern(p))?,
            });
        }
        let matrix = |key| -> Result<Vec<Vec<u16>>> {
            array(&input[key], key)?
                .iter()
                .map(|row| {
                    array(row, key)?
                        .iter()
                        .map(|entry| {
                            let path = text(entry, key)?;
                            indices
                                .get(path)
                                .copied()
                                .ok_or_else(|| format!("unknown biome {path} in {key}"))
                        })
                        .collect()
                })
                .collect()
        };
        let ca = spec_decode::decode_ca_array(&mut JsonReader::new(self), JsonVal::Val(&input["ca"]))?;
        let mut spec = PlanetSpecV2::new(PlanetSpec {
            v: integer(&input["v"], "v")?,
            name: text(&input["name"], "name")?.into(),
            mountain_height: number(&input["mountain_height"], "mountain_height")?,
            perlin_zoom: number(&input["perlin_zoom"], "perlin_zoom")?,
            heat_shares: numbers(&input["heat_shares"], "heat_shares")?,
            cave_heat_shares: numbers(&input["cave_heat_shares"], "cave_heat_shares")?,
            humidity_shares: numbers(&input["humidity_shares"], "humidity_shares")?,
            biomes,
            ca,
            overworld: matrix("overworld")?,
            caves: matrix("caves")?,
        })?;
        spec.population = population;
        spec.structure_parents = parents;
        if let Some(ore) = input.get("ore") {
            spec.ore = spec_decode::decode_ore_v2(&mut JsonReader::new(self), JsonVal::Val(ore))?;
        }
        if let Some(ruins) = input.get("ruins") {
            spec.ruins =
                spec_decode::decode_ruin_pool(&mut JsonReader::new(self), JsonVal::Val(ruins))?;
        }
        if let Some(v) = input.get("rivers").filter(|v| !v.is_null()) {
            spec.rivers = Some(spec_decode::decode_rivers(
                &mut JsonReader::new(self),
                JsonVal::Val(v),
                spec_decode::RiverKeys::V2,
                &[],
            )?);
        }
        for (path, row) in entries(&input["tile_classes"])? {
            let id = self.intern(path)?;
            spec.tile_classes.insert(id, self.tile_class(path, row)?);
        }
        spec.dock_strip_rows = integer(&input["dock_strip_rows"], "dock_strip_rows")?;
        let mut reader = JsonReader::new(self);
        if let Some(v) = input.get("wide_docks").filter(|v| !v.is_null()) {
            spec.wide_docks = spec_decode::decode_berths(&mut reader, JsonVal::Val(v), true, 0)?;
        }
        spec_decode::decode_bands_v2(&mut reader, &mut spec.bands, JsonVal::Val(&input["bands"]))?;
        spec.smooth_areas =
            spec_decode::decode_smooth_areas(&mut reader, JsonVal::Val(&input["smooth_areas"]))?;
        if let Some(v) = input.get("level_specs").filter(|v| !v.is_null()) {
            spec_decode::decode_level_specs(&mut reader, &mut spec.level_specs, JsonVal::Val(v))?;
        }
        spec.validate()?;
        Ok(spec)
    }
}

#[derive(Clone, Copy)]
enum JsonVal<'j> {
    Val(&'j Value),
    Key(&'j str),
}

struct JsonReader<'p, 'j, 'a> {
    paths: &'p mut Paths<'a>,
    _marker: PhantomData<&'j Value>,
}

impl<'p, 'j, 'a> JsonReader<'p, 'j, 'a> {
    fn new(paths: &'p mut Paths<'a>) -> Self {
        Self {
            paths,
            _marker: PhantomData,
        }
    }

    fn as_val(v: JsonVal<'j>, key: &str) -> Result<&'j Value> {
        match v {
            JsonVal::Val(val) => Ok(val),
            JsonVal::Key(_) => Err(format!("expected JSON value for {key}")),
        }
    }

    fn as_str(v: JsonVal<'j>, key: &str) -> Result<&'j str> {
        match v {
            JsonVal::Val(val) => text(val, key),
            JsonVal::Key(s) => Ok(s),
        }
    }
}

impl<'j> SpecReader for JsonReader<'_, 'j, '_> {
    type Value = JsonVal<'j>;

    fn is_null(&self, v: JsonVal<'j>) -> bool {
        matches!(v, JsonVal::Val(val) if val.is_null())
    }

    fn text(&mut self, v: JsonVal<'j>, key: &str) -> Result<String> {
        Self::as_str(v, key).map(str::to_owned)
    }

    fn number(&mut self, v: JsonVal<'j>, key: &str) -> Result<f32> {
        number(Self::as_val(v, key)?, key)
    }

    fn uint(&mut self, v: JsonVal<'j>, key: &str, min: u32, max: u32) -> Result<u32> {
        let n: u32 = integer(Self::as_val(v, key)?, key)?;
        if !(min..=max).contains(&n) {
            return Err(format!("{key} must be an integer in {min}..={max}"));
        }
        Ok(n)
    }

    fn flag(&mut self, v: JsonVal<'j>, key: &str) -> Result<bool> {
        flag(Self::as_val(v, key)?, key)
    }

    fn list(&mut self, v: JsonVal<'j>, key: &str) -> Result<Vec<JsonVal<'j>>> {
        Ok(array(Self::as_val(v, key)?, key)?
            .iter()
            .map(JsonVal::Val)
            .collect())
    }

    fn fields(
        &mut self,
        v: JsonVal<'j>,
        required: &[&str],
        optional: &[&str],
    ) -> Result<BTreeMap<String, JsonVal<'j>>> {
        let val = Self::as_val(v, "object")?;
        let mut out = BTreeMap::new();
        for (k, entry) in entries(val)? {
            if !required.contains(&k.as_str()) && !optional.contains(&k.as_str()) {
                return Err(format!("unknown key '{k}'"));
            }
            out.insert(k.clone(), JsonVal::Val(entry));
        }
        for &req in required {
            if !out.contains_key(req) {
                return Err(format!("missing key '{req}'"));
            }
        }
        Ok(out)
    }

    fn entries(&mut self, v: JsonVal<'j>, key: &str) -> Result<Vec<(JsonVal<'j>, JsonVal<'j>)>> {
        Ok(entries(Self::as_val(v, key)?)?
            .map(|(k, val)| (JsonVal::Key(k.as_str()), JsonVal::Val(val)))
            .collect())
    }

    fn class(&mut self, v: JsonVal<'j>, _tag: u8, what: &str) -> Result<TypeId> {
        self.paths.intern(Self::as_str(v, what)?)
    }

    fn spawn(
        &mut self,
        v: JsonVal<'j>,
        parents: &mut BTreeMap<TypeId, Vec<TypeId>>,
    ) -> Result<Spawn> {
        self.paths.spawn(parents, Self::as_str(v, "spawn")?)
    }

    fn ore_pick(&mut self, v: JsonVal<'j>) -> Result<OrePick> {
        let choice = Self::as_str(v, "ore choice")?;
        let id = self.paths.intern(choice)?;
        if choice.starts_with("/turf/") {
            Ok(OrePick::SpecialTurf(id))
        } else {
            Ok(OrePick::Mineral(id))
        }
    }
}

pub(super) fn docks(v: &Value) -> Result<Vec<Site>> {
    array(v, "docks")?
        .iter()
        .map(|row| {
            Ok(Site {
                name: text(&row["name"], "dock name")?.into(),
                x: integer(&row["x"], "dock x")?,
                y: integer(&row["y"], "dock y")?,
                width: integer(&row["width"], "dock width")?,
                height: integer(&row["height"], "dock height")?,
            })
        })
        .collect()
}
