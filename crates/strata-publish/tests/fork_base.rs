//! What keeps the forks of one snapshot comparable and mergeable (publish.md,
//! "Forks"): nothing automatic moves a fork or the session it was made from,
//! and nothing is published from a fork.

mod support;

use std::time::{Duration, Instant, SystemTime};

use strata_publish::{RebaseReport, gate, main_follow, message::Messages, pending};
use strata_session::{ForkAsk, MoveResolution, SessionSeam, SnapshotAsk, SnapshotTrackers};
use strata_store::{MoveState, PendingSource};
use strata_types::{Code, CommitOid, SessionId, SnapshotId};
use support::*;

/// A fork of `parent` as it is now.
fn fork(f: &Fx, parent: &SessionId) -> SessionId {
    fork_from(f, capture(f, parent))
}

fn capture(f: &Fx, parent: &SessionId) -> SnapshotId {
    let s = f.sessions();
    let ask = SnapshotAsk {
        session: parent.clone(),
        strict: false,
        note: None,
        keep: Duration::from_secs(3600),
    };
    let taken = s.take_snapshot(&ask, SnapshotTrackers::new()).unwrap();
    taken.request.id
}

fn fork_from(f: &Fx, snapshot: SnapshotId) -> SessionId {
    let ask = ForkAsk {
        snapshot,
        ticket: None,
        agent: None,
        no_seed_caches: false,
    };
    f.sessions().fork(&ask).unwrap().manifest.id
}

/// Main gets one more commit, and strata has fetched it.
fn advance(f: &Fx, file: &str) -> CommitOid {
    let main = f.main("tool");
    let head = f.sb.commit(&main, &[(file, b"next\n")], "next");
    f.sb.git(&main, &["push", "-q", "origin", "main"]);
    f.git_of("tool").fetch("origin", "main").unwrap();
    CommitOid::try_from(head).unwrap()
}

fn reconcile(f: &Fx) {
    let (deps, sessions) = (f.deps_ctx("tool"), f.sessions());
    main_follow::reconcile(&f.ctx(&deps, &sessions)).unwrap();
}

/// One pass an hour from now, when every wait is over.
fn pass(f: &Fx) -> Vec<(SessionId, pending::CatchUp)> {
    let (deps, sessions) = (f.deps_ctx("tool"), f.sessions());
    let later = SystemTime::now() + Duration::from_secs(3600);
    let done = pending::catch_up(&f.ctx(&deps, &sessions), later).unwrap();
    done.into_iter().map(|(s, r)| (s, r.unwrap())).collect()
}

fn enrolled(f: &Fx, s: &SessionId) -> Option<PendingSource> {
    let row = f.store().rebase_pending_of(s, &f.rn("tool")).unwrap();
    row.map(|r| r.source)
}

fn head(f: &Fx, s: &SessionId) -> CommitOid {
    let record = f.store().session(s).unwrap().unwrap();
    record.manifest.repos[&f.rn("tool")].head.clone()
}

#[test]
fn main_moves_neither_a_fork_nor_the_session_it_came_from() {
    let f = Fx::with(&["tool"]);
    let (parent, other) = (f.new_session(&["tool"]), f.new_session(&["tool"]));
    let was = head(&f, &parent);
    let child = fork(&f, &parent);
    let next = advance(&f, "src/next.ts");
    let moved = pass(&f);
    assert_eq!(moved.len(), 1, "{moved:?}");
    assert_eq!(moved[0].0, other);
    assert_eq!(head(&f, &other), next);
    assert_eq!((head(&f, &parent), head(&f, &child)), (was.clone(), was));
    assert_eq!((enrolled(&f, &parent), enrolled(&f, &child)), (None, None));

    f.sessions().remove(&child, false, None).unwrap();
    let moved = pass(&f);
    assert_eq!(moved.len(), 1, "{moved:?}");
    assert_eq!(head(&f, &parent), next, "its last fork is gone");
}

#[test]
fn a_move_enrolled_before_the_fork_waits_until_the_fork_is_gone() {
    let f = Fx::with(&["tool"]);
    let parent = f.new_session(&["tool"]);
    let was = head(&f, &parent);
    let next = advance(&f, "src/next.ts");
    reconcile(&f);
    assert_eq!(enrolled(&f, &parent), Some(PendingSource::Main));

    let child = fork(&f, &parent);
    assert_eq!(pass(&f), [(parent.clone(), pending::CatchUp::NotDue)]);
    assert_eq!(head(&f, &parent), was);
    assert_eq!(enrolled(&f, &parent), Some(PendingSource::Main));

    f.sessions().remove(&child, false, None).unwrap();
    let moved = pass(&f);
    let [(who, pending::CatchUp::Attempted(RebaseReport::Moved { .. }))] = &moved[..] else {
        panic!("{moved:?}")
    };
    assert_eq!((who, head(&f, &parent)), (&parent, next));
}

