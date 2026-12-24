//! How the daemon paces the catch-up pass (`pending::Pace`). A turn that gives
//! way is no attempt: the row stays as it was, so no backoff keeps the session
//! behind. A session that nobody uses gets no turn, and its row says so.

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use strata_publish::main_follow::{prepare, reconcile_locked};
use strata_publish::pending::{CatchUp, Pace, catch_up_with_preview};
use strata_publish::seams::{self, FailPoint};
use strata_publish::{
    Ctx, MovePolicy, PublishLocks, RebaseReport, Result, publish, rebase_session_with,
};
use strata_store::{PendingSource, RebasePending, ReplayPlan, SESSION_IDLE};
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

/// Nobody uses any session.
struct Nobody;

impl Pace for Nobody {
    fn in_use(&self, _: &SessionId) -> bool {
        false
    }
}

/// Nobody uses a session any more once the first turn is over.
#[derive(Default)]
struct UntilOneMoved(AtomicBool);

impl Pace for UntilOneMoved {
    fn turn(&self, f: &mut dyn FnMut(&Arc<AtomicBool>)) {
        f(&Arc::default());
        self.0.store(true, Ordering::SeqCst);
    }

    fn in_use(&self, _: &SessionId) -> bool {
        !self.0.load(Ordering::SeqCst)
    }
}

/// The session is used while the pass writes that nobody uses it.
#[derive(Default)]
struct UsedMeanwhile(AtomicBool);

