//! Build, sign and deliver outbound webhooks, one attempt at a time.

mod curl;
mod payload;
mod secret;
mod text;
mod transport;

pub use curl::CurlTransport;
#[cfg(feature = "test-seams")]
pub use curl::test_seams;
pub use payload::{ActionRequired, Body, EventFields, ProposalNotice, VerdictBrief, build};
pub use secret::{Secret, SecretSource, load_secret, sign};
pub use transport::{
    Disposition, ErrorKind, Outcome, PostResult, Request, Transport, backoff, classify,
};
