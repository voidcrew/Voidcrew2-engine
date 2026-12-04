pub(crate) type TypeId = u32;

pub(crate) const CLASSIC_SURFACE_AREA: usize = 255 * 255;

#[derive(Clone)]
pub(crate) struct CaParams {
    pub initial_closed_chance: u8,
    pub iterations: u8,
    pub birth_limit: u8,
    pub death_limit: u8,
}

#[derive(Clone)]
pub(crate) struct BiomeSpec {
    pub key: TypeId,
    pub open: Vec<(TypeId, u32)>,
    pub closed: Vec<(TypeId, u32)>,
}

#[derive(Clone)]
pub(crate) struct PlanetSpec {
    pub v: u32,
    pub name: String,
    pub mountain_height: f32,
    pub perlin_zoom: f32,
    pub heat_shares: Vec<f32>,
    pub cave_heat_shares: Vec<f32>,
    pub humidity_shares: Vec<f32>,
    pub ca: CaParams,
    pub biomes: Vec<BiomeSpec>,
    pub overworld: Vec<Vec<u16>>,
    pub caves: Vec<Vec<u16>>,
}

#[derive(Clone)]
pub(crate) struct GenParams {
    pub levels: u8,
    pub seed: u64,
    pub width: u16,
    pub height: u16,
    pub band: u8,
}

pub(crate) const AREA_SURFACE: u8 = 0;
pub(crate) const AREA_CAVE: u8 = 1;

#[derive(Clone, Debug)]
pub(crate) struct LevelResult {
    pub width: u16,
    pub height: u16,
    /// All three columns use y * width + x, starting at the lower-left corner.
    pub turf: Vec<TypeId>,
    pub area: Vec<u8>,
    pub biome: Vec<u16>,
}

#[cfg(test)]
pub(crate) struct PlanetResult {
    pub levels: Vec<LevelResult>,
    pub hash: u64,
    pub gen_micros: u64,
}

// V2 carries the terrain inputs (the fields of PlanetSpec) and the stage-two tables. The bridge
// resolves paths, inherited type properties and DM list order once, while it still has access
// to the VM.
use std::collections::{BTreeMap, BTreeSet};

#[path = "decode.rs"]
pub(crate) mod decode;
#[path = "emit.rs"]
pub(crate) mod emit;
#[path = "levels.rs"]
pub(crate) mod levels;
#[path = "ore.rs"]
pub(crate) mod ore;
#[path = "populate.rs"]
pub(crate) mod populate;
#[path = "rivers.rs"]
pub(crate) mod rivers;
#[path = "smooth.rs"]
pub(crate) mod smooth;

