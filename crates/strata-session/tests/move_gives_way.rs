//! A move under `strata_apfs::with_walk_stop` gives way up to its swap: the
//! workspace stays as it was and nothing of the move is left. From the swap on
//! it runs to its end.

mod support;

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use strata_session::{MoveReport, SessionSeam, Sessions, baseline_of, walk_activity};
use strata_store::{MoveBaseline, MoveState};
use strata_types::{BaseGen, CommitOid, SessionId};
use support::*;

/// A session behind main, with an ignored build cache for the move to carry.
struct Behind<'a> {
    fx: &'a Fx,
    sessions: Sessions<'a>,
    id: SessionId,
    ws: PathBuf,
    base: BaseGen,
    target: (BaseGen, CommitOid),
}

impl<'a> Behind<'a> {
    fn new(fx: &'a Fx) -> Behind<'a> {
        let (tool, sessions) = (fx.rn("tool"), fx.sessions());
        let made = sessions
            .new(Some("T-5"), std::slice::from_ref(&tool))
            .unwrap();
        let row = &made.manifest.repos[&tool];
        let (ws, base) = (row.path.clone(), row.base.clone());
        fx.sb.write(&ws, ".cache/a/one", b"1");
        let main = fx.main("tool");
        let head = fx.sb.commit(&main, &[("src/up.ts", b"up\n")], "upstream");
        fx.sb.git(&main, &["push", "-q", "origin", "HEAD:main"]);
        let head = CommitOid::try_from(head).unwrap();
        let to = sessions.ensure_base(&tool, &head).unwrap();
        Behind {
            fx,
            sessions,
            id: made.manifest.id,
            ws,
            base,
            target: (to, head),
        }
    }

    fn go(&self, baseline: &MoveBaseline) -> strata_session::Result<MoveReport> {
        let (base, head) = self.target.clone();
        let repo = self.fx.gits[&self.fx.rn("tool")].repo_id();
        self.sessions
            .move_workspace_auto(&self.id, &repo, base, head, None, baseline)
    }

    fn baseline(&self) -> MoveBaseline {
        baseline_of(&walk_activity(&self.ws).unwrap())
    }

    /// The move, asked to give way while it stands at `phase`.
    fn stopped_at(&self, phase: &str) -> strata_session::Result<MoveReport> {
        let (baseline, stop) = (self.baseline(), Arc::new(AtomicBool::new(false)));
        self.sessions.arm(SessionSeam::PauseAt {
            phase: phase.into(),
        });
        std::thread::scope(|s| {
            let moving =
                s.spawn(|| strata_apfs::with_walk_stop(stop.clone(), || self.go(&baseline)));
            self.sessions.wait_paused();
            stop.store(true, Ordering::SeqCst);
            self.sessions.release();
            moving.join().unwrap()
        })
    }

    fn on_target(&self) -> bool {
        let rec = self.fx.store().session(&self.id).unwrap().unwrap();
        let now = &rec.manifest.repos[&self.fx.rn("tool")].base;
        assert!(*now == self.base || *now == self.target.0);
        *now == self.target.0
    }

    /// Entries in the session's directory that a move put there.
    fn stagings(&self) -> Vec<String> {
        let dir = self.ws.parent().unwrap();
        let names = std::fs::read_dir(dir).unwrap();
        let names = names.map(|e| e.unwrap().file_name().into_string().unwrap());
        names
            .filter(|n| n.starts_with(strata_session::MOVE_STAGING_PREFIX))
            .collect()
    }

    fn states(&self) -> Vec<MoveState> {
        let all = self.fx.store().move_intents(&self.id).unwrap();
        all.iter().map(|i| i.state).collect()
    }
}

#[test]
fn a_move_is_taken_back_at_every_step_of_its_preparation() {
    let fx = Fx::with(&["tool"]);
    let b = Behind::new(&fx);
    for (n, phase) in ["move.prepare", "move.carry", "move.recheck"]
        .iter()
        .enumerate()
    {
        let error = b.stopped_at(phase).unwrap_err();
        assert!(strata_session::stopped(&error), "{phase}: {error:?}");
        assert!(!b.on_target(), "{phase}");
        assert!(!b.ws.join("src/up.ts").exists(), "{phase}");
        assert_eq!(b.states(), vec![MoveState::Refused; n + 1], "{phase}");
        assert_eq!(b.stagings(), Vec::<String>::new(), "{phase}");
    }
    // Nothing stands in the way of the next one.
    b.go(&b.baseline()).unwrap();
    assert!(b.on_target());
    assert!(b.ws.join(".cache/a/one").is_file());
}

#[test]
fn a_move_that_has_reached_its_swap_is_finished() {
    let fx = Fx::with(&["tool"]);
    let b = Behind::new(&fx);
    let report = b.stopped_at("move.swap").unwrap();
    assert!(b.on_target() && b.ws.join("src/up.ts").is_file());
    assert_eq!(b.states(), [MoveState::Done]);
    // Only the judgement of the old tree gave way. The worker makes it.
    assert!(report.old_tree.unwrap().is_dir());
}

#[test]
fn a_move_told_to_stop_before_it_starts_leaves_no_intent() {
    let fx = Fx::with(&["tool"]);
    let b = Behind::new(&fx);
    let (baseline, stop) = (b.baseline(), Arc::new(AtomicBool::new(true)));
    let error = strata_apfs::with_walk_stop(stop, || b.go(&baseline)).unwrap_err();
    assert!(strata_session::stopped(&error), "{error:?}");
    assert_eq!(b.states(), []);
    assert!(!b.on_target() && b.stagings().is_empty());
}

/// The clone of the base is the longest step, and one call that makes all of it
/// could not be interrupted.
#[test]
fn a_move_gives_way_while_it_clones_the_base() {
    let fx = Fx::with(&["tool"]);
    let b = Behind::new(&fx);
    let (baseline, stop) = (b.baseline(), Arc::new(AtomicBool::new(false)));
    let (raise, cloning) = (stop.clone(), Cell::new(false));
    strata_apfs::seams::set_before_open(Some(Box::new(move |_, name| {
        let name = name.to_string_lossy();
        raise.fetch_or(cloning.get() && name == "package.json", Ordering::SeqCst);
        let staging = name.starts_with(strata_session::MOVE_STAGING_PREFIX);
        cloning.set(cloning.get() || staging);
    })));
    let result = strata_apfs::with_walk_stop(stop, || b.go(&baseline));
    strata_apfs::seams::set_before_open(None);
    let error = result.unwrap_err();
    assert!(strata_session::stopped(&error), "{error:?}");
    assert_eq!(b.states(), [MoveState::Refused]);
    assert!(!b.on_target() && b.stagings().is_empty());
}

/// The quiet check cannot tell a stop from a busy workspace, unless the stop
/// comes through as what it is.
#[test]
fn a_stopped_quiet_check_is_no_recent_write() {
    let fx = Fx::with(&["tool"]);
    let b = Behind::new(&fx);
    let check = || strata_session::idle_activity(&b.ws, Duration::ZERO);
    let stop = Arc::new(AtomicBool::new(true));
    let error = strata_apfs::with_walk_stop(stop, check).unwrap_err();
    assert!(strata_session::stopped(&error), "{error:?}");
    assert!(check().unwrap().is_ok());
}
