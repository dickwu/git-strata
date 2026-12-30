//! daemon.md §8 Task 3: single instance, recover, then listen (§5.1, §5.9).

mod support;

use std::cell::Cell;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use strata_daemon::DaemonWarning;
use strata_daemon::startup::{self, Daemon};
use strata_daemon::waiting::{self, WaitState};
use strata_store::PublishPhase;
use strata_types::Code;
use support::*;

#[test]
fn expired_unbounded_wait_is_deduplicated_in_daemon_status() {
    use strata_daemon::locks::RequestScope;
    use strata_deps::RepoWriteLock;
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let daemon = Daemon::start(&core).unwrap();
    let first = SystemTime::now() - Duration::from_secs(60);
    let latest = first + Duration::from_secs(30);
    let session = strata_types::SessionId::try_from("s-abcdefgh".to_string()).unwrap();
    let _scope = RequestScope::begin("sync", Some(session.clone()));
    core.locks.record_long_wait(&repo_name("tool"), first);
    core.locks.record_long_wait(&repo_name("tool"), latest);
    core.locks.record_long_wait(&repo_name("tool"), latest);
    assert!(core.locks.holds().is_empty());
    let status = daemon.daemon_status(false).unwrap();
    let waits: Vec<_> = status["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|w| w.get("LongWait"))
        .collect();
    assert_eq!(waits.len(), 1, "{status}");
    assert_eq!(waits[0]["repo"], "tool");
    assert_eq!(waits[0]["session"], session.as_str());
    assert_eq!(waits[0]["method"], "sync");
    assert_eq!(
        core.locks.long_waits(),
        vec![DaemonWarning::LongWait {
            repo: Some(repo_name("tool")),
            session: Some(session),
            method: "sync".into(),
            since: latest,
            attempt_since: latest,
        }]
    );
}

fn calls_mention(core: &startup::Core, needle: &str) -> Vec<String> {
    let mut out = Vec::new();
    for g in core.gits.values() {
        for c in g.take_git_calls() {
            let line = format!(
                "{} :: {}",
                c.cwd.display(),
                c.args
                    .iter()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join(" ")
            );
            if line.contains(needle) {
                out.push(line);
            }
        }
    }
    out
}

fn push_calls(core: &startup::Core) -> Vec<String> {
    let mut out = Vec::new();
    for g in core.gits.values() {
        for c in g.take_git_calls() {
            if c.args.iter().any(|a| a == "push" || a == "send-pack") {
                out.push(format!("{:?}", c.args));
            }
        }
    }
    out
}

fn status(d: &Daemon<'_>) -> Value {
    d.daemon_status(false).unwrap()
}

fn unknown_ids(v: &Value) -> Vec<u64> {
    let mut ids: Vec<u64> = v["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|w| w.get("UnknownPublish").map(|u| u["id"].as_u64().unwrap()))
        .collect();
    ids.sort();
    ids
}

/// Serve `d` on its socket in a scoped thread, run `f`, stop.
fn serving<R>(d: &Daemon<'_>, f: impl FnOnce() -> R) -> R {
    let listener = startup::bind(&d.core.opts.socket).unwrap();
    let ext = AtomicBool::new(false);
    std::thread::scope(|s| {
        let h = s.spawn(|| d.serve(&listener, &ext, &|req| d.handle(req)));
        // Stop even when `f` panics, or the scope would wait forever.
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        d.request_stop();
        h.join().unwrap().unwrap();
        r.unwrap_or_else(|p| std::panic::resume_unwind(p))
    })
}

fn call(socket: &Path, line: &str) -> Value {
    let mut s = UnixStream::connect(socket).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s.write_all(line.as_bytes()).unwrap();
    s.write_all(b"\n").unwrap();
    let mut r = BufReader::new(s);
    let mut out = String::new();
    r.read_line(&mut out).unwrap();
    serde_json::from_str(&out).unwrap()
}

#[test]
fn unknown_publish_reported_on_restart_not_replayed() {
    let fx = Dfx::new();
    let (unknown, running) = {
        let core = fx.prepare().unwrap();
        let d = Daemon::start(&core).unwrap();
        let id = {
            let _catalog = core.admit();
            d.sessions.new(None, &[repo_name("tool")]).unwrap()
        }
        .manifest
        .id;
        fx.sb.write(&ws(&core, &id, "tool"), "src/a.ts", b"a\n");
        let cp = checkpoint(&core, &id, "tool");
        let now = SystemTime::now();
        let unknown = core
            .store
            .record_publish(&group(vec![batch(&id, "tool", cp.id, &["src/a.ts"])]), now)
            .unwrap();
        assert!(
            core.store
                .set_publish_phase(
                    unknown,
                    PublishPhase::Running,
                    PublishPhase::Unknown,
                    None,
                    now
                )
                .unwrap()
        );
        let running = core
            .store
            .record_publish(&group(vec![batch(&id, "tool", cp.id, &["src/a.ts"])]), now)
            .unwrap();
        drop(d);
        core.close().unwrap();
        (unknown, running)
    };
    let origin = fx.sb.path("tool-origin.git");
    let before = fx.sb.git(&origin, &["for-each-ref"]);

    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let mut want = vec![unknown, running];
    want.sort();
    assert_eq!(unknown_ids(&status(&d)), want);
    for id in [unknown, running] {
        assert_eq!(
            core.store.publish_record(id).unwrap().unwrap().phase,
            PublishPhase::Unknown
        );
    }
    assert!(
        core.store
            .open_publishes()
            .unwrap()
            .iter()
            .all(|r| r.phase == PublishPhase::Unknown)
    );
    assert_eq!(push_calls(&core), Vec::<String>::new());
    assert_eq!(
        fx.sb.git(&origin, &["for-each-ref"]),
        before,
        "origin untouched"
    );
    // Over the socket too.
    let v = serving(&d, || {
        call(
            &fx.socket(),
            r#"{"id":1,"method":"daemon_status","params":{}}"#,
        )
    });
    assert_eq!(v["ok"], json!(true), "{v}");
    assert_eq!(unknown_ids(&v["data"]), want);
    drop(d);
    core.close().unwrap();

    // A third start: still reported, still not replayed.
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    assert_eq!(unknown_ids(&status(&d)), want);
    assert_eq!(push_calls(&core), Vec::<String>::new());
    drop(d);
    core.close().unwrap();
}

#[test]
fn second_instance_refused_then_reacquired() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    // O_CLOEXEC: no child inherits the lock.
    let flags = unsafe { libc::fcntl(core.instance_lock().raw_fd(), libc::F_GETFD) };
    assert!(flags & libc::FD_CLOEXEC != 0);
    let d = Daemon::start(&core).unwrap();

    // A second instance (its own open file description) gets Exists, not Busy,
    // before it reads config or opens the store.
    let e = fx
        .prepare_once(fx.confirmer(vec![]).0)
        .err()
        .expect("second instance refused");
    assert_eq!(e.code, Code::Exists);
    assert_eq!(reason(&e), Some("daemon_running"));
    let e = startup::InstanceLock::take(&strata_daemon::lock_path(&fx.config_dir))
        .err()
        .unwrap();
    assert_eq!(e.code, Code::Exists);

    serving(&d, || {
        assert!(strata_daemon::rpc::ready(
            &fx.socket(),
            Duration::from_secs(5)
        ))
    });
    drop(d);
    let stopped = Instant::now();
    core.close().unwrap();
    assert!(!fx.socket().exists(), "socket unlinked on shutdown");

    // As in worker::serve, take the lock and bind before opening the
    // store and Git repos. Only the lock and bind have a one-second budget.
    let opts = fx.options();
    wait_for_flock_release(&strata_daemon::lock_path(&opts.config_dir));
    let mut instance = Some(startup::take_instance(&opts).unwrap());
    let waiting = waiting::answer_early(&opts.socket, &WaitState::default()).unwrap();
    assert!(stopped.elapsed() < Duration::from_secs(1));
    let mode = fs::metadata(fx.socket()).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    let fixture = opts.fixture.clone().unwrap();
    let core = startup::prepare_locked(
        opts,
        fx.confirmer(vec![]).0,
        &move |repo| fixture.open_git(repo),
        &mut instance,
    )
    .unwrap();
    drop(waiting);
    core.close().unwrap();
}

#[test]
fn quarantine_is_an_alert() {
    let fx = Dfx::new();
    // A real session so the shadow repository exists.
    let (id, shadow) = {
        let core = fx.prepare().unwrap();
        let d = Daemon::start(&core).unwrap();
        let id = {
            let _catalog = core.admit();
            d.sessions.new(None, &[repo_name("tool")]).unwrap()
        }
        .manifest
        .id;
        drop(d);
        core.close().unwrap();
        let shadow = fx
            .config
            .paths
            .root
            .join(format!("sessions/.repos/{id}/tool.git"));
        assert!(shadow.is_dir(), "shadow at {}", shadow.display());
        (id, shadow)
    };
    let q = shadow.join("strata-quarantine");
    fs::create_dir_all(&q).unwrap();
    let entry = q.join("main-0123abcd");
    std::os::unix::fs::symlink("/nonexistent/target", &entry).unwrap();

    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let w = status(&d)["warnings"].clone();
    assert!(
        w.as_array().unwrap().contains(
            &serde_json::to_value(DaemonWarning::Quarantine {
                path: entry.clone()
            })
            .unwrap()
        ),
        "{w}"
    );
    let alerts = fx.alerts();
    let quarantine: Vec<_> = alerts.iter().filter(|l| l.contains("quarantine")).collect();
    assert_eq!(quarantine.len(), 1, "{alerts:?}");
    assert!(quarantine[0].contains(entry.to_str().unwrap()));
    // No gc, worktree prune or commit ran in that shadow repository.
    let touched = calls_mention(&core, shadow.to_str().unwrap());
    for t in &touched {
        assert!(
            !t.contains(" gc") && !t.contains("prune") && !t.contains("commit"),
            "{t}"
        );
    }
    assert!(
        fs::symlink_metadata(&entry).is_ok(),
        "quarantine entry left alone"
    );
    // A second status does not print again.
    let _ = status(&d);
    assert_eq!(fx.alerts().len(), alerts.len());
    drop(d);
    core.close().unwrap();
    let _ = id;
}

#[test]
fn quarantine_scan_reports_non_directory_worktrees() {
    let root = tempfile::tempdir().unwrap();
    let shadow = root.path().join("sessions/.repos/s1/tool.git");
    fs::create_dir_all(&shadow).unwrap();
    fs::write(shadow.join("worktrees"), b"x").unwrap();
    let other = root.path().join("sessions/.repos/s2/web.git/worktrees");
    fs::create_dir_all(&other).unwrap();
    std::os::unix::fs::symlink("/tmp", other.join("ws")).unwrap();
    fs::create_dir_all(other.join("fine")).unwrap();
    let got = startup::quarantine_entries(root.path());
    assert_eq!(got, vec![shadow.join("worktrees"), other.join("ws")]);
}

#[test]
fn release_daemon_has_no_test_seams() {
    // This test build has the seams on: the refusal is in force.
    const { assert!(strata_confirm::TEST_SEAMS) };
    assert_eq!(
        startup::refuse_test_seams().unwrap_err().code,
        Code::InvalidInput
    );
    // The binary cargo built for these tests is a seams build: it refuses
    // before it takes the lock, reads config or listens.
    let home = tempfile::Builder::new()
        .prefix("sd-")
        .tempdir_in("/tmp")
        .unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_git-stratad"))
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let line: Value =
        serde_json::from_slice(out.stdout.split(|b| *b == b'\n').next().unwrap()).unwrap();
    assert_eq!(line["ok"], json!(false));
    assert_eq!(line["error"]["detail"]["reason"], json!("test_seams"));
    let cfg = strata_daemon::config_dir_for_home(home.path());
    assert!(
        !cfg.exists(),
        "nothing created under HOME: no lock, no socket"
    );
}

#[test]
fn daemon_does_not_idle_exit() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    serving(&d, || {
        assert!(strata_daemon::rpc::ready(
            &fx.socket(),
            Duration::from_secs(5)
        ));
        // An idle connection and an idle daemon: both still there later.
        let idle = UnixStream::connect(fx.socket()).unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        assert!(!d.stopping());
        let v = call(
            &fx.socket(),
            r#"{"id":"x","method":"daemon_status","params":{}}"#,
        );
        assert_eq!(v["ok"], json!(true));
        drop(idle);
    });
    drop(d);
    core.close().unwrap();
    // No idle timer and no "a workspace keeps it alive" relation in the source.
    let src = concat!(
        include_str!("../src/startup.rs"),
        include_str!("../src/main.rs"),
        include_str!("../src/worker.rs"),
        include_str!("../src/lib.rs")
    );
    for bad in [
        "idle_timeout",
        "IDLE_",
        "exit_when_idle",
        "keep_alive_while",
    ] {
        assert!(!src.contains(bad), "{bad}");
    }
}

