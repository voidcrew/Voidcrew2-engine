//! Native systems owned by one VM.

pub(crate) mod bridge;
pub(crate) mod error_codes;
mod air;
mod ai_sense;
mod level_path;
mod census;
mod hull;
mod hull_lighting;
mod aerial;
pub(crate) mod jobs;
pub(crate) mod lighting;
pub(crate) mod level;
pub(crate) mod metrics;
pub(crate) mod memory;
pub(crate) mod park;
pub(crate) mod phase;
pub(crate) mod planet;
pub(crate) mod probe;
pub(crate) mod random;
pub(crate) mod recipe;
#[path = "recipe/bridge.rs"]
pub(crate) mod recipe_bridge;
pub(crate) mod report;
pub(crate) mod template;
pub(crate) mod vars;
pub(crate) mod world_read;

use bridge::BridgeEntry;

pub(crate) struct Engine {
    air: air::Air,
    ai_sense: ai_sense::State,
    level_path: level_path::State,
    pub(crate) bands: level::bridge::Sessions,
    pub(crate) jobs: jobs::JobSystem,
    pub(crate) planet: planet::Registry,
    pub(crate) recipes: std::cell::RefCell<recipe::Registry<recipe_bridge::Definition>>,
    pub(crate) templates: template::spawn::Registry,
    pub(crate) bridge: bridge::Bridge,
    pub(crate) light_neighbors: std::cell::OnceCell<lighting::NeighborFields>,
    pub(crate) probe: probe::Probe,
    /// Native paths that declined or switched off, and why (`report`).
    pub(crate) report: std::cell::RefCell<report::Report>,
}

impl Engine {
    pub(crate) fn new(workers: usize) -> Self {
        Self {
            air: Default::default(),
            ai_sense: Default::default(),
            level_path: Default::default(),
            bands: Default::default(),
            jobs: jobs::JobSystem::new(workers),
            planet: planet::Registry::default(),
            recipes: Default::default(),
            templates: Default::default(),
            bridge: bridge::Bridge::from_env(),
            light_neighbors: Default::default(),
            probe: probe::Probe::default(),
            report: Default::default(),
        }
    }
}

struct System {
    name: &'static str,
    version: u32,
    entries: fn() -> &'static [BridgeEntry],
}

// Register an implemented system here to expose its functions and capability together.
const SYSTEMS: &[System] = &[System {
    name: "air",
    version: 1,
    entries: air::entries,
}, System {
    name: "level_path",
    version: 1,
    entries: level_path::entries,
}, System {
    name: "level_sense",
    version: 1,
    entries: ai_sense::entries,
}, System {
    name: "core",
    version: 1,
    entries: bridge::bridge_entries,
}, System {
    name: "job",
    version: 1,
    entries: jobs::bridge_entries,
}, System {
    name: "aerial_image",
    version: 1,
    entries: aerial::entries,
}, System {
    name: "hull_transfer",
    version: 1,
    entries: hull::entries,
}, System {
    name: "hull_lighting",
    version: 1,
    entries: hull_lighting::entries,
}, System {
    name: "census",
    version: 2,
    entries: census::entries,
}, System {
    name: "recipe",
    version: 1,
    entries: recipe_bridge::entries,
}, System {
    name: "planet",
    version: 2,
    entries: planet::bridge::bridge_entries,
}, System {
    name: "probe",
    version: 1,
    entries: probe::bridge_entries,
}, System {
    name: "level",
    version: 3,
    entries: level::bridge::entries,
}, System {
    name: "vars",
    version: 1,
    entries: vars::bridge_entries,
}, System {
    name: "ruin",
    version: 1,
    entries: template::spawn::entries,
}, System {
    name: "lighting",
    version: 2,
    entries: lighting::bridge::entries,
}];

pub(crate) fn system_versions() -> Vec<(&'static str, u32)> {
    let disabled = std::env::var("RUSTYOND_BRIDGE_DISABLE").unwrap_or_default();
    SYSTEMS
        .iter()
        .filter(|s| !disabled.split(',').any(|name| name.trim() == s.name))
        .map(|s| (s.name, s.version))
        .collect()
}
