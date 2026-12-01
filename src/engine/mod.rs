//! Native systems owned by one VM.

pub(crate) mod bridge;
pub(crate) mod jobs;
pub(crate) mod metrics;
pub(crate) mod template; // Temporary WP-40 wiring until WP-41 consumes the parser.

use bridge::BridgeEntry;

pub(crate) struct Engine {
    pub(crate) jobs: jobs::JobSystem,
    pub(crate) bridge: bridge::Bridge,
}

impl Engine {
    pub(crate) fn new() -> Self {
        Self {
            jobs: jobs::JobSystem,
            bridge: bridge::Bridge::from_env(),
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
    name: "core",
    version: 1,
    entries: bridge::bridge_entries,
}];

pub(crate) fn system_versions() -> Vec<(&'static str, u32)> {
    let disabled = std::env::var("RUSTYOND_BRIDGE_DISABLE").unwrap_or_default();
    SYSTEMS
        .iter()
        .filter(|s| !disabled.split(',').any(|name| name.trim() == s.name))
        .map(|s| (s.name, s.version))
        .collect()
}
