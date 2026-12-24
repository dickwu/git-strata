//! §5.7.1: a seed cache changes trees by rename, right after the swap. No walk
//! and no clone goes through it, and nothing that is written to it gets lost.

mod support;

use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::slice;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use strata_session::{
    MOVE_STAGING_PREFIX, MoveReport, MoveResolution, OldTreeKey, OldTreeOutcome, SessionSeam,
    Sessions, activity_scope, baseline_of, changed_since, walk_activity_scoped,
};
use strata_store::{ActivityScope, MoveBaseline};
use strata_types::{BaseGen, CommitOid, RepoConfig, SessionId, StrataError};
use support::*;

/// One cache in the root of the workspace, and two beside sources.
const CACHES: [&str; 3] = [".cache", "src/out", "src/target"];
/// What a build has left in each of them, where cargo would put it.
const UNIT: &str = "debug/build/app/0a1b/out/unit.o";
const OUT: &str = "debug/build/app/0a1b/out";

#[derive(Clone, Copy, Debug)]
enum Policy {
    Explicit,
    Agent,
    Auto,
}

fn tool() -> Fx {
    let mut fx = Fx::with(&["tool"]);
    let cfg = fx.cfg_mut("tool");
    cfg.seed_caches = rps(&CACHES);
    cfg.rebase.quiet_secs = 0;
    let ignore = b"node_modules/\n.cache/\ntarget/\nout/\n*.log\n";
    push(&fx, &[(".gitignore", ignore)]);
    fx
}

fn push(fx: &Fx, files: &[(&str, &[u8])]) -> CommitOid {
    let main = fx.main("tool");
    let head = fx.sb.commit(&main, files, "upstream");
    fx.sb.git(&main, &["push", "-q", "origin", "HEAD:main"]);
    CommitOid::try_from(head).unwrap()
}

/// A session with built caches, and main a commit ahead of it.
struct Behind<'a> {
    fx: &'a Fx,
    sessions: Sessions<'a>,
    id: SessionId,
    ws: PathBuf,
    to: (BaseGen, CommitOid),
    /// Up when something more urgent wants an `Auto` move to give way.
    urgent: Arc<AtomicBool>,
}

