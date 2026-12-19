//! Declarative flows. [`assemble`] merges partial JSON documents before decoding
//! a [`Flow`]. The caller supplies the documents and publish branch; this crate
//! does not locate checkouts, read configuration or evaluate any commands.

mod merge;
mod model;

pub use merge::{AssembledFlow, Layers, assemble, builtin_defaults, deep_merge, is_builtin};
pub use model::*;

pub type Result<T> = std::result::Result<T, strata_types::StrataError>;

#[cfg(test)]
mod tests;
