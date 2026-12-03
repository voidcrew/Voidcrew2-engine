//! Worker-side planet recipes. The VM bridge supplies a document and resolves game paths.
pub(crate) mod doc;
pub(crate) mod expr;
pub(crate) mod layers;
pub(crate) mod seam;
pub(crate) mod stage;

#[cfg(test)]
#[path = "tests/core_expr.rs"]
mod core_expr;
