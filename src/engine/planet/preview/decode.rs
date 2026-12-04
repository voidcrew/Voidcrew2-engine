//! Resolve the version-two DM JSON export to the same worker input as the live bridge.
//! Local type IDs are sufficient: random draws use ordered weighted tickets and cell
//! coordinates. Hierarchy tests use the exported parent chains (including reparenting).
use super::super::ruins::{Candidate, Pool};
use super::super::spec::*;
use super::Site;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};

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

    fn population(
        &mut self,
        row: &Value,
        parents: &mut BTreeMap<TypeId, Vec<TypeId>>,
    ) -> Result<BiomePopulation> {
        let mut p = BiomePopulation::default();
        for (name, field) in [
            ("flora", &mut p.flora),
            ("features", &mut p.features),
            ("mobs", &mut p.mobs),
            ("dangerous", &mut p.dangerous),
        ] {
            if let Some(v) = row.get(name) {
                *field = weighted(v, |path| self.spawn(parents, path))?;
            }
        }
        if let Some(v) = row.get("megafauna") {
            p.megafauna = weighted(v, |path| self.intern(path))?;
        }
        for (key, field) in [
            ("flora_chance", &mut p.flora_chance),
            ("feature_chance", &mut p.feature_chance),
            ("mob_chance", &mut p.mob_chance),
        ] {
            if let Some(v) = row.get(key) {
                *field = number(v, key)?;
            }
        }
        Ok(p)
    }

    fn ore(&mut self, value: &Value) -> Result<OreSpec> {
        let mut ore = OreSpec::default();
        for (path, v) in entries(&value["minerals"])? {
            ore.minerals.insert(
                self.intern(path)?,
                Mineral {
                    spread_chance: integer(&v["spread_chance"], "spread_chance")?,
                    scan_state: text(&v["scan_state"], "scan_state")?.into(),
                },
            );
        }
        for (path, rows) in entries(&value["walls"])? {
            let rows = array(rows, "wall profiles")?;
            if rows.len() != 3 {
                return Err(format!("{path} needs three ore profiles"));
            }
            let mut profiles = std::array::from_fn(|_| OreProfile::default());
            for (profile, row) in profiles.iter_mut().zip(rows) {
                profile.chance = integer(&row["chance"], "ore chance")?;
                profile.choices = weighted(&row["choices"], |choice| {
                    let id = self.intern(choice)?;
                    if choice.starts_with("/turf/") {
                        Ok(OrePick::SpecialTurf(id))
                    } else {
                        Ok(OrePick::Mineral(id))
                    }
                })?;
            }
            ore.walls.insert(self.intern(path)?, profiles);
        }
        Ok(ore)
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

    fn ruins(&mut self, v: &Value) -> Result<Pool> {
        let nonnegative = |row: &Value, key| {
            let n = number(&row[key], key)?;
            if n < 0. {
                Err(format!("negative {key}"))
            } else {
                Ok(n)
            }
        };
        let mut entries = Vec::new();
        let mut seen = BTreeSet::new();
        for row in array(&v["templates"], "templates")? {
            let kind = self.id(&row["type"], "ruin type")?;
            let (width, height) = (
                integer(&row["width"], "ruin width")?,
                integer(&row["height"], "ruin height")?,
            );
            if !seen.insert(kind) || width == 0 || height == 0 {
                return Err("duplicate or empty ruin".into());
            }
            entries.push(Candidate {
                kind,
                group: text(&row["id"], "ruin id")?.into(),
                width,
                height,
                cost: nonnegative(row, "cost")?,
                minerals: nonnegative(row, "mineral_cost")?,
                weight: nonnegative(row, "weight")?,
                duplicates: flag(&row["duplicates"], "duplicates")?,
                forced: flag(&row["forced"], "forced")?,
                unpickable: flag(&row["unpickable"], "unpickable")?,
                exclude: self.ids(&row["exclude"], "exclude")?,
                linked: self.ids(&row["linked"], "linked")?,
            });
        }
        if entries
            .iter()
            .flat_map(|r| &r.linked)
            .any(|id| !seen.contains(id))
        {
            return Err("linked ruin missing from templates".into());
        }
        Ok(Pool {
            budget: nonnegative(v, "budget")?,
            minerals: nonnegative(v, "mineral_budget")?,
            entries,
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
            population.insert(key, self.population(row, &mut parents)?);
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
        let [closed, iterations, birth, death] = array(&input["ca"], "ca")? else {
            return Err("ca requires four values".into());
        };
        let mut spec = PlanetSpecV2::new(PlanetSpec {
            v: integer(&input["v"], "v")?,
            name: text(&input["name"], "name")?.into(),
            mountain_height: number(&input["mountain_height"], "mountain_height")?,
            perlin_zoom: number(&input["perlin_zoom"], "perlin_zoom")?,
            heat_shares: numbers(&input["heat_shares"], "heat_shares")?,
            cave_heat_shares: numbers(&input["cave_heat_shares"], "cave_heat_shares")?,
            humidity_shares: numbers(&input["humidity_shares"], "humidity_shares")?,
            biomes,
            ca: CaParams {
                initial_closed_chance: integer(closed, "closed chance")?,
                iterations: integer(iterations, "iterations")?,
                birth_limit: integer(birth, "birth limit")?,
                death_limit: integer(death, "death limit")?,
            },
            overworld: matrix("overworld")?,
            caves: matrix("caves")?,
        })?;
        spec.population = population;
        spec.structure_parents = parents;
        if let Some(ore) = input.get("ore") {
            spec.ore = self.ore(ore)?;
        }
        if let Some(ruins) = input.get("ruins") {
            spec.ruins = self.ruins(ruins)?;
        }
        if let Some(v) = input.get("rivers").filter(|v| !v.is_null()) {
            spec.rivers = Some(RiverSpec {
                turf_type: self.id(&v["turf_type"], "river turf")?,
                node_count: integer(&v["node_count"], "node count")?,
                spread_chance: number(&v["spread_chance"], "spread chance")?,
                spread_loss: number(&v["spread_loss"], "spread loss")?,
                detour_chance: number(&v["detour_chance"], "detour chance")?,
                biomes: v
                    .get("biomes")
                    .filter(|v| !v.is_null())
                    .map(|v| self.ids(v, "river biomes"))
                    .transpose()?,
            });
        }
        for (path, row) in entries(&input["tile_classes"])? {
            let id = self.intern(path)?;
            spec.tile_classes.insert(id, self.tile_class(path, row)?);
        }
        spec.dock_strip_rows = integer(&input["dock_strip_rows"], "dock_strip_rows")?;
        if let Some(v) = input.get("wide_docks").filter(|v| !v.is_null()) {
            spec.wide_docks = docks(v)?
                .into_iter()
                .map(|s| emit::Rect {
                    x: s.x,
                    y: s.y,
                    width: s.width,
                    height: s.height,
                })
                .collect();
        }
        let rows = array(&input["bands"], "bands")?;
        if rows.len() != 3 {
            return Err("bands requires three entries".into());
        }
        for (band, row) in spec.bands.iter_mut().zip(rows) {
            band.mob_chance_mult = number(&row["mob_chance_mult"], "mob_chance_mult")?;
            band.mob_upgrade_prob = number(&row["mob_upgrade_prob"], "mob_upgrade_prob")?;
            band.spawner_budget = integer(&row["spawner_budget"], "spawner_budget")?;
            band.anomaly_budget = integer(&row["anomaly_budget"], "anomaly_budget")?;
            band.megafauna_allowed = flag(&row["megafauna_allowed"], "megafauna_allowed")?;
            band.anomalies = weighted(&row["anomalies"], |p| self.intern(p))?;
        }
        let rows = array(&input["smooth_areas"], "smooth_areas")?;
        if rows.len() != 2 {
            return Err("smooth_areas requires two entries".into());
        }
        for (area, row) in spec.smooth_areas.iter_mut().zip(rows) {
            if !row.is_null() {
                let keys = array(row, "smooth_areas row")?
                    .iter()
                    .map(|v| integer::<u8>(v, "area key"))
                    .collect::<Result<Vec<_>>>()?;
                if keys.iter().any(|&k| k > 1) {
                    return Err("area keys must be zero or one".into());
                }
                *area = Some(keys);
            }
        }
        if let Some(v) = input.get("level_specs").filter(|v| !v.is_null()) {
            let rows = array(v, "level_specs")?;
            if rows.len() > spec.level_specs.len() {
                return Err("at most three level specs are supported".into());
            }
            for (s, row) in spec.level_specs.iter_mut().zip(rows) {
                if let Some(v) = row.get("cave_only") {
                    s.cave_only = flag(v, "cave_only")?;
                }
                if let Some(v) = row.get("rivers") {
                    s.rivers = flag(v, "rivers")?;
                }
                if let Some(v) = row.get("initial_closed_chance") {
                    s.initial_closed_chance = integer(v, "initial_closed_chance")?;
                }
                if let Some(v) = row.get("dock_strip_rows") {
                    s.dock_strip_rows = Some(integer(v, "dock_strip_rows")?);
                }
                if let Some(v) = row.get("links_down") {
                    s.links_down = integer(v, "links_down")?;
                }
                if let Some(v) = row.get("link_spacing") {
                    s.link_spacing = integer(v, "link_spacing")?;
                }
                s.link_type = row["link_type"]
                    .as_str()
                    .map(|p| self.intern(p))
                    .transpose()?;
                s.landing_turf = row["landing_turf"]
                    .as_str()
                    .map(|p| self.intern(p))
                    .transpose()?;
            }
        }
        spec.validate()?;
        Ok(spec)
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
