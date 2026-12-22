//! The first gc of each repo after a start (daemon.md §5.9). A crash can leave
//! one half done, and a `new` that needs a base tree it was deleting fails until
//! a gc has finished with it, so this does not wait for the first reconcile pass,
//! which comes an hour later. It runs while the daemon serves, because one gc can
//! take minutes.

use std::collections::BTreeSet;
use std::panic::{AssertUnwindSafe, catch_unwind};

use strata_types::{Code, RepoName};

use crate::startup::Core;
use crate::{DaemonWarning, pass_log};

/// The repos that have had no gc since the start.
pub(crate) struct FirstGc(BTreeSet<RepoName>);

impl FirstGc {
    pub(crate) fn new(core: &Core) -> FirstGc {
        FirstGc(core.config.repos.keys().cloned().collect())
    }

    /// Run the gc of each repo that still needs one. The catch-up loop calls this
    /// before every pass, so that the two do not meet: a gc holds the repo lock,
    /// and a session that finds it taken waits minutes for its next move.
    pub(crate) fn run(&mut self, core: &Core, stop: &dyn Fn() -> bool) {
        self.0.retain(|repo| stop() || !over(core, repo));
    }
}

/// Run the gc of `repo`. False when it has to be tried again: a command holds
/// the repo, another gc runs, or a drain is on.
fn over(core: &Core, repo: &RepoName) -> bool {
    let Some(_pass) = core.drain.background("reconcile") else {
        return false;
    };
    let _catalog = core.admit();
    // A config reload can have dropped the repo since the start.
    if core
        .configured_repos()
        .is_some_and(|repos| !repos.contains(repo))
    {
        return true;
    }
    match catch_unwind(AssertUnwindSafe(|| pass_log::gc_repo(core, repo))) {
        Ok(Err(e)) if e.code == Code::Busy => return false,
        Ok(Err(e)) => core.warnings.add(DaemonWarning::VerifyFailed {
            message: format!("gc {repo}: {}", e.message),
        }),
        // A panic has printed itself.
        Ok(Ok(_)) | Err(_) => {}
    }
    true
}