/// A pass looks for forks before it has the locks of the session, so one can be
/// made in between. The move is then given up before it replaces the workspace.
#[test]
fn a_move_that_a_fork_overtakes_is_given_up() {
    let f = Fx::with(&["tool"]);
    let parent = f.new_session(&["tool"]);
    let was = head(&f, &parent);
    let next = advance(&f, "src/next.ts");
    reconcile(&f);
    let from = capture(&f, &parent);
    let ws = f.ws(&parent, "tool");
    let files = snapshot(&ws);

    let (deps, sessions) = (f.deps_ctx("tool"), f.sessions());
    let phase = "move.prepare".to_owned();
    sessions.arm(SessionSeam::PauseAt { phase });
    let later = SystemTime::now() + Duration::from_secs(3600);
    let wait = Duration::from_secs(120);
    let (done, child) = std::thread::scope(|scope| {
        let moving = scope.spawn(|| pending::catch_up(&f.ctx(&deps, &sessions), later).unwrap());
        let paused = sessions.wait_paused_timeout(wait);
        let making = scope.spawn(|| fork_from(&f, from));
        // It needs the lock the move has. But its record is there before that.
        let until = Instant::now() + wait;
        let held = || f.store().fixed_bases().unwrap().is_fixed(&parent);
        while !held() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        sessions.release();
        assert!(paused);
        (moving.join().unwrap(), making.join().unwrap())
    });
    let [(who, Ok(pending::CatchUp::Attempted(RebaseReport::Deferred { detail, .. })))] = &done[..]
    else {
        panic!("{done:?}")
    };
    assert_eq!(who, &parent);
    assert_eq!(detail["detail"]["reason"], "held_by_forks", "{detail}");
    assert_eq!((head(&f, &parent), snapshot(&ws)), (was, files));
    let intents = f.store().move_intents(&parent).unwrap();
    assert!(
        intents.iter().all(|i| i.state == MoveState::Refused),
        "{intents:?}"
    );
    let beside = std::fs::read_dir(ws.parent().unwrap()).unwrap().count();
    assert_eq!(beside, 1, "the staging directory is gone");
    assert_eq!(enrolled(&f, &parent), Some(PendingSource::Main));

    f.sessions().remove(&child, false, None).unwrap();
    pass(&f);
    assert_eq!(head(&f, &parent), next);
}

/// Once somebody has accepted a move that had failed, the base a session waits
/// for is the one it is on. Then nothing waits, also while it has forks.
#[test]
fn a_held_move_is_forgotten_once_the_session_is_there() {
    let f = Fx::with(&["tool"]);
    let tool = f.rn("tool");
    let parent = f.new_session(&["tool"]);
    let next = advance(&f, "src/next.ts");
    reconcile(&f);
    let sessions = f.sessions();
    let base = sessions.ensure_base(&tool, &next).unwrap();
    let repo = f.git_of("tool").repo_id();
    sessions.arm(SessionSeam::FailAt {
        phase: "move.record".to_owned(),
        errno: libc::ENOSPC,
    });
    let moved = f.lock_write(&tool, || {
        let moved = sessions.move_workspace(&parent, &repo, base.clone(), next.clone());
        assert_eq!(moved.unwrap_err().code, Code::Unknown);
    });
    moved.unwrap();
    let choice = MoveResolution::Accept;
    let accepted = sessions.resolve_failed_move(&parent, &tool, choice);
    accepted.unwrap();
    assert_eq!(head(&f, &parent), next);
    assert_eq!(enrolled(&f, &parent), Some(PendingSource::Main));
    fork(&f, &parent);
    let done = pass(&f);
    let [(who, pending::CatchUp::Dropped(why))] = &done[..] else {
        panic!("{done:?}")
    };
    assert_eq!((who, why.as_str()), (&parent, "stale_base"));
    assert_eq!(enrolled(&f, &parent), None);
}

