//! Comparing the forks of a session through the daemon (daemon.md, "Comparing
//! forks"): the reply, which checks run and in what order, what makes two
//! results incomparable, and how a comparison ends early.

mod support;

use std::fs;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::{Value, json};
use strata_daemon::handlers::Server;
use strata_daemon::snapshot::sweep;
use strata_daemon::startup::{Core, Daemon};
use strata_types::SessionId;
use support::close;
use support::snap::*;
use support::*;

fn fork(server: &Server<'_, '_>, snap: &Value, ticket: &str) -> SessionId {
    let ask = json!({ "snapshot": snap["id"], "ticket": ticket });
    let made = ok(call(server, "fork", ask));
    serde_json::from_value(made["manifest"]["id"].clone()).unwrap()
}

fn put(core: &Core, id: &SessionId, repo: &str, path: &str, text: &str) {
    fs::write(ws(core, id, repo).join(path), text).unwrap();
}

fn compare(server: &Server<'_, '_>, parent: &SessionId) -> Value {
    ok(call(server, "compare", json!({ "parent": parent })))
}

/// The row of one fork, whatever group it is in.
fn row(told: &Value, id: &SessionId) -> Value {
    let groups = told["groups"].as_array().unwrap().iter();
    let mut forks = groups.flat_map(|g| g["forks"].as_array().unwrap());
    let found = forks.find(|f| f["session"] == json!(id));
    found
        .unwrap_or_else(|| panic!("no {id} in {told:#}"))
        .clone()
}

fn checks(row: &Value, repo: &str) -> Value {
    row["repos"][repo]["checks"].clone()
}

/// Whether each check of `repo` passed, in their order.
fn passed(row: &Value, repo: &str) -> Vec<bool> {
    let checks = checks(row, repo);
    let runs = checks["runs"].as_array();
    let runs = runs.unwrap_or_else(|| panic!("no runs in {checks:#}"));
    runs.iter().map(|r| r["passed"] == true).collect()
}

fn reasons(row: &Value) -> Vec<&str> {
    let all = row["differs"].as_array().unwrap().iter();
    all.map(|d| d["reason"].as_str().unwrap()).collect()
}

/// A fixture whose repo `tool` has `checks`.
fn checked(names: &[&str], checks: &[&str]) -> Dfx {
    let mut fx = Dfx::with(names);
    let tool = fx.config.repos.get_mut(&repo_name("tool")).unwrap();
    tool.checks = checks.iter().map(|c| c.to_string()).collect();
    fx.write_config();
    fx
}

/// A program of the sandbox as a check, which can use `$STATE`.
fn program(fx: &mut Dfx, name: &str, body: &str) {
    let state = fx.sb.state.display();
    fx.sb
        .write_program(name, &format!("#!/bin/sh\nSTATE='{state}'\n{body}\n"));
    let line = fx.sb.bin.join(name).display().to_string();
    let tool = fx.config.repos.get_mut(&repo_name("tool")).unwrap();
    tool.checks.push(line);
    fx.write_config();
}

/// Where the states are put together.
fn bench(fx: &Dfx) -> PathBuf {
    fx.config.paths.root.join("sessions/.strata-compare")
}

/// No capture of a comparison is left.
fn no_captures(server: &Server<'_, '_>, forks: &[&SessionId]) {
    for id in forks {
        assert_eq!(list(server, json!({ "session": id })), Vec::<Value>::new());
    }
}