#[test]
fn idle_close_is_not_ours() {
    // Closing the connection is the client's business: the daemon keeps
    // serving, and a restart is §5.1 recovery, not reclaiming a container.
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    serving(&d, || {
        for _ in 0..3 {
            let s = UnixStream::connect(fx.socket()).unwrap();
            drop(s);
        }
        let v = call(
            &fx.socket(),
            r#"{"id":2,"method":"daemon_status","params":{"verify":true}}"#,
        );
        assert_eq!(v["ok"], json!(true), "{v}");
        assert_eq!(v["data"]["verify"]["ok"], json!(true));
    });
    drop(d);
    core.close().unwrap();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    assert!(d.recovered.errors.is_empty());
    drop(d);
    core.close().unwrap();
}

#[test]
fn no_linux_install_path() {
    let src = concat!(
        include_str!("../src/startup.rs"),
        include_str!("../src/main.rs"),
        include_str!("../src/worker.rs"),
        include_str!("../src/lib.rs"),
        include_str!("../src/locks.rs"),
        include_str!("../src/rpc.rs"),
        include_str!("../Cargo.toml"),
    );
    for bad in [
        "systemd",
        "/usr/local/bin/git-stratad",
        "/etc/",
        "install_binary",
        "setuid",
        "chown(",
    ] {
        assert!(!src.contains(bad), "{bad}");
    }
    // The daemon does not run installs at startup: a session's deps are
    // installed by `new`, never by start/recover.
    let fx = Dfx::new();
    let before = fx.sb.install_count();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    drop(d);
    core.close().unwrap();
    assert_eq!(fx.sb.install_count(), before);
}

