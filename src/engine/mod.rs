//! Native systems owned by one VM.

pub(crate) mod bridge;
pub(crate) mod error_codes;
mod census;
pub(crate) mod handover;
mod hull;
mod hull_lighting;
mod aerial;
pub(crate) mod grid;
pub(crate) mod jobs;
pub(crate) mod lighting;
pub(crate) mod liquids;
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
pub(crate) mod signals;
pub(crate) mod template;
pub(crate) mod vars;
pub(crate) mod world_read;

use bridge::BridgeEntry;
use std::collections::HashSet;
use std::sync::OnceLock;

#[cfg(test)]
std::thread_local! {
    static DISABLED_FOR_TEST: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

/// Compare a synchronous fixture with the process default and its rollback
/// path without changing process-wide environment variables during cargo test.
#[cfg(test)]
pub(crate) fn with_feature_disabled<R>(feature: &'static str, run: impl FnOnce() -> R) -> R {
    struct Restore(Option<&'static str>);
    impl Drop for Restore {
        fn drop(&mut self) { DISABLED_FOR_TEST.set(self.0); }
    }
    let _restore = Restore(DISABLED_FOR_TEST.replace(Some(feature)));
    run()
}

/// Shared comma-separated rollback switch matching DM's `RUSTDREAM_DISABLE`.
/// Accepts `"all"` or individual lowercased feature names.
pub(crate) fn rustdream_disabled(name: &str) -> bool {
    #[cfg(test)]
    if DISABLED_FOR_TEST.get() == Some(name) {
        return true;
    }
    static DISABLED: OnceLock<HashSet<String>> = OnceLock::new();
    let set = DISABLED.get_or_init(|| {
        std::env::var("RUSTDREAM_DISABLE")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect()
    });
    set.contains("all") || set.contains(name)
}

pub(crate) struct Engine {
    pub(crate) bands: level::bridge::Sessions,
    pub(crate) jobs: jobs::JobSystem,
    pub(crate) planet: planet::Registry,
    pub(crate) recipes: std::cell::RefCell<recipe::Registry<recipe_bridge::Definition>>,
    pub(crate) templates: template::spawn::Registry,
    pub(crate) bridge: bridge::Bridge,
    pub(crate) handover: handover::Handover,
    pub(crate) light_neighbors: std::cell::OnceCell<lighting::NeighborFields>,
    pub(crate) probe: probe::Probe,
    pub(crate) signals: signals::Signals,
    /// Native paths that declined or switched off, and why (`report`).
    pub(crate) report: std::cell::RefCell<report::Report>,
}

impl Engine {
    pub(crate) fn new(workers: usize) -> Self {
        Self {
            bands: Default::default(),
            jobs: jobs::JobSystem::new(workers),
            planet: planet::Registry::default(),
            recipes: Default::default(),
            templates: Default::default(),
            bridge: bridge::Bridge::from_env(),
            handover: Default::default(),
            light_neighbors: Default::default(),
            probe: probe::Probe::default(),
            signals: Default::default(),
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
    name: "grid",
    version: 2,
    entries: grid::bridge_entries,
}, System {
    name: "lighting",
    version: 2,
    entries: lighting::bridge::entries,
}, System {
    name: "liquids",
    version: 1,
    entries: liquids::bridge::entries,
}, System {
    name: "signals",
    version: 1,
    entries: signals::entries,
}, System {
    name: "handover",
    version: 6,
    entries: handover::entries,
}];

pub(crate) fn system_versions() -> Vec<(&'static str, u32)> {
    let disabled = std::env::var("RUSTYOND_BRIDGE_DISABLE").unwrap_or_default();
    SYSTEMS
        .iter()
        .filter(|s| !disabled.split(',').any(|name| name.trim() == s.name))
        .map(|s| (s.name, s.version))
        .collect()
}
