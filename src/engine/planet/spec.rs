pub(crate) type TypeId = u32;

pub(crate) struct CaParams {
    pub initial_closed_chance: u8,
    pub iterations: u8,
    pub birth_limit: u8,
    pub death_limit: u8,
}

pub(crate) struct BiomeSpec {
    pub key: TypeId,
    pub open: Vec<(TypeId, u32)>,
    pub closed: Vec<(TypeId, u32)>,
}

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

pub(crate) struct GenParams {
    pub seed: u64,
    pub width: u16,
    pub height: u16,
    pub band: u8,
}

pub(crate) const AREA_SURFACE: u8 = 0;
pub(crate) const AREA_CAVE: u8 = 1;

pub(crate) struct LevelResult {
    pub width: u16,
    pub height: u16,
    /// All three columns use y * width + x, starting at the lower-left corner.
    pub turf: Vec<TypeId>,
    pub area: Vec<u8>,
    pub biome: Vec<u16>,
}

pub(crate) struct PlanetResult {
    pub levels: Vec<LevelResult>,
    pub hash: u64,
    pub gen_micros: u64,
}
