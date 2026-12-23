//! Where the checks of a comparison run (publish.md, "Checks of a
//! comparison"): a captured state is put together as a publish stages it, in
//! one place that every state gets in turn. How one check is run and measured
//! is tested in `src/timed.rs`.

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use strata_gitio::remote_ref;
use strata_publish::{Bench, CheckRun, ready_siblings};
use strata_session::{Layout, RepoState, SnapshotAsk, SnapshotTrackers, WorkState};
use strata_types::{Code, CommitOid, DepsSetId, SessionId};
use support::*;

const LONG: Duration = Duration::from_secs(60);

/// What `session` has in `tool` now.
fn state(f: &Fx, session: &SessionId) -> RepoState {
    work(f, session).remove(&f.rn("tool")).unwrap()
}

/// What `session` has now.
fn work(f: &Fx, session: &SessionId) -> WorkState {
    let s = f.sessions();
    let ask = SnapshotAsk {
        session: session.clone(),
        strict: false,
        note: None,
        keep: Duration::from_secs(3600),
    };
    let taken = s.take_snapshot(&ask, SnapshotTrackers::new()).unwrap();
    s.fork_now(&WorkState::new(), &taken).unwrap().state
}

fn place(f: &Fx, bench: &Bench, at: &RepoState) -> Option<DepsSetId> {
    let (deps, sessions) = (f.deps_ctx("tool"), f.sessions());
    let ctx = f.ctx(&deps, &sessions);
    bench.place(&ctx, at).unwrap()
}

fn check(f: &Fx, bench: &Bench, limit: Duration, stop: bool) -> Option<Vec<CheckRun>> {
    let (deps, sessions) = (f.deps_ctx("tool"), f.sessions());
    let ctx = f.ctx(&deps, &sessions);
    bench.check(&ctx, limit, &|| stop).unwrap()
}

fn dir(f: &Fx) -> PathBuf {
    f.root().join("sessions/.strata-compare")
}

#[test]
fn a_state_is_put_together_as_a_publish_stages_it() {
    let f = Fx::with(&["tool"]);
    let id = f.new_session(&["tool"]);
    let edits: [(&str, &[u8]); 2] = [("src/index.ts", b"edited\n"), ("src/new.ts", b"new\n")];
    f.edit(&id, "tool", &edits);
    // What git ignores is of the workspace, not of the state.
    let ws = f.ws(&id, "tool");
    fs::write(ws.join("node_modules/x/index.js"), "patched by hand\n").unwrap();
    let at = state(&f, &id);
    let (was, main) = (snapshot(&ws), f.main_snap("tool"));

    let bench = Bench::open(&f.root()).unwrap();
    assert_eq!(place(&f, &bench, &at), Some(at.base.deps.clone()));
    let mode = fs::metadata(dir(&f)).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700, "nobody else reads it");
    let tool = dir(&f).join("tool");
    let read = |path: &str| fs::read_to_string(tool.join(path)).unwrap();
    assert_eq!(
        (read("src/index.ts"), read("src/new.ts")),
        ("edited\n".into(), "new\n".into())
    );
    assert_eq!(read("node_modules/x/index.js"), "module.exports = 1\n");
    let git = |args: &[&str]| f.sb.git(&tool, args);
    assert_eq!(git(&["rev-parse", "HEAD"]), at.head.as_str());
    let staged = "M  src/index.ts\nA  src/new.ts";
    assert_eq!(git(&["status", "--porcelain"]), staged);

    // Nothing of it stays, also when the comparison ends early.
    drop(bench);
    assert!(!dir(&f).exists());
    // The next one takes the same place, whatever a crash left there.
    let left = dir(&f).join("tool");
    fs::create_dir_all(&left).unwrap();
    fs::write(left.join("old.ts"), "old\n").unwrap();
    let bench = Bench::open(&f.root()).unwrap();
    assert_eq!(snapshot(&dir(&f)), []);
    drop(bench);
    Bench::clear(&f.root()).unwrap();
    assert_eq!(snapshot(&ws), was);
    assert_eq!(f.main_snap("tool"), main);
}

