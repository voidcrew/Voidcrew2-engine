//! Caller-supplied grids and ordered point lists, owned by one job across all attempts.
use super::{
    doc::{Action, Grid, Names, Node, Recipe},
    seam::{Layers, Level, ListId, Site},
};
use std::collections::BTreeMap;

#[derive(Default, Hash)]
pub(crate) struct Inputs(BTreeMap<String, LevelInputs>);

#[derive(Default, Hash)]
struct LevelInputs {
    grids: BTreeMap<String, Vec<u32>>,
    sites: BTreeMap<String, Vec<u32>>,
}

impl Inputs {
    /// Only the small dictionaries need key lookups. Leaf arrays are copied in bulk.
    /// Both transports use the same nesting, integer representation and snapshot budget.
    pub fn decode<T>(
        root: T,
        named: impl Fn(T) -> Result<Vec<(String, T)>, String>,
        numbers: impl Fn(T, usize) -> Result<Vec<u32>, String>,
    ) -> Result<Self, String> {
        let mut budget = (64 << 20) / size_of::<u32>();
        let mut read = |value, path: &str| -> Result<Vec<u32>, String> {
            let row = numbers(value, budget).map_err(|e| format!("inputs.{path}: {e}"))?;
            budget = budget
                .checked_sub(row.len())
                .ok_or("input snapshot exceeds 64 MiB")?;
            Ok(row)
        };
        let mut levels = BTreeMap::new();
        for (level, row) in named(root)? {
            let mut input = LevelInputs::default();
            for (name, value) in named(row)? {
                if name == "sites" {
                    for (site, points) in named(value)? {
                        let points = read(points, &format!("{level}.sites.{site}"))?;
                        input.sites.insert(site, points);
                    }
                } else {
                    let grid = read(value, &format!("{level}.{name}"))?;
                    input.grids.insert(name, grid);
                }
            }
            levels.insert(level, input);
        }
        Ok(Self(levels))
    }

    pub fn from_file_node(node: &Node) -> Result<Self, String> {
        Self::decode(
            node,
            |v| Ok(v.entries()?.map(|(k, v)| (k.clone(), v)).collect()),
            |v, limit| {
                let row = v.list()?;
                if row.len() > limit {
                    return Err("input snapshot exceeds 64 MiB".into());
                }
                row.iter().map(|v| v.integer(u32::MAX)).collect()
            },
        )
    }

    pub fn bytes(&self) -> usize {
        self.0
            .values()
            .flat_map(|l| l.grids.values().chain(l.sites.values()))
            .map(|a| a.len() * size_of::<u32>())
            .sum()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// A misspelled or stale input must not silently produce a default terrain grid.
    pub fn check_keys(&self, recipe: &Recipe) -> Result<(), String> {
        for (level, row) in &self.0 {
            let id = recipe.names.level(level)?;
            let stages = recipe.stages.iter().filter_map(|step| match &step.action {
                Action::Input(input) if input.level == id => Some(input),
                _ => None,
            });
            if stages.clone().next().is_none() {
                return Err(format!("inputs.{level}: no input stage"));
            }
            for grid in row.grids.keys() {
                if !stages.clone().any(|s| s.name == *grid) {
                    return Err(format!("inputs.{level}: undeclared grid '{grid}'"));
                }
            }
            for site in row.sites.keys() {
                if !stages
                    .clone()
                    .any(|s| s.sites.iter().any(|&i| recipe.names.sites[i] == *site))
                {
                    return Err(format!("inputs.{level}: undeclared site list '{site}'"));
                }
            }
        }
        Ok(())
    }
}

pub(crate) struct Input {
    level: Level,
    name: String,
    grid: Grid,
    sites: Vec<ListId>,
}

impl Input {
    pub fn decode(stage: &Node, names: &Names) -> Result<Self, String> {
        stage.keys(&["stage", "level", "grid", "sites", "when"])?;
        let level = names.level(stage.named("level")?)?;
        let name = stage.named("grid")?;
        if name == "sites" {
            return Err("grid name 'sites' is reserved for point lists".into());
        }
        let grid = names.grid(Some(level), name)?;
        let mut sites = Vec::new();
        if let Some(items) = stage.get("sites") {
            for value in items.list()? {
                let name = value.text()?;
                let site = names.site(name)?;
                if sites.contains(&site) {
                    return Err(format!("duplicate site list '{name}'"));
                }
                sites.push(site);
            }
        }
        Ok(Self {
            level,
            name: name.into(),
            grid,
            sites,
        })
    }

    pub fn bind(&self, layers: &mut Layers, names: &Names, input: &Inputs) -> Result<(), String> {
        let level = &names.levels[self.level as usize];
        let supplied = input
            .0
            .get(level)
            .ok_or_else(|| format!("missing input level '{level}'"))?;
        let grid = supplied
            .grids
            .get(&self.name)
            .ok_or_else(|| format!("missing input grid '{level}.{}'", self.name))?;
        let (w, h) = layers.size();
        let cells = usize::from(w) * usize::from(h);
        if grid.len() != cells {
            return Err(format!(
                "{level}.{}: expected {cells} cells, got {}",
                self.name,
                grid.len()
            ));
        }
        let max = match self.grid {
            Grid::Kind(l) => names.kinds[l as usize].len() as u32 - 1,
            Grid::Mask(_) => 1,
            Grid::Tag(i) => names.tag_values[i].len() as u32 - 1,
            Grid::Field(_) => u32::from(u16::MAX),
        };
        if let Some((i, value)) = grid.iter().enumerate().find(|(_, v)| **v > max) {
            return Err(format!(
                "{level}.{} cell {}: {value} outside 0..{max}",
                self.name,
                i + 1
            ));
        }
        match self.grid {
            Grid::Kind(l) => layers
                .kinds_mut(l)
                .iter_mut()
                .zip(grid)
                .for_each(|(out, &v)| *out = v as u16),
            Grid::Field(i) => layers
                .field_mut(i)
                .iter_mut()
                .zip(grid)
                .for_each(|(out, &v)| *out = v as f32),
            Grid::Mask(i) => layers
                .mask_mut(i)
                .iter_mut()
                .zip(grid)
                .for_each(|(out, &v)| *out = v as u8),
            Grid::Tag(i) => layers
                .tag_mut(i)
                .iter_mut()
                .zip(grid)
                .for_each(|(out, &v)| *out = v as u8),
        }
        for &id in &self.sites {
            let name = &names.sites[id];
            let indices = supplied
                .sites
                .get(name)
                .ok_or_else(|| format!("missing input site list '{level}.{name}'"))?;
            let sites = layers.sites_mut(id);
            sites.retain(|s| s.level != self.level);
            for &index in indices {
                if index == 0 || index as usize > cells {
                    return Err(format!(
                        "{level}.{name}: site index {index} outside 1..{cells}"
                    ));
                }
                let i = index - 1;
                sites.push(Site {
                    level: self.level,
                    x: (i % u32::from(w)) as u16 + 1,
                    y: (i / u32::from(w)) as u16 + 1,
                    attrs: [0.; 4],
                });
            }
        }
        Ok(())
    }
}
