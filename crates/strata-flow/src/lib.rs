//! Declarative flows. [`assemble`] merges partial JSON documents before decoding
//! a [`Flow`]. [`scan_template`] and [`When::parse`] expose references without
//! requiring their values. [`validate`] applies the load-time rules F1–F16.
//! [`exec::run`] executes one attempt of an already rendered command.
//! [`runner::start`] and [`runner::resume`] drive a run through the state
//! machine ([`RunState`]), persisting it in `flow/run.json` ([`run`]).
//! The caller supplies documents, publish branch, variable bindings, the
//! configured names, and for execution the working directory, environment and
//! step directory; this crate does not locate checkouts or read configuration.

pub mod cutoff;
pub mod envelope;
pub mod exec;
pub mod prewait;
mod merge;
mod model;
mod reference;
pub mod run;
pub mod runner;
mod sanitize;
mod state;
mod template;
mod validate;
mod when;

pub use merge::{AssembledFlow, Layers, assemble, builtin_defaults, deep_merge, is_builtin};
pub use model::*;
pub use reference::VariableRef;
pub use sanitize::clean_text;
pub use state::{
    EVENT_COMPLETED, EVENT_FAILED, EVENT_PARKED, EVENT_REVIEW_BLOCKED, EVENT_STEP_COMPLETED,
    EVENT_WAITING_HUMAN, Reason, RunState, check_transition,
};
pub use template::{TemplateExpression, render_raw, render_shell, scan_template};
pub use validate::{ValidationContext, validate};
pub use when::When;

pub type Result<T> = std::result::Result<T, strata_types::StrataError>;

#[cfg(test)]
mod tests;
