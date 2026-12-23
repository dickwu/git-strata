//! A catch-up turn that gives way (`pending::Pace`) is no attempt: the row
//! stays as it was, so no backoff keeps the session behind.

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use strata_publish::main_follow::{prepare, reconcile_locked};
use strata_publish::pending::{CatchUp, Pace, catch_up_with_preview};
use strata_publish::{Ctx, MovePolicy, PublishLocks, RebaseReport, Result, rebase_session_with};
use strata_store::RebasePending;
use strata_types::{BaseGen, CommitOid, RepoName, SessionId};
use support::*;

/// The fixture's locks in T2's no-wait form. The repo's `raise_at`th take
/// brings the row's flag up: a request comes in while the attempt runs.
struct Locks<'a> {
    fx: &'a Fx,
    stop: &'a Arc<AtomicBool>,
    raise_at: usize,
    takes: AtomicUsize,
}

impl PublishLocks for Locks<'_> {
    fn with_sessions(
        &self,
        sessions: &[SessionId],
        f: &mut dyn FnMut() -> Result<()>,
    ) -> Result<Result<()>> {
        self.fx.with_sessions(sessions, f)
    }

    fn with_repo(&self, repo: &RepoName, f: &mut dyn FnMut() -> Result<()>) -> Result<Result<()>> {
        if self.takes.fetch_add(1, Ordering::SeqCst) + 1 == self.raise_at {
            self.stop.store(true, Ordering::SeqCst);
        }
        self.fx.with_repo(repo, f)
    }

    fn waits(&self) -> bool {
        false
    }
}

struct Turn<'a>(&'a Arc<AtomicBool>);

impl Pace for Turn<'_> {
    fn turn(&self, f: &mut dyn FnMut(&Arc<AtomicBool>)) {
        f(self.0);
    }
}

/// A commit on main that every session is behind.
fn land(fx: &Fx, file: &str) -> CommitOid {
    let main = fx.main("tool");
    let head = fx.sb.commit(&main, &[(file, b"up\n")], file);
    fx.sb.git(&main, &["push", "-q", "origin", "main"]);
    fx.git_of("tool").fetch("origin", "main").unwrap();
    CommitOid::try_from(head).unwrap()
}

/// A session that main has left behind, with its row.
fn behind() -> (Fx, SessionId) {
    let mut fx = Fx::with(&["tool"]);
    fx.cfg_mut("tool").rebase.quiet_secs = 0;
    let id = fx.new_session(&["tool"]);
    land(&fx, "up.txt");
    let deps = fx.deps_ctx("tool");
    let main = prepare(&deps).unwrap().unwrap();
    reconcile_locked(&deps, &main).unwrap();
    (fx, id)
}

fn row(fx: &Fx, id: &SessionId) -> Option<RebasePending> {
    let tool = repo_name("tool");
    fx.store().rebase_pending_of(id, &tool).unwrap()
}

/// One pass whose flag starts `up`, or goes up at the repo's `raise_at`th take.
fn pass(fx: &Fx, up: bool, raise_at: usize) -> CatchUp {
    let (deps, sessions) = (fx.deps_ctx("tool"), fx.sessions());
    let stop = Arc::new(AtomicBool::new(up));
    let locks = Locks {
        fx,
        stop: &stop,
        raise_at,
        takes: AtomicUsize::new(0),
    };
    let ctx = Ctx {
        locks: &locks,
        ..fx.ctx(&deps, &sessions)
    };
    let now = SystemTime::now() + Duration::from_secs(1);
    let mut out = catch_up_with_preview(&ctx, now, &Turn(&stop), |_| {}).unwrap();
    assert_eq!(out.len(), 1);
    out.remove(0).1.unwrap()
}

#[test]
fn a_turn_that_gives_way_leaves_its_row_as_it_was() {
    let (fx, id) = behind();
    let before = row(&fx, &id).expect("the session is behind");
    // Something more urgent runs when the turn comes.
    assert_eq!(pass(&fx, true, 0), CatchUp::Yielded);
    // It comes while the move holds the locks. The first take is the pass's
    // own enrolment, the second the move's.
    assert_eq!(pass(&fx, false, 2), CatchUp::Yielded);
    assert_eq!(row(&fx, &id).as_ref(), Some(&before));
    assert!(!fx.ws(&id, "tool").join("up.txt").exists());

    let done = pass(&fx, false, 0);
    let moved = matches!(done, CatchUp::Attempted(RebaseReport::Moved { .. }));
    assert!(moved, "{done:?}");
    assert_eq!(row(&fx, &id), None);
    assert!(fx.ws(&id, "tool").join("up.txt").is_file());
}

/// A target that is no longer worth a move goes, whatever else runs.
#[test]
fn a_stale_target_is_dropped_all_the_same() {
    let (mut fx, id) = behind();
    fx.cfg_mut("tool").sync.follow_main = Some(false);
    // Moved by hand to another commit, which leaves the row on the old base.
    let (head, tool) = (land(&fx, "later.txt"), repo_name("tool"));
    let to = BaseGen {
        repo: tool.clone(),
        tree: fx.git_of("tool").tree_of(&head).unwrap(),
        deps: fx.base_of(&id, "tool").deps,
    };
    let (deps, sessions) = (fx.deps_ctx("tool"), fx.sessions());
    let ctx = fx.ctx(&deps, &sessions);
    let by_hand = MovePolicy::Explicit;
    let moved = rebase_session_with(&ctx, id.clone(), &tool, to, head, by_hand).unwrap();
    assert!(matches!(moved, RebaseReport::Moved { .. }), "{moved:?}");
    assert!(row(&fx, &id).is_some());

    let dropped = CatchUp::Dropped("stale_base".into());
    assert_eq!(pass(&fx, true, 0), dropped);
    assert_eq!(row(&fx, &id), None);
}
