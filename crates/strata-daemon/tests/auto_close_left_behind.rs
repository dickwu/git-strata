//! v0.3.19: a deps proposal for a commit that main has gone past. Nobody can
//! approve it (`HeadMoved`, `main_moved`), it held every session of the repo
//! open, and a session that a scene keeps behind main filed it with each retry
//! of its move. Seen on 0.3.17 with `sync.deps = "apply"`.
mod support;

use std::fs;
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use strata_daemon::handlers::{Server, Trackers, catch_up_pass};
use strata_daemon::main_sync;
use strata_daemon::startup::{Core, Daemon};
use strata_deps::{Proposal, ProposalOrigin, ProposalState, ProposeArgs};
use strata_store::{Lifecycle, MoveState};
use strata_types::{Code, CommitOid, SessionId, SyncDeps, WorkspaceState};
use support::close::{self, ok};
use support::*;

const REPO: &str = "tool";

/// Main gets `file` on origin, and the daemon hears of it.
fn main_goes_on(fx: &Dfx, core: &Core, file: (&str, &[u8])) -> CommitOid {
    let main = fx.main(REPO);
    let head = fx.sb.commit(&main, &[file], "main goes on");
    fx.sb.git(&main, &["push", "-q", "origin", "main"]);
    let repo = repo_name(REPO);
    core.gits[&repo].fetch("origin", "main").unwrap();
    main_sync::reconcile(core, &repo).unwrap();
    // As the background installer does; nothing in `confirm` mode.
    main_sync::deps_auto_pass(core, &repo).unwrap();
    CommitOid::try_from(head).unwrap()
}

fn workspace(core: &Core, s: &SessionId) -> WorkspaceState {
    let row = core.store.session(s).unwrap().unwrap();
    row.manifest.repos[&repo_name(REPO)].clone()
}

fn lifecycle(core: &Core, s: &SessionId) -> Lifecycle {
    core.store.session(s).unwrap().unwrap().lifecycle
}

fn proposals(core: &Core) -> Vec<Proposal> {
    let rows = core.store.proposals(Some(&repo_name(REPO)), false).unwrap();
    rows.iter()
        .map(|r| strata_deps::get_proposal(&core.store, r.id).unwrap())
        .collect()
}

fn pending(core: &Core) -> Proposal {
    let all = proposals(core).into_iter();
    let mut open = all.filter(|p| p.state == ProposalState::Pending);
    let p = open.next().expect("a Pending");
    assert_eq!(open.next(), None);
    p
}

fn deps_ctx<T>(core: &Core, f: impl FnOnce(&strata_deps::Ctx) -> T) -> T {
    let repo = repo_name(REPO);
    f(&strata_deps::Ctx {
        store: &core.store,
        paths: &core.config.paths,
        repo: &repo,
        cfg: &core.config.repos[&repo],
        git: &core.gits[&repo],
        env: &core.env,
        locks: &core.locks,
    })
}

/// What `deps approve` does with `p` once the human has confirmed it.
fn approvable(core: &Core, p: &Proposal) -> strata_deps::Result<()> {
    deps_ctx(core, |ctx| strata_deps::plan_rollout(ctx, p.id, &[], true)).map(|_| ())
}

/// The state of `dsgnmac2`. A session's move to `first` stopped with a scene,
/// main went on to another deps set and then to `tip`, and a new session is at
/// `tip`.
struct Behind {
    stuck: SessionId,
    /// The stopped move of `stuck`.
    n: u64,
    clean: SessionId,
    first: CommitOid,
    tip: CommitOid,
    /// Main's proposal for `first`, superseded since.
    old: Proposal,
}

fn behind(fx: &Dfx, core: &Core, server: &Server<'_, '_>) -> Behind {
    let repo = repo_name(REPO);
    let now = SystemTime::now;
    let stuck = close::new_only(server, &[REPO]);
    let first = main_goes_on(fx, core, ("bun.lock", b"lock v2\n"));
    let old = pending(core);
    assert_eq!(old.head.as_ref(), Some(&first));

    let at = workspace(core, &stuck);
    let staging = at.path.with_file_name(".stopped");
    let store = &core.store;
    let n = store
        .begin_move(&stuck, &repo, &at.base, &at.head, &staging, now())
        .unwrap();
    let (from, to) = (MoveState::Preparing, MoveState::Swapping);
    assert!(
        store
            .set_move_state(&stuck, &repo, n, from, to, Some(&[]), now())
            .unwrap()
    );
    store
        .fail_move(&stuck, &repo, n, &json!({ "scene": true }), now())
        .unwrap();

    main_goes_on(fx, core, ("bun.lock", b"lock v3\n"));
    let tip = main_goes_on(fx, core, ("README.md", b"readme\n"));
    let clean = close::new_only(server, &[REPO]);
    let at = workspace(core, &clean);
    let main = store.deps_main(&repo).unwrap().unwrap();
    assert_eq!((&at.head, &main.head), (&tip, &tip));
    assert_eq!(at.base.deps, main.set);
    assert_ne!(old.to, main.set);
    Behind {
        stuck,
        n,
        clean,
        first,
        tip,
        old,
    }
}