#[test]
fn each_fork_is_measured_from_the_state_it_began_as() {
    let fx = Dfx::with(&["tool", "front"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let parent = session(server);
        write(&core, &parent, "tool", "one\ntwo\nthree\n");
        let snap = create(server, &parent);
        let [a, b, gone] = ["try-a", "try-b", "gone"].map(|t| fork(server, &snap, t));
        write(&core, &a, "tool", "one\nTWO\nthree\nfour\n");
        put(&core, &a, "tool", "new.txt", "new\n");
        fs::write(ws(&core, &a, "tool").join("logo.bin"), [0u8, 159, 146, 150]).unwrap();
        // What the parent does meanwhile is not part of any fork.
        write(&core, &parent, "tool", "later\n");
        let tool = ws(&core, &gone, "tool");
        fx.sb.git(&tool, &["checkout", "-q", "--", "."]);
        ok(call(
            server,
            "rm",
            json!({ "session": gone, "discard": false }),
        ));

        let told = compare(server, &parent);
        assert_eq!(told["parent"], json!(parent));
        assert_eq!(told["not_compared"], json!([]));
        let next = told["next"].as_str().unwrap();
        assert!(
            next.contains(&format!("--into {parent} --dry-run")),
            "{next}"
        );
        let [group] = told["groups"].as_array().unwrap().as_slice() else {
            panic!("one snapshot, one group: {told:#}");
        };
        assert_eq!(group["snapshot"], snap["id"]);
        let start = &group["start"]["repos"];
        assert_eq!(start["tool"]["head"], snap["repos"]["tool"]["head"]);
        assert_eq!(start["tool"]["checks"], json!({ "state": "none" }));
        assert_eq!(start.get("front"), None, "tracked repos only");
        let forks = group["forks"].as_array().unwrap().iter();
        let forks: Vec<&Value> = forks.map(|f| &f["session"]).collect();
        assert_eq!(forks, [&json!(a), &json!(b)], "oldest first");

        let (first, second) = (row(&told, &a), row(&told, &b));
        assert_eq!(first["ticket"], "try-a");
        assert_eq!(
            (&first["comparable"], &first["differs"]),
            (&json!(true), &json!([]))
        );
        let tool = &first["repos"]["tool"];
        let totals = json!({ "files": 3, "added": 3, "removed": 1, "uncounted": 1 });
        assert_eq!(tool["totals"], totals, "{tool:#}");
        let files = json!([
            { "path": "logo.bin", "change": "added" },
            { "path": "new.txt", "change": "added", "added": 1, "removed": 0 },
            { "path": "src/index.ts", "change": "modified", "added": 2, "removed": 1 },
        ]);
        assert_eq!(tool["files"], files);
        assert_eq!(
            (&tool["packages"], &tool["left_out"]),
            (&json!(null), &json!([]))
        );
        assert_eq!(first["repos"].get("front"), None);
        let nothing = json!({ "files": 0, "added": 0, "removed": 0, "uncounted": 0 });
        assert_eq!(second["repos"]["tool"]["totals"], nothing);

        no_captures(server, &[&a, &b]);
        assert!(!bench(&fx).exists());
    });
}