#[test]
fn config_and_realpath_refusals() {
    let fx = Dfx::new();
    fx.write_config_text("[paths\nroot = 1");
    let e = fx.prepare().err().unwrap();
    assert_eq!(e.code, Code::InvalidInput);
    // A repo path that is not its realpath: refused with the realpath.
    let mut cfg = fx.config.clone();
    let main = fx.main("tool");
    fs::create_dir_all(fx.sb.path("links")).unwrap();
    let link = fx.sb.path("links/tool");
    std::os::unix::fs::symlink(&main, &link).unwrap();
    cfg.repos.get_mut(&repo_name("tool")).unwrap().path = link.clone();
    fx.write_config_text(&toml::to_string(&cfg).unwrap());
    let e = fx.prepare().err().unwrap();
    assert_eq!(e.code, Code::InvalidInput);
    assert_eq!(reason(&e), Some("not_realpath"), "{e:?}");
    assert_eq!(e.detail.as_ref().unwrap()["realpath"], json!(main));
    // A failed start released the lock: the good config starts.
    fx.write_config();
    fx.prepare().unwrap().close().unwrap();
}

#[test]
fn two_names_for_one_repository_is_name_taken() {
    // A linked worktree of `tool` named `tool2`: its own realpath, the same
    // common dir, so the same RepoId.
    let fx = Dfx::new();
    let wt = fx.sb.path("wt/tool2");
    fx.sb.git(
        &fx.main("tool"),
        &["worktree", "add", "-q", "-b", "side", wt.to_str().unwrap()],
    );
    let mut cfg = fx.config.clone();
    let mut rc = cfg.repos[&repo_name("tool")].clone();
    rc.path = wt;
    cfg.repos.insert(repo_name("tool2"), rc);
    fx.write_config_text(&toml::to_string(&cfg).unwrap());
    let e = fx
        .prepare()
        .err()
        .expect("same repository under two names refused");
    assert_eq!(e.code, Code::NameTaken, "{e:?}");
    assert_eq!(reason(&e), Some("repo_id"));
}