/// The dependencies follow the install inputs of the state, as far as they are
/// sealed. Nothing is installed for a comparison.
#[test]
fn other_install_inputs_get_the_set_that_is_sealed_for_them() {
    let f = Fx::with(&["tool"]);
    let id = f.new_session(&["tool"]);
    f.sb.set_install_script(&DEFAULT_INSTALL.replace("exports = 1", "exports = 2"));
    let main = f.main("tool");
    let head =
        f.sb.commit(&main, &[("bun.lock", b"lock v2\n")], "newer packages");
    let head = CommitOid::try_from(head).unwrap();
    let newer = f.sessions().ensure_base(&f.rn("tool"), &head).unwrap().deps;
    let installs = f.sb.install_count();

    f.edit(&id, "tool", &[("bun.lock", b"lock v2\n")]);
    let at = state(&f, &id);
    assert_ne!(at.base.deps, newer);
    let bench = Bench::open(&f.root()).unwrap();
    assert_eq!(place(&f, &bench, &at), Some(newer));
    let installed = dir(&f).join("tool/node_modules/x/index.js");
    assert_eq!(
        fs::read_to_string(installed).unwrap(),
        "module.exports = 2\n"
    );
    drop(bench);

    f.edit(&id, "tool", &[("bun.lock", b"lock v3\n")]);
    let bench = Bench::open(&f.root()).unwrap();
    assert_eq!(place(&f, &bench, &state(&f, &id)), None);
    assert_eq!(f.sb.install_count(), installs);
}

fn time(path: &Path) -> SystemTime {
    fs::symlink_metadata(path).unwrap().modified().unwrap()
}

/// What of `repo` in the place is older than `moment`.
fn older(f: &Fx, repo: &str, moment: SystemTime) -> Vec<String> {
    let repo = dir(f).join(repo);
    let inside = snapshot(&repo).into_iter().map(|entry| entry.0);
    let all = inside.chain([String::new()]);
    all.filter(|path| time(&repo.join(path)) < moment).collect()
}

fn assert_only_deps(paths: &[String]) {
    assert!(
        paths.contains(&"node_modules/x/index.js".into()),
        "{paths:?}"
    );
    let deps = |path: &String| path.starts_with("node_modules");
    assert!(paths.iter().all(deps), "{paths:?}");
}

/// A build cache that lives outside of the place compares times. With those of
/// the base, a file would look older than what another state, or an earlier
/// comparison, built from its own version of it.
#[test]
fn a_state_is_newer_than_what_was_built_before() {
    let f = Fx::with(&["tool"]);
    let edited = f.new_session(&["tool"]);
    f.edit(&edited, "tool", &[("src/index.ts", b"edited\n")]);
    let states = [
        state(&f, &edited),
        state(&f, &f.new_session(&["tool"])),
        state(&f, &edited),
    ];
    let tool = dir(&f).join("tool");
    for (at, status) in states
        .iter()
        .zip(["M  src/index.ts", "", "M  src/index.ts"])
    {
        let built = SystemTime::now();
        let bench = Bench::open(&f.root()).unwrap();
        place(&f, &bench, at);
        assert_only_deps(&older(&f, "tool", built));
        assert_eq!(f.sb.git(&tool, &["status", "--porcelain"]), status);
        // What the state itself changes is newer than the rest, as for a
        // publish.
        let newer = time(&tool.join("src/index.ts")) > time(&tool.join("package.json"));
        assert_eq!(newer, !status.is_empty());
        drop(bench);
    }
}