/// The forks are only read, so a fork that is worked on is not in the way.
#[test]
fn a_check_that_a_fork_broke_is_told_from_one_that_failed_before() {
    let mut fx = checked(&["tool"], &["grep -q good src/index.ts"]);
    program(
        &mut fx,
        "log",
        "pwd >> \"$STATE/ran\"; echo to be read; test -f new.txt",
    );
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let parent = session(server);
        write(&core, &parent, "tool", "bad\n");
        let snap = create(server, &parent);
        let [fixed, tried, idle] = ["fixed", "tried", "idle"].map(|t| fork(server, &snap, t));
        write(&core, &fixed, "tool", "good\n");
        put(&core, &fixed, "tool", "new.txt", "new\n");
        write(&core, &tried, "tool", "still bad\n");

        let told = compare(server, &parent);
        let start = &told["groups"][0]["start"]["repos"]["tool"]["checks"];
        assert_eq!(
            (&start["state"], &start["passed"]),
            (&json!("ran"), &json!(false))
        );
        let (fixed, tried, idle) = (row(&told, &fixed), row(&told, &tried), row(&told, &idle));
        assert_eq!(passed(&fixed, "tool"), [true, true]);
        assert_eq!(passed(&tried, "tool"), [false, false], "the second ran too");
        assert_eq!(checks(&idle, "tool"), json!({ "state": "not_needed" }));
        for fork in [&fixed, &tried, &idle] {
            assert_eq!(fork["comparable"], true, "a failed check says a lot");
        }

        let ran = checks(&tried, "tool");
        assert_eq!(ran["passed"], false);
        let run = &ran["runs"][1];
        assert_eq!(run["exit_code"], 1);
        assert_eq!(run["output_tail"], "to be read\n");
        assert_eq!(run["timed_out"], false);
        for time in ["seconds", "cpu_seconds"] {
            let sum: f64 = [0, 1]
                .map(|n| ran["runs"][n][time].as_f64().unwrap())
                .iter()
                .sum();
            assert!((ran[time].as_f64().unwrap() - sum).abs() < 0.01, "{ran:#}");
        }
        assert_eq!(checks(&fixed, "tool")["runs"][1].get("output_tail"), None);

        // One place, for one state after the other.
        let ran = fs::read_to_string(fx.sb.state.join("ran")).unwrap();
        let place = bench(&fx).join("tool").display().to_string();
        assert_eq!(ran.lines().collect::<Vec<_>>(), [&place; 3]);
        assert!(!bench(&fx).exists());

        let ask = json!({ "parent": parent, "no_checks": true });
        let told = ok(call(server, "compare", ask));
        let start = &told["groups"][0]["start"]["repos"]["tool"]["checks"];
        assert_eq!(start, &json!({ "state": "not_asked" }));
    });
}

/// A check that looks at a sibling runs when only that one changed, and finds
/// it beside its repo.
#[test]
fn a_change_of_a_sibling_runs_the_checks_that_look_at_it() {
    let mut fx = checked(&["tool", "front"], &["grep -q good ../front/src/index.ts"]);
    let tool = fx.config.repos.get_mut(&repo_name("tool")).unwrap();
    tool.check_siblings = vec![repo_name("front")];
    fx.write_config();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let parent = close::new_in(server, &["tool", "front"]);
        let snap = create(server, &parent);
        let [a, b] = ["a", "b"].map(|t| fork(server, &snap, t));
        write(&core, &a, "front", "good\n");
        let told = compare(server, &parent);
        let start = &told["groups"][0]["start"]["repos"];
        assert_eq!(start["tool"]["checks"]["passed"], false);
        assert_eq!(start["front"]["checks"], json!({ "state": "none" }));
        let (a, b) = (row(&told, &a), row(&told, &b));
        assert_eq!(a["repos"]["tool"]["totals"]["files"], 0);
        assert_eq!(passed(&a, "tool"), [true]);
        assert_eq!(checks(&b, "tool"), json!({ "state": "not_needed" }));
    });
}

/// As for a publish, all repos of a session are there, also one that the
/// configuration of the checked repo does not name. What the checks of one repo
/// write there is gone before those of the next one run.
#[test]
fn the_checks_of_each_repo_find_the_others_as_the_state_has_them() {
    let mut fx = checked(&["tool", "front"], &["grep -q good ../front/src/index.ts"]);
    program(&mut fx, "untouched", "test ! -e left.txt");
    let front = fx.config.repos.get_mut(&repo_name("front")).unwrap();
    front.checks = vec!["touch ../tool/left.txt".into()];
    fx.write_config();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let parent = close::new_in(server, &["tool", "front"]);
        write(&core, &parent, "front", "good\n");
        let snap = create(server, &parent);
        let id = fork(server, &snap, "a");
        for repo in ["tool", "front"] {
            put(&core, &id, repo, "new.txt", "new\n");
        }
        let told = compare(server, &parent);
        let start = &told["groups"][0]["start"]["repos"];
        assert_eq!(start["tool"]["checks"]["passed"], true, "{start:#}");
        let fork = row(&told, &id);
        assert_eq!(passed(&fork, "front"), [true]);
        assert_eq!(passed(&fork, "tool"), [true, true], "{fork:#}");
    });
}

