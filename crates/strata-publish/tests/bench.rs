//! Where the checks of a comparison run (publish.md, "Checks of a
//! comparison"): a captured state is put together as a publish stages it, in
//! one place that every state gets in turn. How one check is run and measured
//! is tested in `src/timed.rs`.

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::Duration;

use strata_publish::{Bench, CheckRun, siblings};
use strata_session::{Layout, RepoState, SnapshotAsk, SnapshotTrackers};
use strata_types::{CommitOid, DepsSetId, SessionId};
use support::*;

const LONG: Duration = Duration::from_secs(60);

/// What `session` has in `tool` now.
fn state(f: &Fx, session: &SessionId) -> RepoState {
    let s = f.sessions();
    let ask = SnapshotAsk {
        session: session.clone(),
        strict: false,
        note: None,
        keep: Duration::from_secs(3600),
    };
    let taken = s.take_snapshot(&ask, SnapshotTrackers::new()).unwrap();
    let mut state = s.snapshot_state(&taken).unwrap();
    state.remove(&f.rn("tool")).unwrap()
}

fn place(f: &Fx, bench: &Bench, at: &RepoState) -> Option<DepsSetId> {
    let (deps, sessions) = (f.deps_ctx("tool"), f.sessions());
    bench.place(&f.ctx(&deps, &sessions), at).unwrap()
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

    // The next state takes the same place, and nothing of this one is in it.
    let bench = Bench::open(&f.root()).unwrap();
    assert_eq!(snapshot(&dir(&f)), []);
    bench.close().unwrap();
    assert!(!dir(&f).exists());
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
    bench.close().unwrap();

    f.edit(&id, "tool", &[("bun.lock", b"lock v3\n")]);
    let bench = Bench::open(&f.root()).unwrap();
    assert_eq!(place(&f, &bench, &state(&f, &id)), None);
    bench.close().unwrap();
    assert_eq!(f.sb.install_count(), installs);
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
    bench.close().unwrap();
}

/// A sibling that the session does not have comes from its main tip, as for a
/// publish.
#[test]
fn siblings_are_put_beside_the_repo() {
    let mut f = Fx::with(&["tool", "admin"]);
    for repo in ["tool", "admin"] {
        f.git_of(repo).fetch("origin", "main").unwrap();
    }
    let admin = f.rn("admin");
    let cfg = f.cfg_mut("tool");
    cfg.checks = vec!["test -f ../admin/marker.txt".into()];
    cfg.check_siblings = vec![admin];
    let only = [f.rn("tool")];
    let id = f.sessions().new_with(None, &only, Layout::Only).unwrap();
    let id = id.manifest.id;
    f.land_on_origin(
        "admin",
        "main",
        &[("marker.txt", b"newer\n")],
        "admin moves",
    );
    let at = state(&f, &id);

    let (deps, sessions) = (f.deps_ctx("tool"), f.sessions());
    let ctx = f.ctx(&deps, &sessions);
    let ready = siblings::prepare(&ctx, Some(&id)).unwrap();
    let supplies = siblings::place(ctx.store, ctx.git, ctx.cfg, ctx.repo, Some(&id), &ready);
    let bench = Bench::open(&f.root()).unwrap();
    place(&f, &bench, &at);
    bench.supply(&supplies.unwrap()).unwrap();
    let runs = check(&f, &bench, LONG, false).unwrap();
    assert!(runs[0].passed, "{runs:?}");
    bench.close().unwrap();
}