/// Review P1-5: a ref transaction killed between prepare and commit leaves
/// `refs/strata/**/*.lock`; startup removes the old ones and says so, and
/// keeps a lock newer than its own start (a live git may hold it).
#[test]
fn stale_strata_ref_locks_are_removed_at_startup() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let common = core.gits[&repo_name("tool")].common_dir().to_path_buf();
    let dir = common.join("refs/strata/publish");
    fs::create_dir_all(&dir).unwrap();
    let stale = dir.join("main.lock");
    fs::write(&stale, "0000\n").unwrap();
    let old = SystemTime::now() - Duration::from_secs(3600);
    fs::File::options()
        .write(true)
        .open(&stale)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let fresh = dir.join("live.lock");
    fs::write(&fresh, "").unwrap();
    let later = SystemTime::now() + Duration::from_secs(3600);
    fs::File::options()
        .write(true)
        .open(&fresh)
        .unwrap()
        .set_modified(later)
        .unwrap();
    // Not a lock: kept.
    let keep = dir.join("main");
    fs::write(&keep, "0000\n").unwrap();

    let d = Daemon::start(&core).unwrap();
    assert!(!stale.exists(), "stale lock removed");
    assert!(fresh.exists(), "a lock newer than the start is kept");
    assert!(keep.exists());
    let w = status(&d)["warnings"].clone();
    let want = serde_json::to_value(DaemonWarning::StaleRefLock {
        repo: repo_name("tool"),
        path: stale.clone(),
    })
    .unwrap();
    assert!(w.as_array().unwrap().contains(&want), "{w}");
    assert!(
        fx.alerts().iter().any(|l| l.contains("stale ref lock")),
        "{:?}",
        fx.alerts()
    );
    drop(d);
    core.close().unwrap();
}