#[test]
fn every_check_runs_in_the_state_also_after_one_that_failed() {
    let mut f = Fx::with(&["tool"]);
    let seen = f.sb.state.join("seen").display().to_string();
    let body = format!("#!/bin/sh\necho \"$PWD $TMPDIR\" > '{seen}'\n");
    f.sb.write_program("look", &body);
    let look = f.sb.bin.join("look").display().to_string();
    f.cfg_mut("tool").checks = vec![
        "test -f src/other.ts".into(),
        "test -f src/new.ts".into(),
        look,
    ];
    let id = f.new_session(&["tool"]);
    f.edit(&id, "tool", &[("src/new.ts", b"new\n")]);
    let bench = Bench::open(&f.root()).unwrap();
    place(&f, &bench, &state(&f, &id));

    let runs = check(&f, &bench, LONG, false).unwrap();
    let passed: Vec<bool> = runs.iter().map(|r| r.passed).collect();
    assert_eq!(passed, [false, true, true], "{runs:?}");
    let at = dir(&f);
    let want = format!("{0}/tool {0}/+tmp/\n", at.display());
    assert_eq!(fs::read_to_string(seen).unwrap(), want);
    assert_eq!(
        check(&f, &bench, LONG, true),
        None,
        "no result when it is stopped"
    );
}

/// A sibling that the session does not have comes from its main tip, as for a
/// publish. But nothing is fetched or built for it.
#[test]
fn siblings_are_put_beside_the_repo_if_they_are_built() {
    let mut f = Fx::with(&["tool", "admin"]);
    let admin = f.rn("admin");
    let cfg = f.cfg_mut("tool");
    cfg.checks = vec!["test -f ../admin/marker.txt".into()];
    cfg.check_siblings = vec![admin.clone()];
    let only = [f.rn("tool")];
    let id = f.sessions().new_with(None, &only, Layout::Only).unwrap();
    let id = id.manifest.id;
    let marker: &[(&str, &[u8])] = &[("marker.txt", b"newer\n")];
    f.land_on_origin("admin", "main", marker, "admin moves");
    let at = work(&f, &id);
    // This one is not known here.
    let url = f.sb.git(&f.main("admin"), &["remote", "get-url", "origin"]);
    let elsewhere = f.sb.root.join("elsewhere");
    let clone = ["clone", "-q", &url, elsewhere.to_str().unwrap()];
    f.sb.git(&f.sb.root, &clone);
    f.sb.commit(&elsewhere, &[("later.txt", b"later\n")], "again");
    f.sb.git(&elsewhere, &["push", "-q", "origin", "HEAD:main"]);

    let (deps, sessions) = (f.deps_ctx("tool"), f.sessions());
    let ctx = f.ctx(&deps, &sessions);
    let known = || {
        let main = remote_ref("origin", "main");
        f.git_of("admin").read_ref(&main).unwrap()
    };
    let tip = known().unwrap();
    assert_ne!(tip.as_str(), f.origin_head("admin", "main"));
    let (main, installs) = (f.main_snap("admin"), f.sb.install_count());
    let e = ready_siblings(&ctx, &at).unwrap_err();
    assert_eq!(
        (e.code, reason(&e)),
        (Code::InvalidInput, Some("siblings_not_built"))
    );
    let detail = e.detail.unwrap();
    assert_eq!(detail["missing"], serde_json::json!(["admin"]));
    assert_eq!(detail["fix"], "git-strata new --repo admin");
    assert_eq!(f.main_snap("admin"), main);
    assert_eq!(f.sb.install_count(), installs);

    let base = sessions.ensure_base(&admin, &tip).unwrap();
    let ready = ready_siblings(&ctx, &at).unwrap();
    assert_eq!(known(), Some(tip), "nothing is fetched");
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].src, f.store().base_dir(&base));
    let bench = Bench::open(&f.root()).unwrap();
    place(&f, &bench, &at[&f.rn("tool")]);
    let built = SystemTime::now();
    bench.supply(&ctx, &ready).unwrap();
    assert_only_deps(&older(&f, "admin", built));
    let runs = check(&f, &bench, LONG, false).unwrap();
    assert!(runs[0].passed, "{runs:?}");
    assert!(!dir(&f).join("admin/later.txt").exists());
}