impl Pace for UsedMeanwhile {
    fn in_use(&self, _: &SessionId) -> bool {
        self.0.swap(true, Ordering::SeqCst)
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
    behind_with(1)
}

/// As many as `sessions` of them, and the first one's id.
fn behind_with(sessions: usize) -> (Fx, SessionId) {
    let mut fx = Fx::with(&["tool"]);
    fx.cfg_mut("tool").rebase.quiet_secs = 0;
    let ids: Vec<_> = (0..sessions).map(|_| fx.new_session(&["tool"])).collect();
    land(&fx, "up.txt");
    let deps = fx.deps_ctx("tool");
    let main = prepare(&deps).unwrap().unwrap();
    reconcile_locked(&deps, &main).unwrap();
    (fx, ids[0].clone())
}

fn row(fx: &Fx, id: &SessionId) -> Option<RebasePending> {
    let tool = repo_name("tool");
    fx.store().rebase_pending_of(id, &tool).unwrap()
}

/// One pass whose flag starts `up`, or goes up at the repo's `raise_at`th take.
fn pass(fx: &Fx, up: bool, raise_at: usize) -> CatchUp {
    let stop = Arc::new(AtomicBool::new(up));
    paced(fx, &Turn(&stop), &stop, raise_at)
}

/// One pass while nobody uses the session.
fn unused(fx: &Fx) -> CatchUp {
    paced(fx, &Nobody, &Arc::default(), 0)
}

fn paced(fx: &Fx, pace: &dyn Pace, stop: &Arc<AtomicBool>, raise_at: usize) -> CatchUp {
    let mut out = passed(fx, pace, stop, raise_at);
    assert_eq!(out.len(), 1);
    out.remove(0).1
}

/// What one pass did with each row.
fn passed(
    fx: &Fx,
    pace: &dyn Pace,
    stop: &Arc<AtomicBool>,
    raise_at: usize,
) -> Vec<(SessionId, CatchUp)> {
    let (deps, sessions) = (fx.deps_ctx("tool"), fx.sessions());
    let locks = Locks {
        fx,
        stop,
        raise_at,
        takes: AtomicUsize::new(0),
    };
    let ctx = Ctx {
        locks: &locks,
        ..fx.ctx(&deps, &sessions)
    };
    let now = SystemTime::now() + Duration::from_secs(1);
    let out = catch_up_with_preview(&ctx, now, pace, |_| {}).unwrap();
    out.into_iter()
        .map(|(s, done)| (s, done.unwrap()))
        .collect()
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

#[test]
fn a_session_that_nobody_uses_gets_no_turn() {
    let (fx, id) = behind();
    let before = row(&fx, &id).expect("the session is behind");
    assert_eq!(unused(&fx), CatchUp::Idle);
    let idle = row(&fx, &id).unwrap();
    let expected = RebasePending {
        reason: SESSION_IDLE.into(),
        last_at: idle.last_at,
        ..before
    };
    assert_eq!(idle, expected);
    // That is said once, however long it lasts.
    assert_eq!(unused(&fx), CatchUp::Idle);
    assert_eq!(row(&fx, &id), Some(idle));

    let done = pass(&fx, false, 0);
    let moved = matches!(done, CatchUp::Attempted(RebaseReport::Moved { .. }));
    assert!(moved, "{done:?}");
    assert_eq!(row(&fx, &id), None);
}

/// A pass can take an hour, and the session may be marked done meanwhile.
#[test]
fn a_session_is_asked_about_again_when_its_turn_comes() {
    let (fx, first) = behind_with(2);
    let done = passed(&fx, &UntilOneMoved::default(), &Arc::default(), 0);
    let moved = |c: &CatchUp| matches!(c, CatchUp::Attempted(RebaseReport::Moved { .. }));
    let [(_, one), (left, other)] = &done[..] else {
        panic!("{done:?}");
    };
    assert!(moved(one), "{done:?}");
    assert_eq!(other, &CatchUp::Idle);
    assert_eq!(row(&fx, left).unwrap().reason, "pending");
    assert_eq!(done.iter().filter(|(id, _)| *id == first).count(), 1);
}

/// The use found no row that waited for it, so it could not make one due.
#[test]
fn a_use_during_the_pass_is_not_lost() {
    let (fx, id) = behind();
    let pace = UsedMeanwhile::default();
    assert_eq!(paced(&fx, &pace, &Arc::default(), 0), CatchUp::Idle);
    let due = row(&fx, &id).unwrap();
    assert_eq!((due.reason.as_str(), due.attempts), ("pending", 0));
}

/// The session's move to its own publish, and to the copy of a commit that a
/// push replaced, is the rest of what a user asked for. No later use could
/// stand in for the latter: `publish` and `sync` refuse the session until then.
#[test]
fn the_rest_of_a_publish_or_a_push_waits_for_nobody() {
    for source in [PendingSource::Publish, PendingSource::Replay] {
        let (fx, id) = behind();
        let (tool, now) = (repo_name("tool"), SystemTime::now());
        let before = row(&fx, &id).unwrap();
        let (head, tree) = (before.head.unwrap(), before.tree.unwrap());
        if source == PendingSource::Publish {
            let landed = Some((head.as_str(), tree.as_str()));
            let store = fx.store();
            let done = store.promote_pending(&id, &tool, before.rev, 1, landed, "pending", now);
            assert!(done.unwrap());
        } else {
            let plan = ReplayPlan {
                session: id.clone(),
                planned_head: head.clone(),
                planned_tree: tree,
            };
            fx.store().plan_replay(&tool, &[plan], now).unwrap();
            let done = fx.store().settle_planned(&id, &tool, &head, true, now);
            assert!(done.unwrap());
        }
        assert_eq!(row(&fx, &id).unwrap().source, source);

        let done = unused(&fx);
        let moved = matches!(done, CatchUp::Attempted(RebaseReport::Moved { .. }));
        assert!(moved, "{source:?}: {done:?}");
        assert_eq!(row(&fx, &id), None);
    }
}

/// That its publish is not on origin yet is what a person has to hear first.
#[test]
fn a_target_that_is_not_pushed_says_so_whoever_uses_the_session() {
    let fx = Fx::with(&["tool"]);
    let id = fx.new_session(&["tool"]);
    fx.edit(&id, "tool", &[("mine.txt", b"mine\n")]);
    let saved = fx.checkpoint(&id, "tool");
    seams::fail_once(fx.git_of("tool"), FailPoint::BeforePush);
    let (deps, sessions) = (fx.deps_ctx("tool"), fx.sessions());
    let mine = group(vec![batch(&id, "tool", saved.id, &["mine.txt"])]);
    publish(&fx.ctx(&deps, &sessions), &mine, None).unwrap_err();
    let before = row(&fx, &id).expect("its own rebase is still to come");
    assert_eq!(before.reason, "publish_unfinished");
    assert_eq!(unused(&fx), CatchUp::Unpushed);
    assert_eq!(row(&fx, &id), Some(before));
}

/// A target that is no longer worth a move goes, whatever else runs and whether
/// or not anybody uses the session.
#[test]
fn a_stale_target_is_dropped_all_the_same() {
    let gives_way = moved_by_hand(behind());
    let not_used = moved_by_hand(behind());
    let waiting = behind();
    assert_eq!(unused(&waiting.0), CatchUp::Idle);
    let waiting = moved_by_hand(waiting);
    let looks = [
        (pass(&gives_way.0, true, 0), gives_way),
        (unused(&not_used.0), not_used),
        (unused(&waiting.0), waiting),
    ];
    for (done, (fx, id)) in looks {
        assert_eq!(done, CatchUp::Dropped("stale_base".into()));
        assert_eq!(row(&fx, &id), None);
    }
}

/// Moved to another commit by hand, which leaves the row on the old base.
fn moved_by_hand((mut fx, id): (Fx, SessionId)) -> (Fx, SessionId) {
    fx.cfg_mut("tool").sync.follow_main = Some(false);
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
    (fx, id)
}
