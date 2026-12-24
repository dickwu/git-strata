//! Most of a workspace can be its build cache. Whoever asks for a move of the
//! workspace, nothing goes through that cache: it changes trees by rename.

mod support;

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime};

use serde_json::json;
use strata_daemon::handlers::{self, Server, Trackers};
use strata_daemon::startup::{Core, Daemon};
use strata_types::{CommitOid, SessionId};
use support::close::{call, new_only, ok, publish};
use support::*;

const FILE: &str = "src/index.ts";

fn head(core: &Core, id: &SessionId) -> CommitOid {
    let rec = core.store.session(id).unwrap().unwrap();
    rec.manifest.repos[&repo_name("tool")].head.clone()
}

/// A commit on main, fetched, that the session is behind.
fn land(fx: &Dfx, core: &Core, file: &str) -> CommitOid {
    let main = fx.main("tool");
    let head = fx.sb.commit(&main, &[(file, b"upstream\n")], file);
    fx.sb.git(&main, &["push", "-q", "origin", "main"]);
    core.gits[&repo_name("tool")]
        .fetch("origin", "main")
        .unwrap();
    CommitOid::try_from(head).unwrap()
}

fn chmod(dir: &Path, mode: u32) {
    fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
}

/// A cache that cannot be renamed stays in the old tree. The next build is a cold
/// one, and the reply says why.
#[test]
fn a_sync_names_the_cache_that_it_left_behind() {
    let fx = Dfx::with(&["tool"]);
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let id = new_only(&server, &["tool"]);
    let cache = ws(&core, &id, "tool").join(".cache");
    fx.sb.write(&cache, "debug/unit.o", b"object\n");
    let chflags = |flag: &str, dir: &Path| {
        let done = Command::new("/usr/bin/chflags").arg(flag).arg(dir).status();
        assert!(done.unwrap().success());
    };
    let sync = || {
        let ask = json!({ "session": id, "check": false, "cwd": null });
        ok(call(&server, "sync", ask))["repos"]["tool"].clone()
    };

    land(&fx, &core, "one.txt");
    let moved = sync();
    let left = (&moved["uncarried"], &moved["old_tree"]);
    assert_eq!(left, (&json!([]), &json!(null)), "{moved}");

    chflags("uchg", &cache);
    land(&fx, &core, "two.txt");
    let moved = sync();
    let old = Path::new(moved["old_tree"].as_str().expect("kept")).join(".cache");
    chflags("nouchg", &old);
    assert_eq!(moved["uncarried"], json!([".cache"]), "{moved}");
    assert_eq!(fs::read(old.join("debug/unit.o")).unwrap(), b"object\n");
}

/// A part of the cache is closed to everyone, so a walk or a clone of it fails.
#[test]
fn no_move_goes_through_a_build_cache() {
    let fx = Dfx::with(&["tool"]);
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let id = new_only(&server, &["tool"]);
    let dir = ws(&core, &id, "tool");
    let (cache, out) = (
        dir.join(".cache"),
        dir.join(".cache/debug/build/app/0a1b/out"),
    );
    fx.sb.write(&out, "unit.o", b"object\n");
    chmod(&out, 0o000);
    let ino = || fs::metadata(&cache).unwrap().ino();
    let before = ino();

    // The daemon catches the session up.
    let target = land(&fx, &core, "one.txt");
    handlers::catch_up_pass(&d, SystemTime::now() + Duration::from_secs(3600));
    assert_eq!((head(&core, &id), ino()), (target, before));

    // Its user asks for it.
    let target = land(&fx, &core, "two.txt");
    let ask = json!({ "session": id, "check": false, "cwd": null });
    let synced = ok(call(&server, "sync", ask));
    assert_eq!(synced["repos"]["tool"]["result"], "moved", "{synced}");
    assert_eq!((head(&core, &id), ino()), (target, before));

    // A publish leaves the session on what it has published.
    fx.sb.write(&dir, FILE, b"mine\n");
    let published = ok(publish(&server, &core, &id, "tool", &[FILE]));
    let commit = &published["published"][0]["commit"];
    assert_eq!(json!(head(&core, &id)), *commit, "{published}");
    assert_eq!(ino(), before);

    chmod(&out, 0o755);
    assert_eq!(fs::read(out.join("unit.o")).unwrap(), b"object\n");
    let kept = core.store.move_intents(&id).unwrap();
    assert_eq!(kept.len(), 3);
    assert!(kept.iter().all(|i| i.old_tree.is_none()), "{kept:?}");
}
