//! One delivery attempt and the policy for interpreting its result. Scheduling,
//! attempt limits and credential rotation belong to the caller.

use std::fmt;
use std::time::Duration;

use serde::Serialize;
use strata_types::WebhookConfig;

use crate::Secret;

/// Borrow the current, validated destination (URL, signature header and custom
/// headers) and freshly loaded credentials. `body` is the exact compact JSON
/// from `build`, possibly read back from the outbox. Attempts start at one.
pub struct Request<'a> {
    pub config: &'a WebhookConfig,
    pub secret: &'a Secret,
    pub bearer: Option<&'a Secret>,
    pub event: &'a str,
    pub event_id: &'a str,
    pub attempt: u32,
    pub body: &'a str,
}

impl fmt::Debug for Request<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Request")
            .field("attempt", &self.attempt)
            .field("bytes", &self.body.len())
            .finish_non_exhaustive()
    }
}

pub trait Transport: Send + Sync {
    fn post(&self, req: &Request<'_>) -> Outcome;
}

/// Only non-sensitive diagnostics cross the transport boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    pub result: PostResult,
    pub duration: Duration,
    /// Unix seconds used for this attempt's signature, not the event timestamp.
    pub signed_at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostResult {
    /// Curl exited successfully and returned this three-digit code.
    Http(u16),
    /// A nonzero curl exit takes precedence over any partial HTTP response.
    CurlExit(i32),
    Spawn,
    /// The outer watchdog fired. Curl's own timeout is `CurlExit(28)`.
    Timeout,
    /// Unsafe to encode as a curl request; nothing was sent.
    InvalidRequest,
    /// Pipe failure, signal, malformed write-out or other transport failure.
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    Delivered,
    Retry,
    Rejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    Timeout,
    Dns,
    Connect,
    Tls,
    HttpStatus,
    Spawn,
    Other,
}

impl Outcome {
    pub fn error(&self) -> Option<ErrorKind> {
        decision(self.result).1
    }
}

pub fn classify(outcome: &Outcome) -> Disposition {
    decision(outcome.result).0
}

fn decision(result: PostResult) -> (Disposition, Option<ErrorKind>) {
    use Disposition::{Delivered, Rejected, Retry};
    use PostResult::{CurlExit, Http};

    match result {
        Http(200..=299) => (Delivered, None),
        Http(408 | 425 | 429 | 500..=599) => (Retry, Some(ErrorKind::HttpStatus)),
        Http(_) => (Rejected, Some(ErrorKind::HttpStatus)),
        CurlExit(51 | 60 | 77) => (Rejected, Some(ErrorKind::Tls)),
        CurlExit(35) => (Retry, Some(ErrorKind::Tls)),
        CurlExit(28) | PostResult::Timeout => (Retry, Some(ErrorKind::Timeout)),
        CurlExit(6) => (Retry, Some(ErrorKind::Dns)),
        CurlExit(7) => (Retry, Some(ErrorKind::Connect)),
        PostResult::Spawn => (Retry, Some(ErrorKind::Spawn)),
        PostResult::InvalidRequest => (Rejected, Some(ErrorKind::Other)),
        CurlExit(_) | PostResult::Other => (Retry, Some(ErrorKind::Other)),
    }
}

/// Delay after failed attempt 1, 2 or 3. `jitter_permille` is a multiplier
/// clamped to 800..=1200 (1000 = no jitter; draw 800 + arc4random_uniform(401)).
/// Zero means no retry is scheduled, including after the fourth attempt.
pub fn backoff(attempt: u32, jitter_permille: u32) -> Duration {
    let seconds = match attempt {
        1 => 2,
        2 => 8,
        3 => 32,
        _ => return Duration::ZERO,
    };
    Duration::from_millis(seconds * u64::from(jitter_permille.clamp(800, 1200)))
}
