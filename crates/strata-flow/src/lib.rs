//! Declarative flows. [`assemble`] merges partial JSON documents before decoding
//! a [`Flow`]. [`scan_template`] and [`When::parse`] expose references without
//! requiring their values. [`validate`] applies the load-time rules F1–F16.
//! [`exec::run`] executes one attempt of an already rendered command.
//! The caller supplies documents, publish branch, variable bindings, the
//! configured names, and for execution the working directory, environment and
//! step directory; this crate does not locate checkouts or read configuration.

pub mod exec;
mod merge;
mod model;
mod reference;
mod sanitize;
mod template;
mod validate;
mod when;

pub use merge::{AssembledFlow, Layers, assemble, builtin_defaults, deep_merge, is_builtin};
pub use model::*;
pub use reference::VariableRef;
pub use sanitize::clean_text;
pub use template::{TemplateExpression, render_raw, render_shell, scan_template};
pub use validate::{ValidationContext, validate};
pub use when::When;

pub type Result<T> = std::result::Result<T, strata_types::StrataError>;

#[cfg(test)]
mod tests;