/// A publish fetches and builds a sibling that the session does not have. A
/// comparison takes it as it is built already, or leaves the checks out.
#[test]
fn a_sibling_that_no_fork_has_is_not_built_for_a_comparison() {
    let mut fx = checked(&["tool", "front"], &["test -d ../front/src"]);
    let tool = fx.config.repos.get_mut(&repo_name("tool")).unwrap();
    tool.check_siblings = vec![repo_name("front")];
    fx.write_config();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let parent = close::new_only(server, &["tool"]);
        let snap = create(server, &parent);
        let id = fork(server, &snap, "a");
        put(&core, &id, "tool", "new.txt", "new\n");
        let installs = fx.sb.install_count();
        let told = compare(server, &parent);
        let left = row(&told, &id);
        assert_eq!(reasons(&left), ["checks_skipped"], "{left:#}");
        let why = checks(&left, "tool");
        let state = (&why["state"], &why["reason"]);
        assert_eq!(state, (&json!("skipped"), &json!("siblings_not_built")));
        let fix = &why["error"]["detail"]["fix"];
        assert_eq!(fix, "git-strata new --repo front builds it");
        assert_eq!(fx.sb.install_count(), installs);
        assert!(!bench(&fx).exists());

        close::new_only(server, &["front"]);
        let installs = fx.sb.install_count();
        let told = compare(server, &parent);
        let ran = row(&told, &id);
        assert_eq!(passed(&ran, "tool"), [true]);
        assert_eq!(reasons(&ran), Vec::<&str>::new());
        assert_eq!(fx.sb.install_count(), installs);
    });
}

#[test]
fn what_makes_results_incomparable_is_named() {
    let fx = checked(&["tool"], &["true"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let parent = session(server);
        let snap = create(server, &parent);
        let [deps, socket, plain, bumped] =
            ["deps", "socket", "plain", "bumped"].map(|t| fork(server, &snap, t));
        // Another lockfile, for which nothing is installed anywhere.
        put(&core, &deps, "tool", "bun.lock", "lock v2\n");
        // An install input, but nothing in it that an install depends on.
        let version = PACKAGE_JSON.replace("1.0.87", "1.0.88");
        put(&core, &bumped, "tool", "package.json", &version);
        put(&core, &socket, "tool", "new.txt", "new\n");
        let at = ws(&core, &socket, "tool").join("run.sock");
        let _socket = std::os::unix::net::UnixListener::bind(&at).unwrap();
        put(&core, &plain, "tool", "new.txt", "new\n");

        let told = compare(server, &parent);
        let (deps, socket, plain) = (row(&told, &deps), row(&told, &socket), row(&told, &plain));
        assert_eq!(
            reasons(&deps),
            ["other_deps", "deps_not_sealed"],
            "{deps:#}"
        );
        assert_eq!(deps["repos"]["tool"]["install_inputs"], json!(["bun.lock"]));
        assert_eq!(checks(&deps, "tool")["state"], "skipped");
        assert_eq!(checks(&deps, "tool")["reason"], "deps_not_sealed");
        assert_eq!(reasons(&socket), ["left_out"], "{socket:#}");
        assert_eq!(passed(&socket, "tool"), [true]);
        assert_eq!(reasons(&plain), Vec::<&str>::new());
        let bumped = row(&told, &bumped);
        assert_eq!(
            bumped["repos"]["tool"]["install_inputs"],
            json!(["package.json"])
        );
        assert_eq!(reasons(&bumped), Vec::<&str>::new(), "{bumped:#}");
        assert_eq!(passed(&bumped, "tool"), [true]);
        let same = |row: &Value| row["comparable"] == true;
        assert_eq!(
            (same(&deps), same(&socket), same(&plain)),
            (false, false, true)
        );
    });
}