/// A replay writes the commits of the publish chain again, on a newer origin.
/// A session on one of them goes to its copy, even while it has a fork. The
/// move to a newer main that waits for the fork takes it no further, and takes
/// no other session there.
#[test]
fn a_replay_takes_a_parent_to_the_copy_of_its_commit_and_no_further() {
    let f = Fx::with(&["tool"]);
    let main = f.main("tool");
    let commit = |id: &str| CommitOid::try_from(id.trim().to_owned()).unwrap();
    let set = |name: &str, to: &CommitOid| {
        f.sb.git(&main, &["update-ref", name, to.as_str()]);
    };
    let (chain, anchor) = ("refs/strata/publish/main", "refs/strata/anchor/main");
    let publish = |file: &str| {
        let top = commit(&f.sb.commit(&main, &[(file, b"published\n")], file));
        set(chain, &top);
        top
    };
    let below = f.new_session(&["tool"]);
    let origin = head(&f, &below);
    set(anchor, &origin);
    let first = publish("src/one.ts");
    let on = f.new_session(&["tool"]);
    let second = publish("src/two.ts");
    reconcile(&f);
    let forks = [&below, &on].map(|s| {
        assert_eq!(enrolled(&f, s), Some(PendingSource::Main));
        fork(&f, s)
    });
    assert_eq!(head(&f, &on), first);

    let theirs: &[(&str, &[u8])] = &[("src/theirs.ts", b"theirs\n")];
    let onto = commit(&f.land_on_origin("tool", "main", theirs, "theirs"));
    let git = f.git_of("tool");
    let top = git.replay_commits(&origin, &second, &onto).unwrap();
    let copy = commit(
        &f.sb
            .git(&main, &["rev-parse", &format!("{}^", top.as_str())]),
    );
    let map = [(first.clone(), copy.clone()), (second, top.clone())];
    let heads = [(below.clone(), origin.clone()), (on.clone(), first)];
    let (deps, sessions) = (f.deps_ctx("tool"), f.sessions());
    let ctx = f.ctx(&deps, &sessions);
    let scope = pending::Scope::of(&ctx);
    let plans = pending::plan_replay(scope, &map, &heads).unwrap();
    let planned: Vec<_> = plans
        .iter()
        .map(|p| (&p.session, &*p.planned_head))
        .collect();
    assert_eq!(planned, [(&on, copy.as_str())]);

    set(chain, &top);
    set(anchor, &onto);
    pending::adopt_replay(scope, &plans);
    let pushed = format!("{}:refs/heads/main", top.as_str());
    f.sb.git(&main, &["push", "-q", "origin", &pushed]);
    git.fetch("origin", "main").unwrap();
    let moved = pass(&f);
    assert_eq!(moved.len(), 1, "{moved:?}");
    assert_eq!((head(&f, &on), head(&f, &below)), (copy, origin));
    assert_eq!(enrolled(&f, &below), None, "its old target is on no branch");

    for fork in &forks {
        f.sessions().remove(fork, false, None).unwrap();
    }
    assert_eq!(pass(&f).len(), 2);
    assert_eq!((head(&f, &on), head(&f, &below)), (top.clone(), top));
}

/// A fork that stays behind for good must not keep a dependency proposal open.
#[test]
fn a_dependency_proposal_settles_without_the_forks() {
    let f = Fx::with(&["tool"]);
    let parent = f.new_session(&["tool"]);
    let child = fork(&f, &parent);
    f.sessions().remove(&parent, false, None).unwrap();
    advance(&f, "bun.lock");
    let deps = f.deps_ctx("tool");
    let main = main_follow::prepare(&deps).unwrap().unwrap();
    reconcile(&f);
    let open = || strata_deps::open_proposals(f.store(), Some(&f.rn("tool"))).unwrap();
    assert!(open().iter().any(|p| p.to == main.deps), "{:?}", open());

    let tmp = main_follow::TempTree::new(&f.root()).unwrap();
    let tree = f.git_of("tool").export_tree(&main.tree, &tmp.path());
    tree.unwrap();
    strata_deps::ensure(&deps, &tmp.path()).unwrap();
    main_follow::settle_auto(&deps).unwrap();
    assert_eq!(open(), [], "nobody else is on the old set");
    assert_ne!(f.base_of(&child, "tool").deps, main.deps);
}

#[test]
fn nothing_is_published_from_a_fork() {
    let f = Fx::with(&["tool"]);
    let parent = f.new_session(&["tool"]);
    f.edit(&parent, "tool", &[("src/secret.ts", b"not published\n")]);
    let child = fork(&f, &parent);
    f.edit(&child, "tool", &[("src/mine.ts", b"mine\n")]);
    let cp = f.checkpoint(&child, "tool").id;
    let from_child = group(vec![batch(&child, "tool", cp, &["src/mine.ts"])]);
    let own = f.checkpoint(&parent, "tool").id;
    let of_parent = batch(&parent, "tool", own, &["src/secret.ts"]);
    let beside = group(vec![
        of_parent.clone(),
        batch(&child, "tool", cp, &["src/mine.ts"]),
    ]);

    let (deps, sessions) = (f.deps_ctx("tool"), f.sessions());
    let ctx = f.ctx(&deps, &sessions);
    let refs = f.refs("tool");
    for refused in [&from_child, &beside] {
        let planned = gate::check_cached(&ctx, refused, &Messages::default());
        let published = strata_publish::publish(&ctx, refused, None);
        for e in [planned.unwrap_err(), published.unwrap_err()] {
            assert_eq!(e.code, Code::InvalidInput, "{e:?}");
            assert_eq!(reason(&e), Some("fork_candidate"), "{e:?}");
            assert_eq!(detail_str(&e, "session"), Some(child.as_str()));
            assert_eq!(detail_str(&e, "parent"), Some(parent.as_str()));
        }
    }
    assert_eq!(f.refs("tool"), refs, "no commit was made");
    strata_publish::publish(&ctx, &group(vec![of_parent]), None).unwrap();
}