/// Review P1-7: a poisoned store writer never recovered while the daemon
/// lived. The serve loop now drains and returns an error (the binary exits
/// non-zero, launchd restarts it, the reopen runs WAL recovery).
#[test]
fn poisoned_store_ends_serve_for_a_restart() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let listener = startup::bind(&d.core.opts.socket).unwrap();
    let ext = AtomicBool::new(false);
    let r = std::thread::scope(|s| {
        let h = s.spawn(|| d.serve(&listener, &ext, &|req| d.handle(req)));
        let reload_waiter = s.spawn(|| core.request_reload(Duration::from_secs(15)));
        let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            assert!(strata_daemon::rpc::ready(
                &fx.socket(),
                Duration::from_secs(5)
            ));
            core.store.poison_for_test();
            let t = Instant::now();
            while !h.is_finished() && t.elapsed() < Duration::from_secs(10) {
                std::thread::sleep(Duration::from_millis(20));
            }
            h.is_finished()
        }));
        if ok.as_ref().map_or(true, |f| !f) {
            d.request_stop();
        }
        let r = h.join().unwrap();
        let refused = reload_waiter.join().unwrap().unwrap_err();
        assert_eq!(reason(&refused), Some("shutting_down"));
        assert!(ok.unwrap(), "serve did not end on its own");
        r
    });
    let e = r.expect_err("serve ends with an error when the store is poisoned");
    assert_eq!(e.code, Code::Unknown);
    assert_eq!(reason(&e), Some("store_poisoned_restart"));
    assert!(
        fx.alerts().iter().any(|l| l.contains("poisoned")),
        "{:?}",
        fx.alerts()
    );
    drop(d);
    let _ = core.close();
}