/// The way out that `deps_not_sealed` names. Each fork moves itself to the
/// dependencies it asks for, on the tree it began with, also where a sibling
/// asked for the same ones before it.
#[test]
fn a_fork_that_switched_its_dependencies_is_checked_with_them() {
    let fx = checked(&["tool"], &["true"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let parent = session(server);
        let snap = create(server, &parent);
        let forks = ["a", "b"].map(|t| fork(server, &snap, t));
        let base = |id: &SessionId| {
            let session = core.store.session(id).unwrap().unwrap();
            session.manifest.repos[&repo_name("tool")].base.clone()
        };
        let start = base(&parent);
        for id in &forks {
            put(&core, id, "tool", "package.json", NEW_DEP);
            let ask = json!({ "session": id, "repo": "tool", "switch": true });
            let told = ok(call(server, "deps_propose", ask));
            assert_eq!(told["switched"][0]["kind"], "moved", "{told:#}");
            assert_eq!(told["proposal"]["origin"]["session"], json!(id));
            assert_eq!(told["proposal"]["to"], json!(base(id).deps));
            assert_eq!(base(id).tree, start.tree);
            assert_ne!(base(id).deps, start.deps);
        }
        assert_eq!(base(&parent), start);

        let told = compare(server, &parent);
        for id in &forks {
            let fork = row(&told, id);
            assert_eq!(reasons(&fork), ["other_deps"], "{fork:#}");
            assert_eq!(passed(&fork, "tool"), [true]);
        }
    });
}

/// What counts is the set that the checks ran with. Here the state that all
/// began as already asks for new packages, and one fork had them installed.
#[test]
fn a_set_that_one_fork_had_installed_is_there_for_all_states() {
    let fx = checked(&["tool"], &["test -d node_modules/x"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let parent = session(server);
        put(&core, &parent, "tool", "package.json", NEW_DEP);
        let snap = create(server, &parent);
        let forks = ["a", "b"].map(|t| fork(server, &snap, t));
        for id in &forks {
            put(&core, id, "tool", "new.txt", "new\n");
        }
        let start = |told: &Value| told["groups"][0]["start"]["repos"]["tool"]["checks"].clone();
        let told = compare(server, &parent);
        assert_eq!(start(&told)["reason"], "deps_not_sealed", "{told:#}");
        for id in &forks {
            let fork = row(&told, id);
            assert_eq!(reasons(&fork), ["deps_not_sealed"], "{fork:#}");
        }

        let ask = json!({ "session": forks[0], "repo": "tool", "switch": true });
        ok(call(server, "deps_propose", ask));
        let told = compare(server, &parent);
        assert_eq!(start(&told)["passed"], true, "{told:#}");
        for id in &forks {
            let fork = row(&told, id);
            assert_eq!(passed(&fork, "tool"), [true]);
            assert_eq!(reasons(&fork), Vec::<&str>::new(), "{fork:#}");
        }
    });
}

#[test]
fn forks_of_two_snapshots_are_two_groups() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let parent = session(server);
        let old = create(server, &parent);
        let a = fork(server, &old, "a");
        write(&core, &parent, "tool", "further\n");
        let new = create(server, &parent);
        let (b, c) = (fork(server, &new, "b"), fork(server, &old, "c"));
        let told = compare(server, &parent);
        let of = |at: usize| {
            let group = &told["groups"][at];
            let forks = group["forks"].as_array().unwrap().iter();
            let forks: Vec<Value> = forks.map(|f| f["session"].clone()).collect();
            (group["snapshot"].clone(), forks)
        };
        assert_eq!(told["groups"].as_array().unwrap().len(), 2);
        assert_eq!(of(0), (old["id"].clone(), vec![json!(a), json!(c)]));
        assert_eq!(of(1), (new["id"].clone(), vec![json!(b)]));
        // The newer start holds the parent's edit, so it is no work of the fork.
        assert_eq!(row(&told, &b)["repos"]["tool"]["totals"]["files"], 0);
    });
}