impl<'a> Behind<'a> {
    fn new(fx: &'a Fx) -> Behind<'a> {
        Behind::by(fx, &[("src/up.ts", b"up\n")])
    }

    fn by(fx: &'a Fx, upstream: &[(&str, &[u8])]) -> Behind<'a> {
        let (repo, sessions) = (fx.rn("tool"), fx.sessions());
        let made = sessions.new(Some("T-5"), slice::from_ref(&repo)).unwrap();
        let ws = made.manifest.repos[&repo].path.clone();
        for cache in CACHES {
            fx.sb.write(&ws, &format!("{cache}/{UNIT}"), b"object\n");
        }
        let head = push(fx, upstream);
        let to = (sessions.ensure_base(&repo, &head).unwrap(), head);
        Behind {
            fx,
            sessions,
            id: made.manifest.id,
            ws,
            to,
            urgent: Arc::default(),
        }
    }

    fn scope(&self) -> ActivityScope {
        self.scope_under(&self.fx.config.repos[&self.fx.rn("tool")])
    }

    fn scope_under(&self, cfg: &RepoConfig) -> ActivityScope {
        let (fx, repo) = (self.fx, self.fx.rn("tool"));
        let row = fx.store().session(&self.id).unwrap().unwrap();
        let ws = &row.manifest.repos[&repo];
        activity_scope(cfg, &fx.gits[&repo], fx.store(), ws).unwrap()
    }

    fn baseline(&self) -> MoveBaseline {
        baseline_of(&walk_activity_scoped(&self.ws, &self.scope(), &[]).unwrap())
    }

    fn go(&self, policy: Policy, baseline: &MoveBaseline) -> strata_session::Result<MoveReport> {
        let (s, id, (base, head)) = (&self.sessions, &self.id, self.to.clone());
        let repo = &self.fx.gits[&self.fx.rn("tool")].repo_id();
        match policy {
            Policy::Explicit => s.move_workspace(id, repo, base, head),
            Policy::Agent => s.move_workspace_agent(id, repo, base, head, None, baseline),
            Policy::Auto => s.move_workspace_auto(id, repo, base, head, None, baseline),
        }
    }

    /// An `Auto` move. `meanwhile` runs while it stands at `phase`.
    fn go_with(&self, phase: &str, meanwhile: impl FnOnce()) -> strata_session::Result<MoveReport> {
        let baseline = self.baseline();
        self.sessions.arm(SessionSeam::PauseAt {
            phase: phase.into(),
        });
        std::thread::scope(|s| {
            let moving = s.spawn(|| {
                let go = || self.go(Policy::Auto, &baseline);
                strata_apfs::with_walk_stop(self.urgent.clone(), go)
            });
            self.sessions.wait_paused();
            meanwhile();
            self.sessions.release();
            moving.join().unwrap()
        })
    }

    fn key(&self) -> OldTreeKey {
        let moves = self.fx.store().move_intents(&self.id).unwrap();
        OldTreeKey {
            session: self.id.clone(),
            repo: self.fx.rn("tool"),
            n: moves.last().unwrap().n,
        }
    }

    /// The paths in the late-write notice of the last move.
    fn late_writes(&self) -> Vec<String> {
        let key = self.key();
        let row = self
            .fx
            .store()
            .move_activity(&key.session, &key.repo, key.n);
        let notice = row.unwrap().and_then(|row| row.late_writes);
        notice.map_or(Vec::new(), |n| {
            serde_json::from_value(n["paths"].clone()).unwrap()
        })
    }

    /// One check of `old` by the old-tree worker.
    fn judge(&self, old: &Path) -> OldTreeOutcome {
        let stop = Arc::default();
        self.sessions
            .check_old_tree(&self.key(), old, ino(old), &stop)
            .unwrap()
    }
}

fn ino(path: &Path) -> u64 {
    fs::symlink_metadata(path).unwrap().ino()
}

/// Where the old tree of `ws` is while its move is past the swap.
fn old_tree(ws: &Path) -> PathBuf {
    let dir = ws.parent().unwrap();
    let names = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name());
    let mut names = names.map(|name| name.into_string().unwrap());
    let name = names.find(|name| name.starts_with(MOVE_STAGING_PREFIX));
    dir.join(name.unwrap())
}

/// Where the move that kept the tree `old` wrote down what it did.
fn record(old: &Path) -> PathBuf {
    let link = read(old.join(".git"));
    let admin = link.trim().strip_prefix("gitdir: ").unwrap();
    Path::new(admin).join("strata-carried.json")
}

fn chflags(flag: &str, path: &Path) {
    let done = Command::new("/usr/bin/chflags")
        .arg(flag)
        .arg(path)
        .status();
    assert!(done.unwrap().success());
}

fn read(path: PathBuf) -> String {
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn deferral(error: &StrataError) -> &str {
    let detail = error.detail.as_ref().unwrap();
    detail["defer"]["reason"].as_str().unwrap()
}

/// A build cache can hold most of a workspace's entries. Here nobody may look
/// into a part of it, so that whatever goes through the cache fails.
#[test]
fn a_move_takes_the_caches_over_without_reading_them() {
    for policy in [Policy::Explicit, Policy::Agent, Policy::Auto] {
        let fx = tool();
        let b = Behind::new(&fx);
        let caches = CACHES.map(|cache| b.ws.join(cache));
        let mode = |mode| {
            for cache in &caches {
                fs::set_permissions(cache.join(OUT), fs::Permissions::from_mode(mode)).unwrap();
            }
        };
        mode(0o000);
        let inodes = caches.each_ref().map(|cache| ino(cache));
        let report = b.go(policy, &b.baseline()).unwrap();
        assert_eq!(report.uncarried, [], "{policy:?}");
        assert_eq!(report.old_tree, None, "{policy:?}");
        assert_eq!(read(b.ws.join("src/up.ts")), "up\n", "{policy:?}");
        assert_eq!(caches.each_ref().map(|cache| ino(cache)), inodes);
        mode(0o755);
        for cache in &caches {
            assert_eq!(read(cache.join(UNIT)), "object\n", "{policy:?}");
        }
    }
}

/// Between the last check of a move and its swap a build can still write.
#[test]
fn what_a_build_writes_during_the_swap_is_in_the_new_tree() {
    let fx = tool();
    let b = Behind::new(&fx);
    let output = CACHES.map(|cache| b.ws.join(cache).join(OUT).join("late.o"));
    let mut open = Vec::new();
    let report = b
        .go_with("move.swap", || {
            open.extend(output.iter().map(|path| File::create(path).unwrap()))
        })
        .unwrap();
    // The build goes on with the files that it has open.
    for (file, path) in open.iter_mut().zip(output) {
        file.write_all(b"late\n").unwrap();
        assert_eq!(read(path), "late\n");
    }
    assert_eq!((report.uncarried, report.old_tree), (vec![], None));
    assert_eq!(b.late_writes(), [""; 0]);
}

/// The rename changes the directory that the cache was in. That must not hide
/// what somebody else does to that directory, whenever they do it.
#[test]
fn a_deletion_beside_a_cache_still_keeps_the_old_tree() {
    let fx = tool();
    let b = Behind::new(&fx);
    let log = b.ws.join("src/run.log");
    fs::write(&log, b"log\n").unwrap();
    let report = b.go_with("move.swap", || fs::remove_file(&log).unwrap());
    assert!(log.is_file(), "carried before it was deleted");
    assert!(report.unwrap().old_tree.unwrap().is_dir());
    assert_eq!(b.late_writes(), ["src"]);

    // And in the moment between the look at the directory and the rename.
    let fx = tool();
    let b = Behind::new(&fx);
    let log = b.ws.join("src/run.log");
    fs::write(&log, b"log\n").unwrap();
    let (baseline, ws) = (b.baseline(), b.ws.clone());
    strata_apfs::seams::set_before_open(Some(Box::new(move |_, name| {
        if name == "target" && ws.join("src/up.ts").exists() {
            let _ = fs::remove_file(old_tree(&ws).join("src/run.log"));
        }
    })));
    let report = b.go(Policy::Auto, &baseline);
    strata_apfs::seams::set_before_open(None);
    let old = report.unwrap().old_tree.expect("not everything was taken");
    assert!(!old.join("src/run.log").exists() && log.is_file());
    assert_eq!(b.late_writes(), ["src"]);
}

/// Somebody at work in the old tree keeps it past the move. The worker that
/// judges it later has only what the move wrote down.
#[test]
fn a_kept_old_tree_is_not_held_to_the_caches_that_left_it() {
    for made_again in [false, true] {
        let fx = tool();
        let b = Behind::new(&fx);
        let mut holder = None;
        let report = b.go_with("move.swap", || holder = Some(Holder::cwd(&b.ws)));
        let old = report.unwrap().old_tree.expect("held");
        assert!(CACHES.iter().all(|cache| !old.join(cache).exists()));
        if made_again {
            fx.sb.write(&old, &format!(".cache/{UNIT}"), b"late\n");
        }
        drop(holder);
        // Two clean checks retire a tree.
        b.judge(&old);
        let last = b.judge(&old);
        if made_again {
            let holders = Vec::new();
            let changed = Some(true);
            assert_eq!(last, OldTreeOutcome::Kept { holders, changed });
            assert_eq!(read(old.join(".cache").join(UNIT)), "late\n");
        } else {
            assert_eq!(last, OldTreeOutcome::Retired);
            assert_eq!(b.late_writes(), [""; 0]);
        }
    }
}

/// The worker trusts only that record. A daemon that still cloned the caches
/// has named none in its own.
#[test]
fn a_kept_old_tree_is_judged_by_the_record_of_its_move() {
    for case in ["missing", "torn", "older"] {
        let mut fx = tool();
        if case == "older" {
            fx.cfg_mut("tool").seed_caches.clear();
        }
        let b = Behind::new(&fx);
        let mut holder = None;
        let report = b.go_with("move.swap", || holder = Some(Holder::cwd(&b.ws)));
        let old = report.unwrap().old_tree.expect("held");
        drop(holder);
        let record = record(&old);
        let body = read(record.clone());
        match case {
            "missing" => fs::remove_file(&record).unwrap(),
            "torn" => fs::write(&record, &body[..body.len() / 2]).unwrap(),
            _ => {
                let mut older: serde_json::Value = serde_json::from_str(&body).unwrap();
                older.as_object_mut().unwrap().remove("grafted").unwrap();
                fs::write(&record, older.to_string()).unwrap();
            }
        }
        b.judge(&old);
        let last = b.judge(&old);
        if case == "older" {
            assert_eq!(last, OldTreeOutcome::Retired);
        } else {
            let holders = Vec::new();
            let changed = Some(true);
            assert_eq!(last, OldTreeOutcome::Kept { holders, changed }, "{case}");
        }
    }
}

/// A build that starts right after the swap makes its cache anew. Neither of
/// the two is touched, and the old one is not taken away, also not when the
/// move has no time left to judge the old tree. Nothing in it counts as a late
/// write, so an agent can still remove the session.
#[test]
fn a_cache_that_is_already_there_again_is_left_alone() {
    for urgent in [false, true] {
        let fx = tool();
        let b = Behind::new(&fx);
        let new = b.ws.join(".cache/debug/new.o");
        let start = || {
            fx.sb.write(&b.ws, ".cache/debug/new.o", b"new\n");
            fx.sb
                .write(&old_tree(&b.ws), ".cache/debug/old.o", b"old\n");
            b.urgent.store(urgent, Ordering::SeqCst);
        };
        let report = b.go_with("move.graft", start).unwrap();
        assert_eq!(report.uncarried, rps(&[".cache"]));
        let old = report.old_tree.unwrap();
        assert_eq!(read(old.join(".cache").join(UNIT)), "object\n");
        assert_eq!(read(new), "new\n");
        assert_eq!(read(b.ws.join("src/target").join(UNIT)), "object\n");
        let moves = fx.store().move_intents(&b.id).unwrap();
        assert_eq!(moves.last().unwrap().old_tree, Some(old), "{urgent}");
        b.sessions.remove(&b.id, false, None).unwrap();
    }
}

#[test]
fn a_cache_that_cannot_be_renamed_stays_in_the_old_tree() {
    let fx = tool();
    let b = Behind::new(&fx);
    chflags("uchg", &b.ws.join(".cache"));
    let report = b.go(Policy::Auto, &b.baseline()).unwrap();
    let left = report.old_tree.unwrap().join(".cache");
    chflags("nouchg", &left);
    assert_eq!(report.uncarried, rps(&[".cache"]));
    assert_eq!(read(left.join(UNIT)), "object\n");
    assert!(!b.ws.join(".cache").exists());
    assert_eq!(read(b.ws.join("src/target").join(UNIT)), "object\n");
}

/// What stayed behind is nowhere else. A crash before the old tree is judged
/// leaves that to the worker, which would otherwise take the tree away.
#[test]
fn a_crash_does_not_give_up_a_cache_that_stayed_behind() {
    let fx = tool();
    let b = Behind::new(&fx);
    chflags("uchg", &b.ws.join(".cache"));
    let baseline = b.baseline();
    b.sessions.arm(SessionSeam::StopAt {
        phase: "move.old_tree".into(),
    });
    b.go(Policy::Auto, &baseline).unwrap_err();
    let old = old_tree(&b.ws);
    chflags("nouchg", &old.join(".cache"));
    for _ in 0..2 {
        let kept = b.judge(&old);
        assert!(matches!(kept, OldTreeOutcome::Kept { .. }), "{kept:?}");
    }
    assert_eq!(read(old.join(".cache").join(UNIT)), "object\n");
}

/// Main has begun to track a file in a cache, and a rename cannot join the two.
/// The rest of the cache is cloned, so a late write to it must be noticed.
#[test]
fn a_cache_that_the_new_main_has_files_in_is_cloned() {
    for late in [false, true] {
        let fx = tool();
        let b = Behind::by(&fx, &[(".cache/keep", b"tracked\n")]);
        let unit = b.ws.join(".cache").join(UNIT);
        let report = b.go_with("move.swap", || {
            if late {
                fs::write(&unit, b"late\n").unwrap();
            }
        });
        let report = report.unwrap();
        assert_eq!(report.uncarried, []);
        assert_eq!(read(b.ws.join(".cache/keep")), "tracked\n");
        assert_eq!(read(unit), "object\n");
        let kept = report
            .old_tree
            .map(|old| read(old.join(".cache").join(UNIT)));
        assert_eq!(kept.as_deref(), late.then_some("late\n"));
    }
}

/// A crash after the swap leaves a scene for a human. With the new tree
/// accepted, the caches are all in one of the two trees, and neither tree keeps
/// the session from being removed.
#[test]
fn a_crash_after_the_swap_loses_no_cache() {
    for (phase, taken_over) in [("move.graft", false), ("move.pin", true)] {
        let mut fx = tool();
        let (id, ws) = {
            let b = Behind::new(&fx);
            b.sessions.arm(SessionSeam::StopAt {
                phase: phase.into(),
            });
            b.go(Policy::Auto, &b.baseline()).unwrap_err();
            (b.id.clone(), b.ws.clone())
        };
        fx.close_store();
        fx.reopen_store();
        let (s, repo) = (fx.sessions(), fx.rn("tool"));
        s.recover().unwrap();
        let accepted = s.resolve_failed_move(&id, &repo, MoveResolution::Accept);
        let old = accepted.unwrap().old_tree.unwrap();
        let tree = if taken_over { &ws } else { &old };
        for cache in CACHES {
            assert_eq!(read(tree.join(cache).join(UNIT)), "object\n", "{phase}");
        }
        s.remove(&id, false, None).unwrap();
    }
}

/// Some caches are cloned after all: one with a tracked file in it, one that is
/// alone in its directory or only has another cache beside it, and one in a
/// dependency directory. A late write to those must still be noticed.
#[test]
fn a_cache_that_is_cloned_is_still_looked_through() {
    const CLONED: [&str; 4] = [".cache", "gen/two", "node_modules/.cache", "out/cache"];
    let mut fx = tool();
    fx.cfg_mut("tool").seed_caches = rps(&[&CLONED[..], &["gen/one"]].concat());
    let tracked = [".cache/keep", "gen/one/keep"];
    push(&fx, &tracked.map(|path| (path, &b"tracked\n"[..])));
    // The new main has no `gen` any more, so the carry takes that whole.
    let main = fx.main("tool");
    fx.sb.git(&main, &["rm", "-q", "--", "gen/one/keep"]);
    let b = Behind::new(&fx);
    let units = CLONED.map(|cache| format!("{cache}/{UNIT}"));
    for unit in &units {
        fx.sb.write(&b.ws, unit, b"object\n");
    }
    assert_eq!(b.scope().skip, ["node_modules"]);
    let report = b.go_with("move.swap", || {
        for unit in &units {
            fs::write(b.ws.join(unit), b"late\n").unwrap();
        }
    });
    let old = report.unwrap().old_tree.unwrap();
    let mut late = b.late_writes();
    late.sort();
    assert_eq!(late, units);
    for unit in &units {
        assert_eq!(read(b.ws.join(unit)), "object\n");
        assert_eq!(read(old.join(unit)), "late\n");
    }

    // A dependency directory with tracked files in it is looked through, and so
    // is the cache in it.
    let mut cfg = fx.config.repos[&fx.rn("tool")].clone();
    cfg.seed_caches = rps(&["src/target"]);
    assert_eq!(b.scope_under(&cfg).skip, ["node_modules", "src/target"]);
    cfg.deps_dirs.push(rp("src"));
    assert_eq!(b.scope_under(&cfg).skip, ["node_modules"]);
}

/// What the walks leave out of a cache, and that a build still shows.
#[test]
fn a_build_shows_at_the_top_of_its_cache() {
    let fx = tool();
    let b = Behind::new(&fx);
    // Cargo's, for this machine and for a target with a name.
    let crates = ["debug", "wasm/debug"].map(|dir| format!(".cache/{dir}/incremental/app"));
    for dir in &crates {
        fs::create_dir_all(b.ws.join(dir)).unwrap();
    }
    let scope = b.scope();
    assert_eq!(
        scope.skip,
        [".cache", "node_modules", "src/out", "src/target"]
    );
    let look = |skip: &[String]| walk_activity_scoped(&b.ws, &scope, skip).unwrap();
    let quiet = || look(&[".cache/**".to_owned()]).m0_counted;
    let pause = || std::thread::sleep(Duration::from_millis(20));
    let (start, uncached) = (look(&[]), quiet());

    pause();
    let out = b.ws.join(".cache").join(OUT);
    fs::write(out.join("unit.o"), b"object 2\n").unwrap();
    fs::write(out.join("new.o"), b"new\n").unwrap();
    assert_eq!(look(&[]).m0_counted, start.m0_counted, "too deep");
    assert_eq!(changed_since(&b.ws, &baseline_of(&start)).unwrap(), [""; 0]);

    for dir in crates {
        let before = look(&[]);
        pause();
        fs::write(b.ws.join(&dir).join("s-1.lock"), b"").unwrap();
        let after = look(&[]);
        assert!(after.m0_counted > before.m0_counted, "{dir}");
        assert_eq!(after.newest, b.ws.join(&dir));
        assert_eq!(after.m0_ns, start.m0_ns, "a move is not held to it");
        assert_eq!(quiet(), uncached);
        // As long as a move prepares, a build at work puts it off.
        let changed = changed_since(&b.ws, &baseline_of(&before)).unwrap();
        assert_eq!(changed, [dir]);
        let deferred = b.go(Policy::Auto, &baseline_of(&before)).unwrap_err();
        assert_eq!(deferral(&deferred), "changed_during_move");
    }

    // Only a directory is renamed, so nothing else is left out.
    fs::remove_dir_all(b.ws.join(".cache")).unwrap();
    symlink("elsewhere", b.ws.join(".cache")).unwrap();
    fs::remove_dir_all(b.ws.join("src/target")).unwrap();
    assert_eq!(b.scope().skip, ["node_modules", "src/out"]);
}

/// A cache can have thousands of crates in it. They are looked at, not into.
#[test]
fn the_look_at_a_cache_ends_where_it_gets_wide() {
    let fx = tool();
    let b = Behind::new(&fx);
    let (scope, build) = (b.scope(), b.ws.join(".cache/debug/build"));
    let look = || walk_activity_scoped(&b.ws, &scope, &[]);
    for n in 1..64 {
        fs::create_dir(build.join(n.to_string())).unwrap();
    }
    fs::set_permissions(build.join("1"), fs::Permissions::from_mode(0o000)).unwrap();
    look().expect_err("64 with `app`");
    fs::create_dir(build.join("64")).unwrap();
    look().unwrap();
    std::thread::sleep(Duration::from_millis(20));
    fs::create_dir(build.join("2/0a1b")).unwrap();
    assert_eq!(look().unwrap().newest, build.join("2"));
}
