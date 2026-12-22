//! The `fork` RPC (daemon.md, "Forks"). `strata-session` makes the fork; this
//! file bounds how many are made at once and shapes the reply.

use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use strata_session::{ForkAsk, ForkReport};
use strata_types::{AgentName, Code, StrataError};

use crate::drain::shutting_down;
use crate::handlers::{alert_failed_attach, json_of, writing};
use crate::rpc::ForkParams;
use crate::snapshot::{named, repo_warnings};
use crate::startup::Daemon;
use crate::{LOCK_WAIT, Result, locks};

/// How many forks are made at the same time. Each clones every repo of its
/// snapshot, and past a few they only slow each other and the disk down.
pub const FORKS_AT_ONCE: usize = 4;

/// How soon a waiting request notices that the daemon is closing.
const POLL: Duration = Duration::from_millis(100);

/// The forks being made. Whoever holds a place never waits for another.
#[derive(Default)]
pub(crate) struct Making {
    now: Mutex<usize>,
    done: Condvar,
}

struct Place<'a>(&'a Making);

impl Making {
    fn count(&self) -> MutexGuard<'_, usize> {
        self.now.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A place to make a fork in. `None` when every place stays taken for
    /// `wait`, and once the daemon is `closing`.
    fn place(&self, wait: Duration, closing: impl Fn() -> bool) -> Option<Place<'_>> {
        let end = Instant::now() + wait;
        let mut now = self.count();
        while !closing() {
            if *now < FORKS_AT_ONCE {
                *now += 1;
                return Some(Place(self));
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let woken = self.done.wait_timeout(now, left.min(POLL));
            now = woken.unwrap_or_else(|p| p.into_inner()).0;
        }
        None
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        *self.0.count() -= 1;
        self.0.done.notify_one();
    }
}

/// Nothing was created, so the same request may be sent again.
fn no_place() -> StrataError {
    let message = format!("{FORKS_AT_ONCE} other forks are being created; this one was not begun");
    StrataError::new(Code::Busy, message)
        .with_detail(json!({ "reason": "fork_queue", "limit": FORKS_AT_ONCE, "retry_safe": true }))
}

pub(crate) fn create(d: &Daemon<'_>, p: &ForkParams) -> Result<Value> {
    let core = d.core;
    let ask = ForkAsk {
        snapshot: p.snapshot.clone(),
        ticket: p.ticket.clone(),
        agent: p.agent.clone().map(AgentName::try_from).transpose()?,
        no_seed_caches: p.no_seed_caches,
    };
    let closing = || core.locks.is_shut_down();
    let Some(_place) = d.making.place(LOCK_WAIT, closing) else {
        return Err(if closing() {
            shutting_down()
        } else {
            no_place()
        });
    };
    writing();
    let began = Instant::now();
    let made = d.sessions.fork(&ask).inspect_err(|e| {
        let record = core.store.snapshot(&ask.snapshot).ok().flatten();
        if let Some(from) = record.and_then(|r| r.manifest) {
            alert_failed_attach(core, from.repos.keys(), e);
        }
    })?;
    locks::mark_visible();
    let took = began.elapsed();
    d.du.on_new_timed(made.manifest.id.as_str(), Some(took));
    Ok(reply(&made))
}

/// `{manifest, fork, warnings}`. The warnings name what the parent had and the
/// fork does not, and what is not as it looks in the fork.
fn reply(made: &ForkReport) -> Value {
    let from = made.snapshot.repos.iter();
    let from = from.flat_map(|(repo, r)| repo_warnings(repo, &r.uncaptured, &made.deps[repo]));
    let unmerged = made.conflicts.iter().map(|(repo, paths)| {
        let (count, list) = (paths.len(), named(paths, paths.len() as u64));
        let message = format!("{repo}: {count} files lack changes of main that the parent has not merged yet: {list}");
        json!({ "kind": "conflicts", "repo": repo, "count": count, "paths": paths, "message": message })
    });
    let skipped = made.seeds_skipped.iter().map(|(repo, paths)| {
        let list = named(paths, paths.len() as u64);
        let message = format!("{repo}: not copied from the main checkout, because the snapshot has something in its place: {list}");
        json!({ "kind": "seeds_skipped", "repo": repo, "paths": paths, "message": message })
    });
    let warnings: Vec<Value> = from.chain(unmerged).chain(skipped).collect();
    json!({ "manifest": json_of(&made.manifest), "fork": json_of(&made.fork), "warnings": warnings })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHORT: Duration = Duration::from_millis(20);

    #[test]
    fn no_more_than_the_limit_are_made_at_once() {
        let making = Making::default();
        let mut held: Vec<Place<'_>> = Vec::new();
        for _ in 0..FORKS_AT_ONCE {
            held.push(making.place(SHORT, || false).unwrap());
        }
        assert!(making.place(SHORT, || false).is_none());
        held.pop();
        assert!(making.place(SHORT, || false).is_some());
        assert_eq!(*making.count(), FORKS_AT_ONCE - 1);
    }

    #[test]
    fn a_waiting_request_takes_the_place_that_comes_free() {
        let making = Making::default();
        let mut held: Vec<Place<'_>> = Vec::new();
        for _ in 0..FORKS_AT_ONCE {
            held.push(making.place(SHORT, || false).unwrap());
        }
        std::thread::scope(|s| {
            let waits = s.spawn(|| making.place(Duration::from_secs(30), || false).is_some());
            std::thread::sleep(SHORT);
            held.pop();
            assert!(waits.join().unwrap());
        });
    }

    #[test]
    fn a_closing_daemon_starts_no_fork() {
        assert!(Making::default().place(SHORT, || true).is_none());
    }
}
