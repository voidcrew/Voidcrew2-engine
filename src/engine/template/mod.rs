//! Pure DMM/TGM parsing for ruin templates. Models and their members keep file
//! order. Grid blocks keep source coordinates and share models by index.
#![allow(dead_code)] // The standalone parser also exposes model inspection for corpus tests.

mod constant;
mod footprint;
mod parser;
pub(crate) mod spawn;
#[cfg(test)]
mod tests;

pub use constant::Constant;
pub use parser::ParseError;

#[derive(Debug, PartialEq)]
pub struct Atom {
    pub path: String,
    pub edits: Vec<(String, Constant)>,
}

#[derive(Debug, PartialEq)]
pub struct Model {
    pub key: String,
    pub members: Vec<Atom>,
}

fn root(path: &str) -> &str {
    path.trim_start_matches('/').split('/').next().unwrap_or("")
}

impl Model {
    pub fn area(&self) -> Option<&Atom> {
        self.members.iter().rev().find(|a| root(&a.path) == "area")
    }

    pub fn turf(&self) -> Option<&Atom> {
        self.members.iter().rev().find(|a| root(&a.path) == "turf")
    }

    /// Includes mobs and any other mapped movables, in creation order.
    pub fn objects(&self) -> impl Iterator<Item = &Atom> {
        self.members
            .iter()
            .filter(|a| !matches!(root(&a.path), "area" | "turf"))
    }
}

#[derive(Debug, PartialEq)]
pub struct GridBlock {
    /// One-based lower-left coordinate.
    pub origin: [u32; 3],
    pub width: u32,
    pub height: u32,
    /// Indices into Template.models, west to east, **south to north**.
    pub tiles: Vec<usize>,
}

impl GridBlock {
    fn model_index(&self, [x, y, z]: [u32; 3]) -> Option<usize> {
        let dx = x.checked_sub(self.origin[0])?;
        let dy = y.checked_sub(self.origin[1])?;
        if z != self.origin[2] || dx >= self.width || dy >= self.height {
            return None;
        }
        Some(self.tiles[dy as usize * self.width as usize + dx as usize])
    }
}

#[derive(Debug, PartialEq)]
pub struct Template {
    pub models: Vec<Model>,
    pub blocks: Vec<GridBlock>,
}

impl Template {
    /// Standalone syntax reader. Preserve syntactically valid paths without a DMB.
    pub fn parse(text: &str) -> Result<Self, ParseError> {
        Self::parse_with_paths(text, |path| Some(path.to_owned()))
    }

    /// Use a read-only type table to match the game's text2path. Return the
    /// canonical spelling for known paths. An unknown member (including its
    /// edits) is omitted; an unknown path in a constant becomes ordinary text.
    pub fn parse_with_paths(
        text: &str,
        resolve: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, ParseError> {
        parser::parse(text, &resolve)
    }

    pub fn model_at(&self, coordinate: [u32; 3]) -> Option<&Model> {
        let id = self
            .blocks
            .iter()
            .rev()
            .find_map(|b| b.model_index(coordinate))?;
        self.models.get(id)
    }
}