/// T2 at a time when the backoff of every row has passed.
fn retry(core: &Core, d: &Daemon<'_>) {
    let hour = Duration::from_secs(3600);
    for (_, rows) in catch_up_pass(d, SystemTime::now() + hour) {
        for (s, out) in rows.unwrap() {
            assert!(out.is_ok(), "{s}: {out:?}");
        }
    }
    assert!(core.locks.holds().is_empty());
}

/// `s` lands an edit: the publish closes it when nothing holds it.
fn land(core: &Core, server: &Server<'_, '_>, s: &SessionId) -> Value {
    fs::write(ws(core, s, REPO).join("mine.txt"), "mine\n").unwrap();
    ok(close::publish(server, core, s, REPO, &["mine.txt"]))
}

fn fixture(deps: SyncDeps) -> Dfx {
    let mut fx = close::opted_in(&[REPO]);
    fx.config.repos.get_mut(&repo_name(REPO)).unwrap().sync.deps = deps;
    fx.write_config();
    fx
}

#[test]
fn a_stuck_sessions_retries_do_not_hold_a_clean_session() {
    for deps in [SyncDeps::Apply, SyncDeps::Confirm] {
        let fx = fixture(deps);
        let core = fx.prepare().unwrap();
        let d = Daemon::start(&core).unwrap();
        let trackers = Trackers::new(&core);
        let server = Server::new(&d, &trackers);
        let b = behind(&fx, &core, &server);
        let own = pending(&core);
        assert_eq!((own.head.as_ref(), &own.from), (Some(&b.tip), &b.old.to));
        let filed = proposals(&core);

        for _ in 0..2 {
            retry(&core, &d);
            let row = core
                .store
                .rebase_pending_of(&b.stuck, &repo_name(REPO))
                .unwrap();
            assert_eq!(row.unwrap().head.as_deref(), Some(b.first.as_str()));
            assert_eq!(proposals(&core), filed, "{deps:?}");
        }
        approvable(&core, &own).unwrap();

        let out = land(&core, &server, &b.clean);
        assert_eq!(out["closed"], true, "{deps:?}: {out}");
        assert_eq!(lifecycle(&core, &b.clean), Lifecycle::Removed);
        // The stuck session still waits for main's set.
        assert_eq!(lifecycle(&core, &b.stuck), Lifecycle::Active);
        assert_eq!(pending(&core).to, own.to);
    }
}

#[test]
fn a_proposal_that_an_older_daemon_left_behind_goes_with_the_next_look_at_main() {
    // Seen by the pass of T2, or first by the publish that wants to close.
    for (by_t2, from_session) in [(true, false), (false, false), (true, true), (false, true)] {
        let fx = fixture(SyncDeps::Apply);
        let core = fx.prepare().unwrap();
        let d = Daemon::start(&core).unwrap();
        let trackers = Trackers::new(&core);
        let server = Server::new(&d, &trackers);
        let b = behind(&fx, &core, &server);
        let own = pending(&core);
        let repo = repo_name(REPO);

        // An old retry or a late promotion of the stuck session's draft.
        let left = core.locks.with_repo(&repo, || {
            let args = ProposeArgs {
                origin: if from_session {
                    ProposalOrigin::Session {
                        session: b.stuck.clone(),
                    }
                } else {
                    ProposalOrigin::Main
                },
                from: b.old.from.clone(),
                from_inputs: b.old.from_inputs.clone(),
                from_head: b.old.from_head.clone(),
                to: b.old.to.clone(),
                to_inputs: b.old.to_inputs.clone(),
                tree: b.old.tree.clone(),
                head: b.old.head.clone(),
            };
            deps_ctx(&core, |ctx| strata_deps::propose(ctx, args))
        });
        let left = left.unwrap();
        assert_eq!(pending(&core), left);
        let refused = approvable(&core, &left).unwrap_err();
        assert_eq!(refused.code, Code::HeadMoved);
        assert_eq!(reason(&refused), Some("main_moved"));

        if by_t2 {
            retry(&core, &d);
            let now = pending(&core);
            assert_eq!((&now.origin, &now.to), (&own.origin, &own.to));
            assert_eq!(now.head.as_ref(), Some(&b.tip));
            let state = strata_deps::get_proposal(&core.store, left.id)
                .unwrap()
                .state;
            assert_eq!(state, ProposalState::Superseded { by: now.id });
            approvable(&core, &now).unwrap();
            let filed = proposals(&core);
            retry(&core, &d);
            assert_eq!(proposals(&core), filed);
        }
        let out = land(&core, &server, &b.clean);
        assert_eq!(
            out["closed"], true,
            "by T2 {by_t2}, session {from_session}: {out}"
        );
        assert_eq!(lifecycle(&core, &b.clean), Lifecycle::Removed);

        // It is a real proposal: it stays open for the stuck session, and is
        // applied when that one has followed main.
        let waits = pending(&core);
        assert_eq!(waits.to, own.to);
        assert_ne!(workspace(&core, &b.stuck).base.deps, own.to);
        let at = SystemTime::now();
        core.store
            .resolve_move(&b.stuck, &repo, b.n, false, at)
            .unwrap();
        retry(&core, &d);
        assert_eq!(workspace(&core, &b.stuck).base.deps, own.to);
        let after = strata_deps::get_proposal(&core.store, waits.id).unwrap();
        assert_eq!(after.state, ProposalState::Applied);
    }
}
