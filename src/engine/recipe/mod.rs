//! Worker-side planet recipes. The VM bridge supplies a document and resolves game paths.
pub(crate) mod doc;
pub(crate) mod expr;
pub(crate) mod input;
pub(crate) mod layers;
pub(crate) mod preview;
pub(crate) mod run;
pub(crate) mod seam;
pub(crate) mod stage;

#[cfg(test)]
pub(crate) mod sidecar;

#[cfg(test)]
#[path = "tests/core_expr.rs"]
mod core_expr;

#[cfg(test)]
#[path = "tests/core_pipeline.rs"]
mod core_pipeline;

#[cfg(test)]
#[path = "tests/classic_parity.rs"]
mod classic_parity;

use std::sync::Arc;

/// A bridge definition key can include the document, levels, palette and game
/// parameters. Handles stay stable when another definition is registered.
pub(crate) struct Registry<T = doc::Recipe> {
    entries: Vec<(doc::Node, Arc<T>)>,
}
impl<T> Default for Registry<T> {
    fn default() -> Self {
        Self { entries: vec![] }
    }
}
impl<T> Registry<T> {
    pub fn define(
        &mut self,
        key: doc::Node,
        build: impl FnOnce() -> Result<T, String>,
    ) -> Result<u32, String> {
        if let Some(id) = self.entries.iter().position(|(k, _)| k == &key) {
            return Ok(id as u32 + 1);
        }
        let handle =
            u32::try_from(self.entries.len() + 1).map_err(|_| "too many recipe handles")?;
        self.entries.push((key, Arc::new(build()?)));
        Ok(handle)
    }
    pub fn get(&self, handle: u32) -> Option<Arc<T>> {
        self.entries
            .get(handle.checked_sub(1)? as usize)
            .map(|(_, v)| v.clone())
    }
}