/// One fork that is busy does not keep the others from being compared.
#[test]
fn a_fork_that_cannot_be_read_is_named_and_left_out() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let parent = session(server);
        let snap = create(server, &parent);
        let [a, b] = ["a", "b"].map(|t| fork(server, &snap, t));
        std::thread::scope(|s| {
            let one = std::slice::from_ref(&a);
            let busy = holding(s, |hold| core.locks.with_sessions(one, hold));
            let told = call(server, "compare", json!({ "parent": parent }));
            drop(busy);
            let told = ok(told);
            let [left] = told["not_compared"].as_array().unwrap().as_slice() else {
                panic!("{told:#}");
            };
            assert_eq!(left["session"], json!(a));
            assert_eq!(left["error"]["code"], "Busy");
            assert_eq!(left["error"]["detail"]["reason"], "lock_wait");
            row(&told, &b);
        });
        no_captures(server, &[&a, &b]);
    });
}

/// The check waits for `go`, and leaves its process id.
fn waiting(fx: &mut Dfx) {
    let body = "echo $$ > \"$STATE/pid.new\"; mv \"$STATE/pid.new\" \"$STATE/pid\"\nuntil [ -f \"$STATE/go\" ]; do sleep 0.05; done";
    program(fx, "waits", body);
}

fn started(fx: &Dfx) -> libc::pid_t {
    let pid = fx.sb.state.join("pid");
    until("the check did not start", || pid.exists());
    fs::read_to_string(pid).unwrap().trim().parse().unwrap()
}

/// A parent with one fork that has something to check.
fn with_work(core: &Core, server: &Server<'_, '_>) -> (SessionId, SessionId) {
    let parent = session(server);
    let snap = create(server, &parent);
    let id = fork(server, &snap, "a");
    put(core, &id, "tool", "new.txt", "new\n");
    (parent, id)
}

#[test]
fn one_comparison_runs_checks_at_a_time_and_nobody_else_waits() {
    let mut fx = Dfx::new();
    waiting(&mut fx);
    let core = fx.prepare().unwrap();
    with_server(&core, |d, trackers, server| {
        let (parent, id) = with_work(&core, server);
        std::thread::scope(|s| {
            let first = s.spawn(|| {
                let server = Server::new(d, trackers);
                call(&server, "compare", json!({ "parent": parent }))
            });
            started(&fx);
            let no = call(server, "compare", json!({ "parent": parent }));
            assert_eq!(refused(&no), ("Busy", "compare_running"));
            assert_eq!(no["error"]["detail"]["retry_safe"], true);
            let ask = json!({ "parent": parent, "no_checks": true });
            ok(call(server, "compare", ask));
            // The fork is free again since it was read.
            put(&core, &id, "tool", "new.txt", "later\n");
            let ask = json!({ "session": id, "repo": "tool", "paths": [], "reason": { "kind": "Manual", "message": "work" } });
            ok(call(server, "checkpoint", ask));
            fs::write(fx.sb.state.join("go"), "").unwrap();
            let told = ok(first.join().unwrap());
            assert_eq!(passed(&row(&told, &id), "tool"), [true]);
        });
    });
}

/// Somebody works in the fork when the comparison ends. It does not wait for
/// long, and the next sweep takes what it held.
#[test]
fn the_capture_of_a_busy_fork_goes_with_the_next_sweep() {
    let mut fx = Dfx::new();
    waiting(&mut fx);
    let core = fx.prepare().unwrap();
    with_server(&core, |d, trackers, server| {
        let (parent, id) = with_work(&core, server);
        let told = std::thread::scope(|s| {
            let asked = s.spawn(|| {
                let server = Server::new(d, trackers);
                call(&server, "compare", json!({ "parent": parent }))
            });
            started(&fx);
            let one = std::slice::from_ref(&id);
            let busy = holding(s, |hold| core.locks.with_sessions(one, hold));
            fs::write(fx.sb.state.join("go"), "").unwrap();
            let told = asked.join().unwrap();
            drop(busy);
            told
        });
        assert_eq!(passed(&row(&ok(told), &id), "tool"), [true]);
        let left = list(server, json!({ "session": id }));
        assert_eq!(left[0]["state"], "releasing", "{left:#?}");
        let done = sweep(d, SystemTime::now());
        assert_eq!(done["released"][0]["snapshot"], left[0]["id"], "{done:#}");
        no_captures(server, &[&id]);
    });
}