#[test]
fn print_plist_and_version_only_print() {
    use std::ffi::OsString;
    use strata_daemon::plist::{Invocation, parse_invocation, plist_text};
    let os = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
    assert_eq!(parse_invocation(&[]).unwrap(), Invocation::Serve);
    assert_eq!(parse_invocation(&os(&["-V"])).unwrap(), Invocation::Version);
    assert_eq!(parse_invocation(&os(&["-h"])).unwrap(), Invocation::Help);
    assert_eq!(
        parse_invocation(&os(&["--print-plist"])).unwrap(),
        Invocation::PrintPlist {
            bin: None,
            sockets: false
        }
    );
    // `--sockets` is a flag, before or after the path, at most once.
    for args in [
        &["--print-plist", "--sockets", "/a"][..],
        &["--print-plist", "/a", "--sockets"],
    ] {
        assert_eq!(
            parse_invocation(&os(args)).unwrap(),
            Invocation::PrintPlist {
                bin: Some("/a".into()),
                sockets: true
            }
        );
    }
    assert_eq!(
        parse_invocation(&os(&["--print-plist", "--sockets"])).unwrap(),
        Invocation::PrintPlist {
            bin: None,
            sockets: true
        }
    );
    for bad in [
        &["--print-plist", "rel/git-stratad"][..],
        &["--serve"],
        &["--print-plist", "/a", "/b"],
        &["--print-plist", "--sockets", "--sockets"],
        &["--sockets"],
    ] {
        let e = parse_invocation(&os(bad)).unwrap_err();
        assert_eq!(e.code, Code::InvalidInput, "{bad:?}");
        assert_eq!(e.detail.unwrap()["reason"], json!("args"), "{bad:?}");
    }
    // The (seams) binary prints before the seams refusal and creates nothing.
    let home = tempfile::Builder::new()
        .prefix("sd-")
        .tempdir_in("/tmp")
        .unwrap();
    let run = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_git-stratad"))
            .args(args)
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap()
    };
    let bin = "/opt/homebrew/opt/git-strata/bin/git-stratad";
    let out = run(&["--print-plist", bin]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        plist_text(Path::new(bin), home.path())
    );
    let out = run(&["--print-plist", "--sockets", bin]);
    assert!(out.status.success());
    let with = String::from_utf8(out.stdout).unwrap();
    assert_eq!(
        with,
        strata_daemon::plist::plist_text_with(Path::new(bin), home.path(), true)
    );
    assert!(with.contains("<key>Sockets</key>"));
    let out = run(&["--version"]);
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        format!("git-stratad {}\n", env!("CARGO_PKG_VERSION"))
    );
    let out = run(&["--help"]);
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        strata_daemon::plist::USAGE
    );
    for bad in [&["--bogus"][..], &["--print-plist", "rel/git-stratad"]] {
        let out = run(bad);
        assert!(!out.status.success(), "{bad:?}");
        assert!(out.stdout.is_empty(), "errors go to stderr only: {bad:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).starts_with("git-stratad: "),
            "{bad:?}"
        );
    }
    assert!(
        !strata_daemon::config_dir_for_home(home.path()).exists(),
        "nothing created under HOME"
    );
}

#[test]
fn plist_gives_launchd_the_daemon_socket() {
    use strata_daemon::plist::{plist_text, plist_text_with, sockets_entry};
    let bin = Path::new("/Applications/GIT STRATA.app/Contents/MacOS/git-stratad");
    // A space and an `&` in the path stay one literal string, XML-escaped.
    let home = Path::new("/Users/a b&c");
    // Off by default: the daemon binds its own socket.
    assert!(!plist_text(bin, home).contains("Sockets"));
    let text = plist_text_with(bin, home, true);
    let socket = strata_daemon::socket_path(&strata_daemon::config_dir_for_home(home));
    assert_eq!(
        socket.to_str().unwrap(),
        "/Users/a b&c/Library/Application Support/git-strata/daemon.sock"
    );
    for want in [
        "<key>Sockets</key>",
        "<key>Listener</key>",
        "<key>SockPathName</key>\n      <string>/Users/a b&amp;c/Library/Application Support/git-strata/daemon.sock</string>",
        "<key>SockPathMode</key>\n      <integer>384</integer>",
        "<key>SockType</key>\n      <string>stream</string>",
        "<key>SockListenBacklog</key>\n      <integer>1024</integer>",
        "<key>SuccessfulExit</key>",
    ] {
        assert!(text.contains(want), "missing {want:?} in {text}");
    }
    assert!(text.ends_with("</dict>\n</plist>\n"));
    assert_eq!(
        text.matches("<dict>").count(),
        text.matches("</dict>").count()
    );
    // A path that cannot fit sockaddr_un leaves launchd out of it.
    let long = std::path::PathBuf::from(format!("/Users/{}", "x".repeat(60)));
    assert_eq!(sockets_entry(&long), "");
    assert!(!plist_text_with(bin, &long, true).contains("Sockets"));
    // The socket name is the one the daemon asks launchd for.
    assert_eq!(strata_daemon::launchd_socket::SOCKET_NAME, "Listener");
    assert_eq!(strata_daemon::plist::SOCK_LISTEN_BACKLOG, 1024);
    // The plain plist has no backlog key either.
    assert!(!plist_text(bin, home).contains("SockListenBacklog"));
    // Launch constraints are not authored here. macOS may stamp a cdhash
    // pin at bootstrap; writing one ourselves would not survive an upgrade.
    for text in [plist_text(bin, home), plist_text_with(bin, home, true)] {
        assert!(!text.contains("cdhash"), "{text}");
        assert!(!text.contains("SpawnConstraint"), "{text}");
        assert!(!text.contains("LaunchConstraint"), "{text}");
    }
}

