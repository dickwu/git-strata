//! The no-bootout swap (daemon features `daemon.hold_exit`, with
//! `daemon.socket_activation` so clients wait through the restart): hold the
//! drained daemon, replace the bundle with one atomic rename while the held
//! process keeps running from its old inode, then seal the same lease again
//! with `restart`. The daemon exits 75, launchd's `KeepAlive` starts the new
//! binary from the same path, and the job is never booted out.
//!
//! This module is the ordering and failure policy only; the steps are a trait
//! so it runs against fakes. The job is never unloaded here, so the plist is
//! not touched either: a plist that still needs the socket entry
//! (`plist_migrate::allows_hot_swap`) takes the cold path once.
//!
//! The policy, by the step that fails:
//! - `hold`: nothing changed and the daemon is serving again.
//! - `swap` refused (bundle untouched): release the hold, nothing changed.
//! - `swap` uncertain: release the hold so the daemon keeps serving from its
//!   old inode, and report that the bundle needs inspection.
//! - `restart` refused after the swap: put the old bundle back, release; if
//!   that cannot be done, release anyway and report that the bundle is newer
//!   than the running daemon (the drained restart flow handles exactly that).
//! - `wait_ready` fails: report it; rollback is the update flow's job.

use serde_json::json;
use strata_types::Code;

use super::UpdateFuture;
use crate::error::GuiError;

/// A held daemon: the lease that is sealed `hold`, and the pid to replace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Held {
    pub lease_id: String,
    pub pid: u32,
}

pub enum SwapError {
    /// The bundle path still has the old bundle.
    NotApplied(GuiError),
    /// The bundle path may or may not hold the new bundle.
    Uncertain(GuiError),
}

pub trait HotSwapSteps: Send + Sync {
    /// Lease, wait for idle within the drain ceiling, seal `then: hold`. On
    /// error no lease is left held.
    fn hold(&self) -> UpdateFuture<'_, Result<Held, GuiError>>;
    /// One atomic replacement of the bundle.
    fn swap(&self) -> UpdateFuture<'_, Result<(), SwapError>>;
    /// Put the previous bundle back after a successful `swap`.
    fn unswap(&self) -> UpdateFuture<'_, Result<(), GuiError>>;
    /// Seal the held lease again with `restart`.
    fn restart(&self, held: &Held) -> UpdateFuture<'_, Result<(), GuiError>>;
    /// Release a held lease (the daemon serves again).
    fn release(&self, held: &Held) -> UpdateFuture<'_, Result<(), GuiError>>;
    /// A daemon other than `held.pid` answers with the new version.
    fn wait_ready(&self, held: &Held) -> UpdateFuture<'_, Result<(), GuiError>>;
}

#[derive(Debug)]
pub enum Outcome {
    /// The new daemon answers.
    Updated,
    /// Nothing changed; the daemon serves from the old bundle.
    Unchanged(GuiError),
    /// Something needs a person or the next flow; see `reason`.
    Attention {
        reason: &'static str,
        error: GuiError,
    },
}

fn attention(reason: &'static str, error: GuiError) -> Outcome {
    let detail = json!({"reason": reason, "cause": error.detail.clone()});
    Outcome::Attention {
        reason,
        error: GuiError::new(Code::Unknown, error.message, detail),
    }
}