pub(crate) type Weighted<T> = Vec<(T, u32)>;
pub(crate) const NO_LAVA_GEN: u32 = 1 << 3;
pub(crate) const NO_RUINS: u32 = 1 << 4;
pub(crate) const BLOCK_FLORA_FEATURES: u32 = 1 << 8;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TileClass {
    pub dense: bool,
    pub opaque: bool,
    /// None means this tile cannot hold air. An empty mix may still hold air.
    pub gas: Option<String>,
    pub turf_flags: u32,
    pub mineral_floor: Option<TypeId>,
    pub mineral_amount: u8,
    pub scan_state: Option<String>,
    pub indestructible_floor: bool,
    pub smoothing_flags: u8,
    pub smoothing_groups: Vec<i32>,
    pub can_smooth_with: Vec<i32>,
    pub base_icon_state: String,
    /// Zero is an uncertified image and requires eager initialization.
    pub image: u16,
    /// Equal-weight (image id, icon state) alternatives to the base appearance.
    pub icon_variants: Vec<(u16, String)>,
    /// Ancestor class IDs used by the river's istype(floor) test.
    pub ancestors: Vec<TypeId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OrePick {
    Mineral(TypeId),
    SpecialTurf(TypeId),
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct OreProfile {
    pub chance: u8,
    pub choices: Weighted<OrePick>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Mineral {
    pub spread_chance: u8,
    pub scan_state: String,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct OreSpec {
    /// Only classes registered here are plain random rock. Entries are already
    /// resolved for green, yellow and red, including authored special veins.
    pub walls: BTreeMap<TypeId, [OreProfile; 3]>,
    pub minerals: BTreeMap<TypeId, Mineral>,
}

impl OreSpec {
    pub(crate) fn special_turfs(&self, band: u8) -> BTreeSet<TypeId> {
        self.walls
            .values()
            .flat_map(|profiles| &profiles[usize::from(band)].choices)
            .filter_map(|&(pick, _)| match pick {
                OrePick::SpecialTurf(id) => Some(id),
                OrePick::Mineral(_) => None,
            })
            .collect()
    }
}

#[derive(Clone, PartialEq)]
pub(crate) struct RiverSpec {
    pub turf_type: TypeId,
    pub node_count: u8,
    pub spread_chance: f32,
    pub spread_loss: f32,
    pub detour_chance: f32,
    /// Biome type IDs. None allows all, Some(empty) allows none.
    pub biomes: Option<Vec<TypeId>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Spawn {
    Type(TypeId),
    Structure(TypeId),
    Spawner(TypeId),
    Ladder(TypeId),
    Megafauna,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BiomePopulation {
    pub flora: Weighted<Spawn>,
    pub features: Weighted<Spawn>,
    pub mobs: Weighted<Spawn>,
    pub dangerous: Weighted<Spawn>,
    pub megafauna: Weighted<TypeId>,
    pub flora_chance: f32,
    pub feature_chance: f32,
    pub mob_chance: f32,
}

impl Default for BiomePopulation {
    fn default() -> Self {
        Self {
            flora: vec![],
            features: vec![],
            mobs: vec![],
            dangerous: vec![],
            megafauna: vec![],
            flora_chance: 2.,
            feature_chance: 0.1,
            mob_chance: 6.,
        }
    }
}

#[derive(Clone, PartialEq)]
pub(crate) struct ZoneBand {
    pub mob_chance_mult: f32,
    pub mob_upgrade_prob: f32,
    pub spawner_budget: u16,
    pub anomaly_budget: u16,
    pub megafauna_allowed: bool,
    pub anomalies: Weighted<TypeId>,
}

impl ZoneBand {
    pub(crate) fn defaults() -> [Self; 3] {
        std::array::from_fn(|i| Self {
            mob_chance_mult: [1., 1.3, 1.6][i],
            mob_upgrade_prob: [0., 20., 40.][i],
            spawner_budget: 3,
            anomaly_budget: 1 + i as u16,
            megafauna_allowed: i != 0,
            anomalies: vec![],
        })
    }
}

pub(crate) struct PlanetSpecV2 {
    pub(crate) terrain: PlanetSpec,
    pub ruins: super::ruins::Pool,
    pub level_specs: [levels::LevelSpec; 3],
    /// Per-biome v2 keys, indexed by the corresponding BiomeSpec.key.
    pub population: BTreeMap<TypeId, BiomePopulation>,
    pub ore: OreSpec,
    pub rivers: Option<RiverSpec>,
    pub tile_classes: BTreeMap<TypeId, TileClass>,
    pub bands: [ZoneBand; 3],
    pub dock_strip_rows: u16,
    /// Ship footprints in surface-local coordinates, prepared only on wide planets.
    pub wide_docks: Vec<emit::Rect>,
    /// Resolved DM hierarchy for istype(existing_structure, picked_feature).
    pub structure_parents: BTreeMap<TypeId, Vec<TypeId>>,
    /// For each home area, optional accepted neighbour keys for smoothing.
    pub smooth_areas: [Option<Vec<u8>>; 2],
}

/// Classic recipe context fields: no `PlanetSpec` or placeholder climate constants.
pub(crate) struct ClassicSpec {
    pub biomes: Vec<BiomeSpec>,
    pub level_specs: [levels::LevelSpec; 3],
    pub population: BTreeMap<TypeId, BiomePopulation>,
    pub ore: OreSpec,
    pub rivers: Option<RiverSpec>,
    pub tile_classes: BTreeMap<TypeId, TileClass>,
    pub bands: [ZoneBand; 3],
    pub structure_parents: BTreeMap<TypeId, Vec<TypeId>>,
    pub smooth_areas: [Option<Vec<u8>>; 2],
}

/// Borrowed view shared by v2 `PlanetSpecV2` and classic recipes (`ClassicSpec`).
#[derive(Clone, Copy)]
pub(crate) struct ClassicView<'a> {
    pub biomes: &'a [BiomeSpec],
    pub population: &'a BTreeMap<TypeId, BiomePopulation>,
    pub ore: &'a OreSpec,
    pub rivers: Option<&'a RiverSpec>,
    pub tile_classes: &'a BTreeMap<TypeId, TileClass>,
    pub bands: &'a [ZoneBand; 3],
    pub structure_parents: &'a BTreeMap<TypeId, Vec<TypeId>>,
    pub smooth_areas: &'a [Option<Vec<u8>>; 2],
}

impl<'a> ClassicView<'a> {
    pub(crate) fn with_rivers(mut self, rivers: Option<&'a RiverSpec>) -> Self {
        self.rivers = rivers;
        self
    }

    pub(crate) fn density(&self, id: TypeId) -> Option<bool> {
        self.tile_classes
            .get(&id)
            .map(|class| class.dense)
            .or_else(|| {
                if self
                    .biomes
                    .iter()
                    .any(|b| b.closed.iter().any(|x| x.0 == id))
                {
                    Some(true)
                } else if self.biomes.iter().any(|b| b.open.iter().any(|x| x.0 == id)) {
                    Some(false)
                } else {
                    None
                }
            })
    }

    pub(crate) fn validate_level_specs(
        &self,
        level_specs: &[levels::LevelSpec; 3],
    ) -> Result<(), String> {
        for settings in level_specs {
            settings.validate(*self)?;
        }
        Ok(())
    }

    pub(crate) fn validate_bands(&self, bands: &[ZoneBand; 3]) -> Result<(), String> {
        for band in bands {
            if !band.mob_chance_mult.is_finite()
                || band.mob_chance_mult < 0.
                || !(0.0..=100.0).contains(&band.mob_upgrade_prob)
            {
                return Err("invalid bands mob multiplier or upgrade probability".into());
            }
            weights(&band.anomalies)?;
        }
        Ok(())
    }

    pub(crate) fn validate_ore(&self, ore: &OreSpec) -> Result<(), String> {
        for (wall, profiles) in &ore.walls {
            if self.density(*wall) == Some(false) {
                return Err(format!("ore wall {wall} must be plain dense rock"));
            }
            for profile in profiles {
                if profile.chance > 100 || (profile.chance != 0 && profile.choices.is_empty()) {
                    return Err("invalid ore chance or missing ore choices".into());
                }
                weights(&profile.choices)?;
                for &(choice, _) in &profile.choices {
                    if let OrePick::Mineral(id) = choice
                        && !ore.minerals.contains_key(&id)
                    {
                        return Err(format!("missing ore mineral {id}"));
                    }
                    if let OrePick::SpecialTurf(id) = choice
                        && ore.walls.contains_key(&id)
                    {
                        return Err(format!("special turf {id} is registered as plain ore rock"));
                    }
                }
            }
        }
        if ore.minerals.values().any(|m| m.spread_chance > 100) {
            return Err("invalid ore spread chance".into());
        }
        Ok(())
    }

    pub(crate) fn validate_rivers(&self, r: &RiverSpec) -> Result<(), String> {
        let biome_exists = |id| self.biomes.iter().any(|b| b.key == id);
        if !(2..=12).contains(&r.node_count)
            || !(0.0..=40.0).contains(&r.spread_chance)
            || !(10.0..=100.0).contains(&r.spread_loss)
            || !(0.0..=60.0).contains(&r.detour_chance)
            || r.biomes.iter().flatten().any(|id| !biome_exists(*id))
            || self.density(r.turf_type) == Some(true)
        {
            return Err("invalid rivers settings, biome filter or river turf".into());
        }
        Ok(())
    }

    pub(crate) fn validate_core(&self, level_specs: &[levels::LevelSpec; 3]) -> Result<(), String> {
        self.validate_level_specs(level_specs)?;
        let biome_exists = |id| self.biomes.iter().any(|b| b.key == id);
        for (id, pop) in self.population {
            if !biome_exists(*id) {
                return Err(format!("population references missing biome {id}"));
            }
            for (chance, list) in [
                (pop.flora_chance, &pop.flora),
                (pop.feature_chance, &pop.features),
                (pop.mob_chance, &pop.mobs),
            ] {
                if !(0.0..=100.0).contains(&chance) {
                    return Err("population chance must be in 0..=100".into());
                }
                weights(list)?;
            }
            weights(&pop.dangerous)?;
            weights(&pop.megafauna)?;
            if pop
                .flora
                .iter()
                .chain(&pop.features)
                .chain(&pop.dangerous)
                .any(|(pick, _)| *pick == Spawn::Megafauna)
            {
                return Err("megafauna sentinel is only valid in mobs".into());
            }
        }
        self.validate_bands(self.bands)?;
        for class in self.tile_classes.values() {
            if class.icon_variants.len() > usize::from(u16::MAX) {
                return Err("too many icon variants for u16".into());
            }
        }
        // The class export is optional. Infer only classes actually named in
        // the base recipe; a global ore table may include other planets' walls.
        self.validate_ore(self.ore)?;
        if let Some(r) = self.rivers {
            self.validate_rivers(r)?;
        }
        Ok(())
    }
}

impl<'a> From<&'a PlanetSpecV2> for ClassicView<'a> {
    fn from(spec: &'a PlanetSpecV2) -> Self {
        Self {
            biomes: &spec.terrain.biomes,
            population: &spec.population,
            ore: &spec.ore,
            rivers: spec.rivers.as_ref(),
            tile_classes: &spec.tile_classes,
            bands: &spec.bands,
            structure_parents: &spec.structure_parents,
            smooth_areas: &spec.smooth_areas,
        }
    }
}

impl<'a> From<&'a ClassicSpec> for ClassicView<'a> {
    fn from(spec: &'a ClassicSpec) -> Self {
        Self {
            biomes: &spec.biomes,
            population: &spec.population,
            ore: &spec.ore,
            rivers: spec.rivers.as_ref(),
            tile_classes: &spec.tile_classes,
            bands: &spec.bands,
            structure_parents: &spec.structure_parents,
            smooth_areas: &spec.smooth_areas,
        }
    }
}

impl ClassicSpec {
    pub(crate) fn view(&self) -> ClassicView<'_> {
        ClassicView::from(self)
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        self.view().validate_core(&self.level_specs)
    }
}

impl PlanetSpecV2 {
    /// Takes ownership of the common fields as exported with v=2. The terrain checks in
    /// `gen::validate` still expect v=1, so the inner recipe is relabelled before them.
    pub(crate) fn new(mut terrain: PlanetSpec) -> Result<Self, String> {
        if terrain.v != 2 {
            return Err(format!("expected planet spec version 2, got {}", terrain.v));
        }
        terrain.v = 1;
        super::r#gen::validate(&terrain)?;
        Ok(Self {
            level_specs: levels::defaults(&terrain),
            terrain,
            ruins: Default::default(),
            population: BTreeMap::new(),
            ore: OreSpec::default(),
            rivers: None,
            tile_classes: BTreeMap::new(),
            dock_strip_rows: 0,
            wide_docks: Vec::new(),
            structure_parents: BTreeMap::new(),
            smooth_areas: [None, None],
            bands: ZoneBand::defaults(),
        })
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        ClassicView::from(self).validate_core(&self.level_specs)
    }
}

fn weights<T>(list: &Weighted<T>) -> Result<(), String> {
    if list.iter().any(|x| x.1 == 0) {
        return Err("weighted entry has zero weight".into());
    }
    Ok(())
}
