//! How the daemon paces the catch-up pass (`pending::Pace`). A turn that gives
//! way is no attempt: the row stays as it was, so no backoff keeps the session
//! behind. A session that nobody uses gets no turn, and its row says so.

mod support;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde_json::json;
use strata_publish::main_follow::{prepare, reconcile_locked};
use strata_publish::pending::{CatchUp, Pace, catch_up_with_preview};
use strata_publish::seams::{self, FailPoint};
use strata_publish::{
    Ctx, MovePolicy, PublishFault, PublishLocks, RebaseReport, Result, anchor_ref, chain_ref,
    publish, rebase_session_with,
};
use strata_store::{PendingSource, RebasePending, ReplayPlan, SESSION_IDLE};
use strata_types::{BaseGen, Code, CommitOid, RepoName, SessionId, StrataError};
use support::*;

/// The fixture's locks in T2's no-wait form. The repo's `raise_at`th take
/// brings the row's flag up: a request comes in while the attempt runs. At the
/// `held_at`th take somebody else has the lock: a `holder` of that origin.
struct Locks<'a> {
    fx: &'a Fx,
    stop: &'a Arc<AtomicBool>,
    raise_at: usize,
    held_at: usize,
    holder: &'static str,
    takes: AtomicUsize,
}

impl<'a> Locks<'a> {
    fn new(fx: &'a Fx, stop: &'a Arc<AtomicBool>, raise_at: usize, held_at: usize) -> Self {
        let takes = AtomicUsize::new(0);
        Locks {
            fx,
            stop,
            raise_at,
            held_at,
            holder: "background",
            takes,
        }
    }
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
        let take = self.takes.fetch_add(1, Ordering::SeqCst) + 1;
        if take == self.raise_at {
            self.stop.store(true, Ordering::SeqCst);
        }
        if take == self.held_at {
            let detail = json!({ "holder_origin": self.holder });
            return Err(StrataError::new(Code::Busy, "somebody has the lock").with_detail(detail));
        }
        self.fx.with_repo(repo, f)
    }

    fn waits(&self) -> bool {
        false
    }
}

struct Turn<'a>(&'a Arc<AtomicBool>);

impl Pace for Turn<'_> {
    fn turn(&self, _: &RebasePending, _: bool, f: &mut dyn FnMut(&Arc<AtomicBool>)) {
        f(self.0);
    }
}

/// Whether `publish` and `sync` need the move, turn by turn.
#[derive(Default)]
struct Needed(Mutex<Vec<bool>>);

