//! The worker builds a row-major rectangle with local class, area and look palettes.
pub(crate) use crate::engine::tiles::{Cell, Proto};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct LookKey {
    pub class: u32,
    pub image: u16,
    pub junction: u8,
    pub variant: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ColumnData {
    pub name: &'static str,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LevelData {
    pub width: u16,
    pub height: u16,
    pub classes: Vec<u32>,
    pub area_keys: Vec<u8>,
    pub looks: Vec<LookKey>,
    pub cells: Vec<Cell>,
    pub columns: Vec<ColumnData>,
}

#[derive(Debug)]
pub(crate) struct InstallStats {
    pub tiles: usize,
    /// Row-major offsets and class ids to initialize on the VM thread.
    pub eager: Vec<(u32, u32)>,
    pub objects: usize,
    pub area_tiles: std::collections::BTreeMap<u32, u32>,
    pub ms: f64,
}

#[derive(Debug)]
pub(crate) struct ReleaseStats {
    pub tiles: usize,
    pub freed_bytes: usize,
    pub ms: f64,
}
