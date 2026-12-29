//! The handoff directory is a file protocol, independent of the store and daemon.
//! [`Layout`] computes paths from a configured data root and an existing run ID;
//! it never allocates IDs or implicitly creates directories. Use [`HandoffFile`]
//! to read or encode a document, and the methods on `Layout` to publish it.

mod file;
pub mod layout;
mod retention;
mod schema;
mod storage;

pub use file::{HandoffFile, SCHEMA_VERSION};
pub use layout::Layout;
pub use retention::*;
pub use schema::*;
pub use storage::{FlowSnapshot, io_error};

pub type Result<T> = std::result::Result<T, strata_types::StrataError>;

#[cfg(test)]
mod tests;