#[test]
fn startup_reconciles_unknown_publish_from_local_tracking_ref() {
    let fx = Dfx::new();
    let (unknown, tip) = {
        let core = fx.prepare().unwrap();
        let d = Daemon::start(&core).unwrap();
        let id = {
            let _catalog = core.admit();
            d.sessions.new(None, &[repo_name("tool")]).unwrap()
        }
        .manifest
        .id;
        fx.sb.write(&ws(&core, &id, "tool"), "src/a.ts", b"a\n");
        let cp = checkpoint(&core, &id, "tool");
        let tip = core.gits[&repo_name("tool")]
            .read_ref(&strata_gitio::remote_ref("origin", "main"))
            .unwrap()
            .expect("origin/main tracking ref");
        let now = SystemTime::now();
        let unknown = core
            .store
            .record_publish(&group(vec![batch(&id, "tool", cp.id, &["src/a.ts"])]), now)
            .unwrap();
        assert!(
            core.store
                .set_publish_phase(
                    unknown,
                    PublishPhase::Running,
                    PublishPhase::Unknown,
                    Some(&json!({ "repo": "tool", "commit": tip.as_str() })),
                    now
                )
                .unwrap()
        );
        drop(d);
        core.close().unwrap();
        (unknown, tip)
    };

    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    assert_eq!(unknown_ids(&status(&d)), Vec::<u64>::new());
    let rec = core.store.publish_record(unknown).unwrap().unwrap();
    assert_eq!(rec.phase, PublishPhase::Done);
    assert_eq!(rec.outcome.unwrap()["reconciled"]["remote"], tip.as_str());
    assert_eq!(push_calls(&core), Vec::<String>::new());
    drop(d);
    core.close().unwrap();
}

#[test]
fn startup_with_unreachable_remote_does_not_block_or_fail() {
    let fx = Dfx::new();
    let unknown = {
        let core = fx.prepare().unwrap();
        let d = Daemon::start(&core).unwrap();
        let id = {
            let _catalog = core.admit();
            d.sessions.new(None, &[repo_name("tool")]).unwrap()
        }
        .manifest
        .id;
        fx.sb.write(&ws(&core, &id, "tool"), "src/a.ts", b"a\n");
        let cp = checkpoint(&core, &id, "tool");
        let now = SystemTime::now();
        let unknown = core
            .store
            .record_publish(&group(vec![batch(&id, "tool", cp.id, &["src/a.ts"])]), now)
            .unwrap();
        assert!(
            core.store
                .set_publish_phase(
                    unknown,
                    PublishPhase::Running,
                    PublishPhase::Unknown,
                    Some(&json!({ "repo": "tool", "commit": "0000000000000000000000000000000000000000" })),
                    now
                )
                .unwrap()
        );
        drop(d);
        core.close().unwrap();
        unknown
    };

    // Point origin to an unreachable remote URL; startup must not hang or fail.
    fx.sb.git(
        &fx.main("tool"),
        &[
            "remote",
            "set-url",
            "origin",
            "http://127.0.0.1:1/offline-remote.git",
        ],
    );

    let t0 = std::time::Instant::now();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "startup should not block on unreachable remote, took {:?}",
        t0.elapsed()
    );
    assert_eq!(unknown_ids(&status(&d)), vec![unknown]);
    assert_eq!(
        core.store.publish_record(unknown).unwrap().unwrap().phase,
        PublishPhase::Unknown
    );
    assert_eq!(push_calls(&core), Vec::<String>::new());
    drop(d);
    core.close().unwrap();
}