impl Pace for Needed {
    fn turn(&self, _: &RebasePending, needed: bool, f: &mut dyn FnMut(&Arc<AtomicBool>)) {
        self.0.lock().unwrap().push(needed);
        f(&Arc::default());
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
    fn turn(&self, _: &RebasePending, _: bool, f: &mut dyn FnMut(&Arc<AtomicBool>)) {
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

/// A session based on a commit that a push replaced with a copy. Its row is on
/// the copy, which the push took to origin.
fn replaced() -> (Fx, SessionId) {
    replaced_by(|fx| land(fx, "own.txt"))
}

/// The same, but the push did not get through: only the chain has the copy.
fn replaced_unpushed() -> (Fx, SessionId) {
    replaced_by(|fx| {
        let main = fx.main("tool");
        let head = fx.sb.commit(&main, &[("own.txt", b"up\n")], "own.txt");
        fx.sb
            .git(&main, &["update-ref", &anchor_ref("main"), "HEAD~1"]);
        fx.sb.git(&main, &["update-ref", &chain_ref("main"), &head]);
        CommitOid::try_from(head).unwrap()
    })
}

fn replaced_by(copy: impl Fn(&Fx) -> CommitOid) -> (Fx, SessionId) {
    let mut fx = Fx::with(&["tool"]);
    fx.cfg_mut("tool").rebase.quiet_secs = 0;
    let main = fx.main("tool");
    land(&fx, "own.txt");
    let id = fx.new_session(&["tool"]);
    fx.sb.git(&main, &["reset", "-q", "--hard", "HEAD~1"]);
    fx.sb.git(&main, &["push", "-q", "-f", "origin", "main"]);
    land(&fx, "up.txt");
    to_copy(&fx, &id, &copy(&fx));
    (fx, id)
}

/// What a push that replaced `id`'s own commit with `copy` leaves.
fn to_copy(fx: &Fx, id: &SessionId, copy: &CommitOid) {
    let (tool, now) = (repo_name("tool"), SystemTime::now());
    let plan = ReplayPlan {
        session: id.clone(),
        planned_head: copy.to_string(),
        planned_tree: fx.git_of("tool").tree_of(copy).unwrap().to_string(),
    };
    fx.store().plan_replay(&tool, &[plan], now).unwrap();
    let settled = fx
        .store()
        .settle_planned(id, &tool, copy.as_str(), true, now);
    assert!(settled.unwrap());
    assert_eq!(row(fx, id).unwrap().source, PendingSource::Replay);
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
    only(passed(&Locks::new(fx, stop, raise_at, 0), pace))
}

fn only(mut rows: Vec<(SessionId, CatchUp)>) -> CatchUp {
    assert_eq!(rows.len(), 1);
    rows.remove(0).1
}

/// What one pass did with each row.
fn passed(locks: &Locks, pace: &dyn Pace) -> Vec<(SessionId, CatchUp)> {
    passed_at(locks, pace, SystemTime::now() + Duration::from_secs(1))
}

fn passed_at(locks: &Locks, pace: &dyn Pace, now: SystemTime) -> Vec<(SessionId, CatchUp)> {
    let fx = locks.fx;
    let (deps, sessions) = (fx.deps_ctx("tool"), fx.sessions());
    let ctx = Ctx {
        locks,
        ..fx.ctx(&deps, &sessions)
    };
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

/// A base is built in one piece, which takes a while. A move that is to give way
/// does not begin with that.
#[test]
fn no_base_is_built_for_a_move_that_gives_way() {
    let (fx, id) = behind();
    let before = row(&fx, &id).expect("the session is behind");
    let stop = Arc::default();
    let paused = seams::pause(fx.git_of("tool"), PublishFault::PauseBeforeBase);
    let done = std::thread::scope(|s| {
        let running = s.spawn(|| paced(&fx, &Turn(&stop), &stop, 0));
        paused.wait_until_paused();
        stop.store(true, Ordering::SeqCst);
        paused.release();
        running.join().unwrap()
    });
    assert_eq!(done, CatchUp::Yielded);
    assert_eq!(row(&fx, &id).as_ref(), Some(&before));
    assert!(!is_built(&fx, &before));
}

/// Whether there is a base for the move of `behind`.
fn is_built(fx: &Fx, behind: &RebasePending) -> bool {
    let base = BaseGen {
        repo: repo_name("tool"),
        tree: behind.tree.clone().unwrap().try_into().unwrap(),
        deps: fx.base_of(&behind.session, "tool").deps,
    };
    fx.store().has_base_gen(&base).unwrap()
}

/// A publish moves its session itself, but it can run for as long as many passes.
/// None of them begins a move that has to end at the session's queue. One that was
/// under way when the publish came is no attempt.
#[test]
fn a_session_is_left_to_its_own_publish() {
    for under_way in [false, true] {
        let (fx, id) = behind();
        let before = row(&fx, &id).expect("the session is behind");
        let saved = fx.checkpoint(&id, "tool");
        let mine = group(vec![batch(&id, "tool", saved.id, &["mine.txt"])]);
        let publish = || {
            fx.store().record_publish(&mine, SystemTime::now()).unwrap();
            row(&fx, &id)
        };
        let (planned, done) = if under_way {
            let paused = seams::pause(fx.git_of("tool"), PublishFault::PauseBeforeBase);
            std::thread::scope(|s| {
                let running = s.spawn(|| pass(&fx, false, 0));
                paused.wait_until_paused();
                let planned = publish();
                paused.release();
                (planned, running.join().unwrap())
            })
        } else {
            (publish(), pass(&fx, false, 0))
        };
        assert_eq!(done, CatchUp::Yielded);
        assert_eq!(row(&fx, &id), planned);
        assert_eq!(is_built(&fx, &before), under_way);
    }
}

/// What the move gives way to can have its lock first, and so can a request that
/// stops no move. That ends the attempt as busy, but it is no reason to put the
/// session off.
#[test]
fn a_lock_that_more_urgent_work_has_is_no_attempt() {
    let (fx, id) = behind();
    let before = row(&fx, &id).expect("the session is behind");
    // The lock of the move, which another holder has.
    let held = |raise_at, holder| {
        let stop = Arc::default();
        let locks = Locks {
            holder,
            ..Locks::new(&fx, &stop, raise_at, 2)
        };
        only(passed(&locks, &Turn(&stop)))
    };
    assert_eq!(held(2, "background"), CatchUp::Yielded);
    assert_eq!(held(0, "request"), CatchUp::Yielded);
    assert_eq!(row(&fx, &id).as_ref(), Some(&before));
    let done = held(0, "background");
    let CatchUp::Attempted(RebaseReport::Deferred { reason, .. }) = &done else {
        panic!("{done:?}");
    };
    let after = row(&fx, &id).unwrap();
    assert_eq!((reason.as_str(), after.attempts), ("busy", 1));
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
    let stop = Arc::default();
    let done = passed(&Locks::new(&fx, &stop, 0, 0), &UntilOneMoved::default());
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

/// `publish` and `sync` refuse a checkout whose commit was replaced. One whose
/// commit has got to main in some other way they take as it is.
#[test]
fn a_move_is_needed_while_the_checkout_is_refused() {
    let replaced = (replaced(), true);
    let (fx, id) = behind();
    let main = row(&fx, &id).unwrap().head.unwrap();
    to_copy(&fx, &id, &main.try_into().unwrap());
    for ((fx, id), needed) in [replaced, ((fx, id), false), (behind(), false)] {
        let pace = Needed::default();
        let done = paced(&fx, &pace, &Arc::default(), 0);
        let moved = matches!(done, CatchUp::Attempted(RebaseReport::Moved { .. }));
        assert!(moved, "{done:?}");
        assert_eq!(*pace.0.lock().unwrap(), [needed]);
        assert_eq!(row(&fx, &id), None);
    }
}

/// Its `publish` and `sync` are refused until it is over, and the turns of the
/// others can take an hour.
#[test]
fn a_needed_move_has_the_first_turn() {
    let (fx, _) = behind_with(3);
    let last = fx.store().rebase_pending(None).unwrap().pop().unwrap();
    let copy = CommitOid::try_from(last.head.unwrap()).unwrap();
    to_copy(&fx, &last.session, &copy);
    let done = passed(&Locks::new(&fx, &Arc::default(), 0, 0), &());
    assert_eq!((done.len(), &done[0].0), (3, &last.session));
}

/// Until a needed move is made, `publish` and `sync` refuse the checkout. So the
/// wait for another try does not grow, as it does for one that is only behind, and
/// for one that no try gets past a conflict.
#[test]
fn a_needed_move_is_tried_again_after_one_quiet_period() {
    let (tool, quiet) = (repo_name("tool"), Duration::from_secs(120));
    let cases = [
        (replaced(), "open_files", true),
        (replaced(), "conflicts", false),
        (behind(), "open_files", false),
    ];
    for ((mut fx, id), reason, soon) in cases {
        fx.cfg_mut("tool").rebase.quiet_secs = quiet.as_secs();
        let rev = row(&fx, &id).unwrap().rev;
        for _ in 0..3 {
            let (store, now) = (fx.store(), SystemTime::now());
            let put_off = store.defer_pending(&id, &tool, rev, reason, &json!({}), now);
            assert!(put_off.unwrap());
        }
        let last = row(&fx, &id).unwrap().last_at;
        let stop = Arc::default();
        let locks = Locks::new(&fx, &stop, 0, 0);
        let after = |wait| only(passed_at(&locks, &Turn(&stop), last + wait));
        assert_eq!(after(quiet / 2), CatchUp::NotDue);
        let again = after(quiet);
        let tried = matches!(again, CatchUp::Attempted(_));
        assert_eq!(tried, soon, "{reason}: {again:?}");
    }
}

const WAIT: &str = "wait: a push replaced this commit, and the daemon moves";
const PUSH: &str = "ask the human to run git-strata push tool: ";
const APPROVE: &str = "ask the human to approve cd ~ && git-strata sync --session";

/// What the refusal of a publish from `id`'s `tool` says to do.
fn fix_of(fx: &Fx, id: &SessionId) -> String {
    fx.edit(id, "tool", &[("mine.txt", b"mine\n")]);
    let saved = fx.checkpoint(id, "tool");
    let (deps, sessions) = (fx.deps_ctx("tool"), fx.sessions());
    let mine = group(vec![batch(id, "tool", saved.id, &["mine.txt"])]);
    let refused = publish(&fx.ctx(&deps, &sessions), &mine, None).unwrap_err();
    let detail = refused.detail.unwrap();
    assert_eq!(detail["reason"], "base_not_on_main");
    detail["fix"].as_str().unwrap().to_owned()
}

/// The refusal of a checkout whose commit was replaced says what its move waits
/// for. If the repo pushes and origin has no copy yet, that is a person: no pass
/// sends it.
#[test]
fn a_refused_checkout_says_what_its_move_waits_for() {
    let cases = [
        (replaced(), true, WAIT),
        (replaced_unpushed(), true, PUSH),
        (replaced_unpushed(), false, WAIT),
    ];
    for ((mut fx, id), pushes, says) in cases {
        fx.cfg_mut("tool").publish.push = pushes;
        let fix = fix_of(&fx, &id);
        assert!(fix.starts_with(says), "{fix}");
        // An agent that cannot leave its workspace has a way out as well.
        let way_out = fix.contains(APPROVE) && fix.contains(" --accept-diverged: ");
        assert_eq!(way_out, says == WAIT, "{fix}");
        let left = pass(&fx, false, 0) == CatchUp::Unpushed;
        assert_eq!(left, says == PUSH);
    }
}

/// No wait gets the move past these. A `sync` that a person approves does, where it
/// goes to a commit that has the copy in it. Nobody is sent to one that does not.
#[test]
fn a_move_that_no_wait_helps_names_who_can_make_it() {
    let follows: fn(&mut Fx) = |_| {};
    let stays: fn(&mut Fx) = |fx| fx.cfg_mut("tool").sync.follow_main = Some(false);
    // Origin has moved on, so main is there again, and only the chain has the copy.
    let left_out: fn(&mut Fx) = |fx| {
        let main = fx.main("tool");
        fx.sb.git(&main, &["reset", "-q", "--hard", "HEAD~1"]);
        land(fx, "later.txt");
        fx.cfg_mut("tool").publish.push = false;
    };
    let tool = repo_name("tool");
    for (fixture, setup, syncs) in [
        (replaced as fn() -> (Fx, SessionId), follows, true),
        (replaced, stays, false),
        (replaced_unpushed, left_out, false),
    ] {
        for (reason, by_hand) in [("conflicts", "git show"), ("deps_changed", "move_source")] {
            let (mut fx, id) = fixture();
            setup(&mut fx);
            let (rev, now) = (row(&fx, &id).unwrap().rev, SystemTime::now());
            let store = fx.store();
            let put_off = store.defer_pending(&id, &tool, rev, reason, &json!({}), now);
            assert!(put_off.unwrap());
            let fix = fix_of(&fx, &id);
            assert_eq!(fix.starts_with(APPROVE), syncs, "{fix}");
            assert_eq!(fix.contains("--accept-diverged"), syncs, "{fix}");
            assert_eq!(fix.starts_with(WAIT) && fix.contains(by_hand), !syncs);
        }
    }
}

/// Where no `sync` helps, the session makes room for the copy itself.
#[test]
fn a_file_as_in_the_copy_is_no_conflict() {
    let (mut fx, id) = replaced();
    fx.cfg_mut("tool").sync.follow_main = Some(false);
    let ws = fx.ws(&id, "tool");
    fx.sb.write(&ws, "up.txt", b"mine\n");
    let refused = pass(&fx, false, 0);
    let CatchUp::Attempted(RebaseReport::Deferred { reason, .. }) = &refused else {
        panic!("{refused:?}");
    };
    assert_eq!(reason, "conflicts");
    let copy = row(&fx, &id).unwrap().head.unwrap();
    let theirs = fx.sb.git(&ws, &["show", &format!("{copy}:up.txt")]);
    fx.sb.write(&ws, "up.txt", format!("{theirs}\n").as_bytes());
    let done = pass(&fx, false, 0);
    let moved = matches!(done, CatchUp::Attempted(RebaseReport::Moved { .. }));
    assert!(moved, "{done:?}");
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
            to_copy(&fx, &id, &head.try_into().unwrap());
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