fn gone(pid: libc::pid_t) -> bool {
    // SAFETY: signal 0 only asks whether the process is there.
    unsafe { libc::kill(pid, 0) != 0 }
}

/// Nobody reads the answer any more, so the checks end, and what the
/// comparison held goes.
#[test]
fn a_comparison_ends_when_its_client_is_gone() {
    let mut fx = Dfx::new();
    waiting(&mut fx);
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    serving(&d, || {
        let ask = |method: &str, params: Value| over_socket(&fx.socket(), method, params);
        let made = ask("new", json!({ "ticket": null, "repos": ["tool"] }));
        let parent = made["session"]["manifest"]["id"].clone();
        let snap = ask("snapshot_create", json!({ "session": parent }));
        let made = ask("fork", one(&snap["snapshot"]));
        let id: SessionId = serde_json::from_value(made["manifest"]["id"].clone()).unwrap();
        put(&core, &id, "tool", "new.txt", "new\n");

        let mut client = UnixStream::connect(fx.socket()).unwrap();
        let request = json!({ "id": 7, "method": "compare", "params": { "parent": parent } });
        writeln!(client, "{request}").unwrap();
        let pid = started(&fx);
        drop(client);
        until("the check goes on for nobody", || gone(pid));
        until("the capture stays", || {
            let left = ask("snapshot_list", json!({ "session": id }));
            left["snapshots"] == json!([])
        });
    });
}

#[test]
fn a_closing_daemon_ends_a_comparison() {
    let mut fx = Dfx::new();
    waiting(&mut fx);
    let core = fx.prepare().unwrap();
    with_server(&core, |d, trackers, server| {
        let (parent, _) = with_work(&core, server);
        std::thread::scope(|s| {
            let asked = s.spawn(|| {
                let server = Server::new(d, trackers);
                call(&server, "compare", json!({ "parent": parent }))
            });
            let pid = started(&fx);
            core.locks.shutdown();
            let no = asked.join().unwrap();
            assert_eq!(refused(&no), ("ReadOnly", "shutting_down"));
            assert!(gone(pid));
        });
    });
}

/// What a comparison left that was killed is no session, and the next daemon
/// takes it away.
#[test]
fn the_next_daemon_clears_the_place_of_a_comparison_that_was_cut_off() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let left = bench(&fx).join("tool/src");
    fs::create_dir_all(&left).unwrap();
    fs::write(left.join("index.ts"), "left\n").unwrap();
    with_server(&core, |_, _, _| assert!(!bench(&fx).exists()));
}

#[test]
fn a_parent_without_forks_has_nothing_to_compare() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let parent = session(server);
        let ask = |id: &str| call(server, "compare", json!({ "parent": id }));
        let no = ask(parent.as_str());
        assert_eq!(refused(&no), ("InvalidInput", "no_forks"));
        assert_eq!(refused(&ask("s-missingx")).0, "NoSuchSession");

        // A parent that is closed still has its forks, only not to merge them.
        let snap = create(server, &parent);
        let id = fork(server, &snap, "a");
        ok(call(
            server,
            "rm",
            json!({ "session": parent, "discard": false }),
        ));
        let told = compare(server, &parent);
        row(&told, &id);
        let next = told["next"].as_str().unwrap();
        assert!(next.contains("is closed"), "{next}");
        assert!(!Path::new(&fx.sb.state.join("ran")).exists());
    });
}