/// daemon.md §5.1a: a stop seen between two stages ends the start there. The
/// core still closes, and the next start works.
#[test]
fn a_stop_between_startup_stages_ends_the_start_there() {
    let fx = Dfx::with(&["app", "tool"]);
    let mut stops = 0;
    loop {
        let core = fx.prepare().unwrap();
        let checks = Cell::new(0);
        let stop = || checks.replace(checks.get() + 1) == stops;
        let started = Daemon::start_with_progress(&core, None, &stop)
            .unwrap()
            .is_some();
        core.close().unwrap();
        if started {
            break;
        }
        assert_eq!(checks.get(), stops + 1, "it went on after the stop");
        stops += 1;
    }
    // At the top, before step 10, before each repo's tracking refs, before
    // the rebase_pending rows.
    assert_eq!(stops, 5);
}

/// Start as `worker::serve` does. The errors are what the socket answers at
/// every point a test can reach: before a repo is opened, at each stop check,
/// and at the end.
fn answers_while_starting() -> Vec<Value> {
    let fx = Dfx::with(&["app", "tool"]);
    fx.seed_pins();
    let opts = fx.options();
    let fixture = opts.fixture.clone().unwrap();
    let mut instance = Some(startup::take_instance(&opts).unwrap());
    let state = WaitState::default();
    let waiting = waiting::answer_early(&opts.socket, &state).unwrap();

    let answers = Arc::new(Mutex::new(Vec::new()));
    let ask = {
        let (socket, answers) = (opts.socket.clone(), answers.clone());
        move || {
            let reply = call(&socket, r#"{"id":1,"method":"daemon_status","params":{}}"#);
            answers.lock().unwrap().push(reply["error"].clone());
        }
    };
    let ask_first = ask.clone();
    let core = startup::prepare_locked_with_progress(
        opts,
        fx.confirmer(vec![]).0,
        &move |repo: &Path| {
            ask_first();
            fixture.open_git(repo)
        },
        &mut instance,
        Some(&state),
    )
    .unwrap();
    state.starting();
    let stop = || {
        ask();
        false
    };
    let daemon = Daemon::start_with_progress(&core, Some(&state), &stop).unwrap();
    assert!(daemon.is_some());
    ask();
    drop(daemon);
    drop(waiting);
    core.close().unwrap();
    let answers = answers.lock().unwrap();
    answers.clone()
}

/// A count is out before its work starts and gone once the counted part is
/// done, so a full bar always means ready.
#[test]
fn startup_progress_is_full_only_when_ready() {
    let seen: Vec<_> = answers_while_starting()
        .iter()
        .map(|answer| {
            let p = &answer["detail"]["startup_progress"];
            ["stage", "detail", "current", "total", "percent"].map(|key| p[key].clone())
        })
        .collect();
    let want = json!([
        ["opening_repos", "app", 0, 2, 0],
        ["opening_repos", "tool", 1, 2, 50],
        // Next: stale ref locks.
        ["opening_repos", null, null, null, null],
        // Recover is over. Next: step 10.
        ["scanning_sessions", null, null, null, null],
        ["reconciling", "app", 0, 2, 0],
        ["reconciling", "tool", 1, 2, 50],
        // Next: the rebase_pending rows.
        ["reconciling", null, null, null, null],
        ["ready", null, 1, 1, 100],
    ]);
    assert_eq!(json!(seen), want);
}

/// The desktop app parses the same file
/// (apps/desktop/src/lib/startupProgressContract.test.ts).
#[test]
fn startup_progress_is_what_the_app_reads() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../apps/desktop/src-tauri/tests/fixtures/startup_progress.json");
    let fixture: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let answers = answers_while_starting();
    for (name, want) in fixture.as_object().unwrap() {
        let stage = |answer: &Value| {
            let p = &answer["detail"]["startup_progress"];
            (p["stage"].clone(), p["current"].clone())
        };
        let mut got = answers
            .iter()
            .find(|answer| stage(answer) == stage(want))
            .unwrap_or_else(|| panic!("{name}: {answers:?}"))
            .clone();
        // The two figures that depend on the clock.
        for at in ["/detail/since", "/detail/startup_progress/elapsed_ms"] {
            let value = got.pointer_mut(at).unwrap();
            assert!(value.is_u64(), "{name} {at}: {value}");
            *value = want.pointer(at).unwrap().clone();
        }
        assert_eq!(got, *want, "{name}");
    }
}
