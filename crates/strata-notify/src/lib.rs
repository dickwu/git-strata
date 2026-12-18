//! Build and sign outbound webhook payloads independently of delivery.

mod payload;
mod secret;
mod text;

pub use payload::{ActionRequired, Body, EventFields, VerdictBrief, build};
pub use secret::{Secret, SecretSource, load_secret, sign};