pub async fn run(steps: &dyn HotSwapSteps) -> Outcome {
    let held = match steps.hold().await {
        Ok(held) => held,
        Err(error) => return Outcome::Unchanged(error),
    };
    match steps.swap().await {
        Ok(()) => {}
        Err(SwapError::NotApplied(error)) => {
            return match steps.release(&held).await {
                Ok(()) => Outcome::Unchanged(error),
                Err(_) => attention("hold_unreleased", error),
            };
        }
        Err(SwapError::Uncertain(error)) => {
            let _ = steps.release(&held).await;
            return attention("swap_uncertain", error);
        }
    }
    if let Err(error) = steps.restart(&held).await {
        let restored = steps.unswap().await.is_ok();
        let released = steps.release(&held).await.is_ok();
        return match (restored, released) {
            (true, true) => Outcome::Unchanged(error),
            (false, _) => attention("bundle_newer_than_daemon", error),
            (true, false) => attention("hold_unreleased", error),
        };
    }
    match steps.wait_ready(&held).await {
        Ok(()) => Outcome::Updated,
        Err(error) => attention("daemon_not_back", error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Fake {
        calls: Mutex<Vec<&'static str>>,
        fail: Mutex<Option<&'static str>>,
        swap_uncertain: bool,
        unswap_fails: bool,
        release_fails: bool,
    }

    impl Fake {
        fn failing(step: &'static str) -> Self {
            Self {
                fail: Mutex::new(Some(step)),
                ..Self::default()
            }
        }
        fn step(&self, name: &'static str) -> Result<(), GuiError> {
            self.calls.lock().unwrap().push(name);
            if *self.fail.lock().unwrap() == Some(name) {
                return Err(GuiError::internal(format!("{name} failed")));
            }
            Ok(())
        }
        fn calls(&self) -> Vec<&'static str> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl HotSwapSteps for Fake {
        fn hold(&self) -> UpdateFuture<'_, Result<Held, GuiError>> {
            Box::pin(async move {
                self.step("hold")?;
                Ok(Held {
                    lease_id: "L".into(),
                    pid: 7,
                })
            })
        }
        fn swap(&self) -> UpdateFuture<'_, Result<(), SwapError>> {
            Box::pin(async move {
                self.step("swap").map_err(|e| {
                    if self.swap_uncertain {
                        SwapError::Uncertain(e)
                    } else {
                        SwapError::NotApplied(e)
                    }
                })
            })
        }
        fn unswap(&self) -> UpdateFuture<'_, Result<(), GuiError>> {
            Box::pin(async move {
                self.step("unswap")?;
                if self.unswap_fails {
                    return Err(GuiError::internal("cannot restore"));
                }
                Ok(())
            })
        }
        fn restart(&self, held: &Held) -> UpdateFuture<'_, Result<(), GuiError>> {
            assert_eq!(held.lease_id, "L");
            Box::pin(async move { self.step("restart") })
        }
        fn release(&self, held: &Held) -> UpdateFuture<'_, Result<(), GuiError>> {
            assert_eq!(held.pid, 7);
            Box::pin(async move {
                self.step("release")?;
                if self.release_fails {
                    return Err(GuiError::internal("lease_lost?"));
                }
                Ok(())
            })
        }
        fn wait_ready(&self, _: &Held) -> UpdateFuture<'_, Result<(), GuiError>> {
            Box::pin(async move { self.step("wait_ready") })
        }
    }

    #[tokio::test]
    async fn the_happy_path_holds_swaps_restarts_and_never_releases() {
        let fake = Fake::default();
        assert!(matches!(run(&fake).await, Outcome::Updated));
        assert_eq!(fake.calls(), ["hold", "swap", "restart", "wait_ready"]);
    }

    #[tokio::test]
    async fn a_failed_hold_changes_nothing() {
        let fake = Fake::failing("hold");
        assert!(matches!(run(&fake).await, Outcome::Unchanged(_)));
        assert_eq!(fake.calls(), ["hold"]);
    }

    #[tokio::test]
    async fn a_refused_swap_releases_the_hold() {
        let fake = Fake::failing("swap");
        assert!(matches!(run(&fake).await, Outcome::Unchanged(_)));
        assert_eq!(fake.calls(), ["hold", "swap", "release"]);
        let mut stuck = Fake::failing("swap");
        stuck.release_fails = true;
        match run(&stuck).await {
            Outcome::Attention { reason, .. } => assert_eq!(reason, "hold_unreleased"),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn an_uncertain_swap_releases_and_asks_for_inspection() {
        let mut fake = Fake::failing("swap");
        fake.swap_uncertain = true;
        match run(&fake).await {
            Outcome::Attention { reason, .. } => assert_eq!(reason, "swap_uncertain"),
            other => panic!("{other:?}"),
        }
        assert_eq!(fake.calls(), ["hold", "swap", "release"]);
    }

    #[tokio::test]
    async fn a_refused_restart_puts_the_old_bundle_back_then_releases() {
        let fake = Fake::failing("restart");
        assert!(matches!(run(&fake).await, Outcome::Unchanged(_)));
        assert_eq!(
            fake.calls(),
            ["hold", "swap", "restart", "unswap", "release"]
        );
    }

    #[tokio::test]
    async fn a_refused_restart_that_cannot_be_undone_still_releases() {
        let mut fake = Fake::failing("restart");
        fake.unswap_fails = true;
        match run(&fake).await {
            Outcome::Attention { reason, .. } => assert_eq!(reason, "bundle_newer_than_daemon"),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            fake.calls(),
            ["hold", "swap", "restart", "unswap", "release"]
        );
    }

    #[tokio::test]
    async fn a_daemon_that_does_not_come_back_is_reported_without_a_release() {
        let fake = Fake::failing("wait_ready");
        match run(&fake).await {
            Outcome::Attention { reason, error } => {
                assert_eq!(reason, "daemon_not_back");
                assert_eq!(error.detail["reason"], "daemon_not_back");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(fake.calls(), ["hold", "swap", "restart", "wait_ready"]);
    }
}
