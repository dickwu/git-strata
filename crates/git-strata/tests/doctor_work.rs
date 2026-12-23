//! `git-strata doctor` over the store, the repos, the sessions and their
//! workspaces. The commands it names are run: one that changes something ends
//! its finding, or stops where it asks a human; one that only shows something
//! works. `doctor.rs` has the contract and the daemon, `doctor_publish.rs`
//! what waits for a push, an approval or an install.

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

use serde_json::json;
use strata_client::Kind;
use strata_daemon::periodic_fetch::{FETCHING, SKIPPED};
use strata_store::{Lifecycle, MoveState};
use strata_types::{CommitOid, RetainedGenerated, SessionId, TreeOid};
use support::doctor::*;
use support::live::{Live, PACKAGE_JSON, write};
use support::tree::Tree;
use support::{Run, git};

#[test]
fn an_unreadable_store_stops_only_what_reads_it() {
    let lv = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    // Before the daemon's first start.
    let d = lv.run(&["doctor", "--json"]).ok();
    assert_check(&d, "store/open", "fail", "store_missing");
    assert_check(&d, "repo:tool/checkout", "pass", "ok");
    assert_check(&d, "repo:tool/chain", "pass", "nothing_published");
    assert_blocked(&d, "repo:tool/fetch", "store/open");
    assert!(!lv.root.exists(), "nothing was created");

    lv.serve(|_| lv.new_session("T-1", "tool"));
    let db = lv.root.join("store/store.db");
    // SQLite's `user_version`: a store some later release wrote.
    let mut newer = fs::read(&db).unwrap();
    newer[60..64].copy_from_slice(&99u32.to_be_bytes());
    fs::write(&db, &newer).unwrap();
    let d = lv.run(&["doctor", "--session", "T-1"]).ok();
    assert_check(&d, "store/open", "fail", "cli_too_old");
    assert_blocked(&d, "session:T-1/state", "store/open");
    let scope = json!({ "session": "T-1", "repo": null });
    assert_eq!(d["scope"], scope, "as given: nobody can say whose");
    let repo = find(&d, "repo:tool/checkout");
    assert_eq!(repo, None, "nor which repos it has");

    fs::write(&db, b"not a database").unwrap();
    let d = lv.run(&["doctor", "--json"]).ok();
    assert_status(&d, "store/open", "fail");
    assert_no_command(&d, "store/open");
    assert_blocked(&d, "store/integrity", "store/open");
    assert_check(&d, "repo:tool/checkout", "pass", "ok");
    assert_eq!(fs::read(&db).unwrap(), b"not a database", "no repair");
}

/// The daemon makes a store only where there was none: not beside the data of
/// one that is gone, and not in place of a volume that is away.
#[test]
fn a_store_that_is_gone_is_not_started_over() {
    let lv = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    lv.serve(|_| lv.new_session("T-1", "tool"));
    await_unlocked(&lv.home);
    let look = || lv.run(&["doctor", "--json"]).ok();
    fs::rename(lv.root.join("store"), lv.sb.join("store")).unwrap();
    let d = look();
    assert_check(&d, "store/open", "fail", "store_db_missing");
    assert_no_command(&d, "store/open");
    assert_blocked(&d, "store/sessions", "store/open");

    let file = lv.home.config_dir().join("config.toml");
    let (config, root) = (
        fs::read_to_string(&file).unwrap(),
        lv.root.to_str().unwrap(),
    );
    let away = "/Volumes/git-strata-test-no-such-volume/strata";
    fs::write(&file, config.replace(root, away)).unwrap();
    let d = look();
    assert_check(&d, "store/open", "fail", "store_missing");
    assert_no_command(&d, "store/open");
    let note = &check(&d, "store/open")["next"]["note"];
    assert!(note.as_str().unwrap().starts_with("mount "), "{note}");
}

/// The daemon migrates a store as it starts; doctor reads the old one as it
/// is. Only what every reader needs beside it appears: the lock that keeps a
/// compaction away, the engine's log, and the memory its readers share.
#[test]
fn an_older_store_is_read_and_left_as_it_is() {
    let lv = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    lv.serve(|_| ());
    await_unlocked(&lv.home);
    put_old_store(&lv.root);
    let store = lv.root.join("store");
    let db = store.join("store.db");
    let names = || {
        let entries = fs::read_dir(&store).unwrap();
        let mut names: Vec<_> = entries.map(|e| e.unwrap().file_name()).collect();
        names.sort();
        names
    };
    let (before, listed) = (fs::read(&db).unwrap(), names());
    let d = lv.run(&["doctor", "--json"]).ok();
    assert_check(&d, "store/open", "warn", "store_not_migrated");
    let next = &check(&d, "store/open")["next"];
    assert_eq!(next["run"], "git-strata daemon start");
    assert_blocked(&d, "store/integrity", "store/open");
    for list in ["sessions", "publishes", "proposals"] {
        assert_status(&d, &format!("store/{list}"), "pass");
    }
    assert!(fs::read(&db).unwrap() == before, "the store was written to");
    let own = ["READERS", "store.db-tshm", "store.db-wal"];
    let names = names().into_iter().filter(|n| !listed.contains(n));
    assert_eq!(names.collect::<Vec<_>>(), own);
    let [lock, shared, log] = own.map(|name| store.join(name));
    for empty in [lock, log] {
        assert_eq!(fs::read(&empty).unwrap(), b"", "{empty:?}");
    }

    // Once they are there, a run touches the shared memory at most.
    let before = Tree::of(lv.home.path());
    lv.run(&["doctor", "--json"]).ok();
    before.assert_same_but(lv.home.path(), &shared);
}

/// A directory nobody may list is not an empty one.
#[test]
fn what_may_not_be_read_is_a_finding() {
    let lv = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    lv.serve(|_| {
        let s = lv.new_session("T-1", "tool");
        let sessions = lv.root.join("sessions");
        let mode = |mode| fs::set_permissions(&sessions, fs::Permissions::from_mode(mode)).unwrap();
        mode(0o000);
        let r = lv.run(&["doctor", "--json"]);
        mode(0o755);
        let d = r.ok();
        for id in ["store/leftovers", &format!("workspace:{s}/tool/files")] {
            assert_check(&d, id, "fail", "unreadable");
            assert_no_command(&d, id);
            let error = &check(&d, id)["evidence"]["error"];
            assert!(error.as_str().unwrap().contains("~/"), "names it: {error}");
        }
    });
}

/// Foreign keys keep the record of the dependencies a session has, so only a
/// damaged store lacks it.
#[test]
fn dependencies_without_a_record_are_no_pass() {
    let lv = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    let s = lv.serve(|_| lv.new_session("T-1", "tool"));
    let damage = "PRAGMA foreign_keys = OFF; UPDATE strata_gc_gate SET active = 1; \
                  DELETE FROM deps_sets; UPDATE strata_gc_gate SET active = 0;";
    let done = Command::new("/usr/bin/sqlite3")
        .arg(lv.root.join("store/store.db"))
        .arg(damage)
        .output()
        .unwrap();
    assert!(done.status.success() && done.stderr.is_empty(), "{done:?}");

    let d = lv.run(&["doctor", "--session", "T-1"]).ok();
    let deps = format!("workspace:{s}/tool/deps");
    assert_check(&d, &deps, "fail", "deps_set_missing");
    assert_no_command(&d, &deps);
}

#[test]
fn drift_a_stale_base_and_conflicts_are_fixed_by_the_step_given() {
    let lv = Live::with_deps(&["tool"], &[("a.txt", b"one\n")], &["tool"]);
    lv.serve(|core| {
        let s = lv.new_session("T-1", "tool");
        let look = || lv.run(&["doctor", "--session", "T-1", "--json"]).ok();
        let deps = format!("workspace:{s}/tool/deps");
        let sync = format!("workspace:{s}/tool/sync");

        write(&lv.ws(&s, "tool"), "package.json", NEW_DEP.as_bytes());
        let d = look();
        assert_check(&d, &deps, "warn", "deps_drift");
        session_step(&lv.home, &d, &deps);
        assert_check(&look(), &deps, "pass", "ok");
        write(&lv.ws(&s, "tool"), "package.json", PACKAGE_JSON.as_bytes());
        session_step(&lv.home, &look(), &deps);

        advance_main(&lv, core, "tool", "b.txt", b"main\n");
        advance_main(&lv, core, "tool", "c.txt", b"main\n");
        let d = look();
        assert_check(&d, &sync, "warn", "behind_main");
        assert_eq!(check(&d, &sync)["evidence"]["commits"], 2);
        session_step(&lv.home, &d, &sync);
        let d = look();
        assert_check(&d, &sync, "pass", "ok");
        assert_status(&d, &format!("workspace:{s}/tool/trees"), "pass");
        assert!(lv.ws(&s, "tool").join("c.txt").is_file());

        // Conflicts a finished move kept, made as in `cwd_guard.rs`. Of a
        // generated file the move kept the session's version.
        let conflict = |generated: &[&str]| {
            let rec = core.store.session(&s).unwrap().unwrap();
            let ws = &rec.manifest.repos[&rn("tool")];
            let staging = ws.path.with_file_name(".strata-tmp-move-tool-fixture");
            let (repo, at) = (rn("tool"), SystemTime::now());
            let paths = [path("a.txt"), path("it's b.txt")];
            let n = core
                .store
                .begin_move(&s, &repo, &ws.base, &ws.head, &staging, at)
                .unwrap();
            let kept = generated.iter().map(|p| RetainedGenerated {
                path: path(p),
                pattern: p.to_string(),
                target: ws.head.clone(),
                retained_at: at,
            });
            let kept = json!({ "retained_generated": kept.collect::<Vec<_>>() });
            core.store
                .record_sync_resolution(&s, &repo, n, &kept)
                .unwrap();
            let (from, to) = (MoveState::Preparing, MoveState::Swapping);
            core.store
                .set_move_state(&s, &repo, n, from, to, Some(&paths), at)
                .unwrap();
            core.store.finish_move(&s, &repo, n, &paths, at).unwrap();
            let d = look();
            assert_check(&d, &sync, "warn", "sync_conflicts");
            let shown = &check(&d, &sync)["evidence"]["paths"];
            assert_eq!(*shown, json!(["a.txt", "it's b.txt"]));
            d
        };
        let d = conflict(&[]);
        assert_eq!(check(&d, &sync)["evidence"].get("generated"), None);
        session_step(&lv.home, &d, &sync);
        assert_check(&look(), &sync, "pass", "ok");

        let d = conflict(&["a.txt"]);
        let c = check(&d, &sync);
        assert_eq!(c["evidence"]["generated"], json!(["a.txt"]), "{c:#}");
        let note = c["next"]["note"].as_str().unwrap();
        assert!(note.starts_with("regenerate evidence.generated"), "{note}");
        session_step(&lv.home, &d, &sync);
        assert_check(&look(), &sync, "pass", "ok");
    });
}

#[test]
fn a_repo_that_does_not_follow_main_is_not_behind_it() {
    let lv = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    let sync = "\n[repo.tool.sync]\nfollow_main = false\ndeps = \"confirm\"\n";
    add_to_config(&lv, sync);
    lv.serve(|core| {
        let s = lv.new_session("T-1", "tool");
        advance_main(&lv, core, "tool", "b.txt", b"main\n");
        let d = lv.run(&["doctor", "--json"]).ok();
        let sync = format!("workspace:{s}/tool/sync");
        assert_check(&d, &sync, "pass", "not_following");
    });
}

/// A fork keeps the base it was made on, and its parent stays there too while
/// the fork can be merged into it. `sync` refuses the one and would leave the
/// fork of the other behind, so neither is told to run it.
#[test]
fn a_fork_and_its_parent_are_not_behind_main() {
    let lv = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    lv.serve(|core| {
        let look = || lv.run(&["doctor", "--json"]).ok();
        let parent = lv.new_session("T-1", "tool");
        let made = lv.run(&["snapshot", "create", "--session", "T-1"]).ok();
        let snapshot = made["snapshot"]["id"].as_str().unwrap();
        let ask = ["fork", "--snapshot", snapshot, "--ticket", "try"];
        let made = lv.run(&ask).ok();
        let fork = made["manifest"]["id"].as_str().unwrap();
        let sync = |s: &str| format!("workspace:{s}/tool/sync");
        let (ofparent, offork) = (sync(parent.as_str()), sync(fork));

        advance_main(&lv, core, "tool", "b.txt", b"main\n");
        let d = look();
        assert_check(&d, &ofparent, "pass", "held_by_forks");
        assert_eq!(check(&d, &ofparent)["evidence"]["commits"], 1);
        assert_check(&d, &offork, "pass", "not_following");

        // The daemon had begun to move the parent, and waits as well.
        let (repo, at) = (rn("tool"), SystemTime::now());
        let ws = core.store.session(&parent).unwrap().unwrap();
        let ws = &ws.manifest.repos[&repo];
        let main = lv.main("tool");
        let of = |rev| git(&main, lv.home.path(), &["rev-parse", rev]);
        let head = CommitOid::try_from(of("HEAD")).unwrap();
        let tree = TreeOid::try_from(of("HEAD^{tree}")).unwrap();
        let store = &core.store;
        let made = store.enroll_main(&parent, &repo, &ws.base, &head, &tree, None, at);
        assert!(made.unwrap());
        assert_check(&look(), &ofparent, "pass", "held_by_forks");

        lv.run(&["rm", "--session", "try"]).ok();
        let d = look();
        assert_check(&d, &ofparent, "warn", "sync_pending");
        session_step(&lv.home, &d, &ofparent);
        assert_check(&look(), &ofparent, "pass", "ok");
    });
}

/// The daemon records a fetch before it runs and when it gives one up:
/// neither failed. A fetch that worked and left no ref is a finding, but not
/// of a repo that no session has: strata fetches it for the first.
#[test]
fn an_unfinished_fetch_is_no_failure_and_a_lost_one_no_success() {
    let lv = Live::new(&["tool", "web"], &[("a.txt", b"one\n")]);
    lv.serve(|core| {
        let d = lv.run(&["doctor", "--json"]).ok();
        assert_check(&d, "repo:web/fetch", "pass", "never_fetched");
        assert_eq!(d["healthy"], true, "{d:#}");
        let new = lv.run(&["new", "--ticket", "T-1", "--repo", "tool"]).ok();
        let s = new["manifest"]["id"].as_str().unwrap().to_string();
        let look = || lv.run(&["doctor", "--repo", "tool", "--json"]).ok();
        let record = |ok, error| {
            let at = SystemTime::now();
            core.store.record_fetch(&rn("tool"), ok, error, at).unwrap();
        };
        let fetch = "repo:tool/fetch";
        assert_check(&look(), fetch, "pass", "ok");
        for unfinished in [FETCHING, SKIPPED] {
            record(false, Some(unfinished));
            assert_check(&look(), fetch, "pass", "fetch_unfinished");
        }

        // A checkout cloned again has none of strata's refs.
        record(true, None);
        let tracking = strata_gitio::remote_ref("origin", "main");
        let args = ["update-ref", "-d", tracking.as_str()];
        git(&lv.main("tool"), lv.home.path(), &args);
        let d = look();
        assert_check(&d, fetch, "warn", "no_tracking_ref");
        assert_no_command(&d, fetch);
        assert_blocked(&d, &format!("workspace:{s}/tool/sync"), fetch);
        assert_check(&d, "repo:tool/chain", "pass", "nothing_published");
    });
}

#[test]
fn a_session_left_half_made_or_half_removed_is_the_humans() {
    let lv = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    let look = || lv.run(&["doctor", "--session", "T-1", "--json"]).ok();
    let state = lv.serve(|core| {
        let s = lv.new_session("T-1", "tool");
        let state = format!("session:{s}/state");
        let set = |from, to, op: Option<&str>| {
            let scene = op.map(|op| json!({ "op": op }));
            let at = SystemTime::now();
            let set = core.store.set_lifecycle(&s, from, to, scene.as_ref(), at);
            assert!(set.unwrap(), "{from:?} to {to:?}");
        };
        use Lifecycle::{Active, Removing, Unknown};
        set(Active, Removing, None);
        let d = look();
        assert_check(&d, &state, "fail", "rm_interrupted");
        // The next start of the daemon marks it; it runs now.
        assert_step(&d, &state, "human", RESTART);
        for c in ["files", "deps", "sync", "trees"] {
            assert_blocked(&d, &format!("workspace:{s}/tool/{c}"), &state);
        }
        for (op, reason) in [
            ("remove", "rm_interrupted"),
            ("new", "create_interrupted"),
            ("fork", "create_interrupted"),
            ("other", "state_unknown"),
        ] {
            set(Removing, Unknown, Some(op));
            let d = look();
            assert_check(&d, &state, "fail", reason);
            human_step(&lv.home, &d, &state);
            set(Unknown, Removing, None);
        }
        state
    });
    // A push closes the sessions whose work it lands, like a publish.
    let _held = hold_lock(&lv.home);
    let during = |method: &str| {
        let request = json!({ "method": method, "session": null, "repo": "tool" });
        let _daemon = fake(&lv.home, json!({ "inflight": [request] }));
        look()
    };
    for method in ["rm", "publish", "publish_execute", "push", "fork"] {
        let d = during(method);
        assert_check(&d, &state, "pass", "removing");
        let ids = d["checks"].as_array().unwrap().iter();
        let mut objects = ids.map(|c| c["object"].as_str().unwrap());
        let workspace = objects.find(|o| o.starts_with("workspace:"));
        assert_eq!(workspace, None, "they go with the session");
    }
    assert_check(&during("checkpoint"), &state, "fail", "rm_interrupted");
}

#[test]
fn trees_left_by_moves_restores_and_removed_sessions_are_found() {
    let lv = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    lv.serve(|core| {
        let s = lv.new_session("T-1", "tool");
        let repo = rn("tool");
        let rec = core.store.session(&s).unwrap().unwrap();
        let ws = rec.manifest.repos[&repo].clone();
        let trees = format!("workspace:{s}/tool/trees");
        let files = format!("workspace:{s}/tool/files");
        let look = || lv.run(&["doctor", "--json"]).ok();
        assert_check(&look(), &trees, "pass", "ok");
        // A move that began long ago, with its staging directory.
        let begin = |i: u32| {
            let staging = ws.path.with_file_name(format!(".strata-tmp-move-tool-{i}"));
            fs::create_dir_all(&staging).unwrap();
            core.store
                .begin_move(&s, &repo, &ws.base, &ws.head, &staging, long_ago())
                .unwrap()
        };
        let state = |n, to| {
            let (from, at) = (MoveState::Preparing, SystemTime::now());
            let conflicts = (to == MoveState::Swapping).then_some(&[][..]);
            let set = core
                .store
                .set_move_state(&s, &repo, n, from, to, conflicts, at);
            assert!(set.unwrap());
        };

        // One that finished keeps its old tree while something is in it:
        // normal at first, stale once the daemon's sweeps left it.
        let finish = |i, at| {
            let n = begin(i);
            state(n, MoveState::Swapping);
            core.store.finish_move(&s, &repo, n, &[], at).unwrap();
            n
        };
        finish(1, SystemTime::now());
        let d = look();
        assert_check(&d, &trees, "pass", "old_tree_kept");
        assert_eq!(check(&d, &trees)["evidence"]["count"], 1);
        let stale = finish(2, long_ago());
        let d = look();
        assert_check(&d, &trees, "warn", "old_tree_kept");
        agent_step(&lv.home, &d, &trees);

        // One that was given up before it swapped.
        state(begin(3), MoveState::Abandoned);
        let d = look();
        assert_check(&d, &trees, "warn", "move_leftover");
        assert_eq!(check(&d, &trees)["evidence"]["count"], 3);
        agent_step(&lv.home, &d, &trees);

        // An old tree with something the workspace has not.
        let tree = ws.path.with_file_name(".strata-tmp-move-tool-2");
        core.store.set_old_tree(&s, &repo, stale, &tree).unwrap();
        assert_check(&look(), &trees, "warn", "old_tree_changed");

        // One that stopped in its swap is the worst of them.
        let n = begin(4);
        state(n, MoveState::Swapping);
        let d = look();
        assert_check(&d, &trees, "fail", "move_interrupted");
        assert_check(&d, &files, "pass", "ok");
        let scene = json!({ "phase": "swap" });
        core.store
            .fail_move(&s, &repo, n, &scene, SystemTime::now())
            .unwrap();
        let d = look();
        assert_check(&d, &files, "fail", "move_failed");
        assert_blocked(&d, &format!("workspace:{s}/tool/deps"), &files);
        human_step(&lv.home, &d, &files);

        let restore = ws.path.with_file_name(".strata-tmp-restore-tool");
        write(&restore, "plan.json", b"{}");
        let d = look();
        assert_check(&d, &trees, "fail", "restore_interrupted");
        assert_no_command(&d, &trees);

        fs::create_dir_all(lv.root.join("sessions/s-zzzzzzzz/tool")).unwrap();
        let d = look();
        assert_check(&d, "store/leftovers", "warn", "removed_session_dirs");
        assert_eq!(check(&d, "store/leftovers")["evidence"]["count"], 1);
    });
}

/// What stopped half way stays open until the daemon starts again. That
/// clears a move which had not replaced the workspace yet, and marks a half
/// made session for a person to discard.
#[test]
fn the_daemons_next_start_settles_what_stopped_half_way() {
    let lv = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    let look = || lv.run(&["doctor", "--json"]).ok();
    let of = |s: &SessionId, name: &str| format!("workspace:{s}/tool/{name}");
    let (moved, made) = lv.serve(|core| {
        let moved = lv.new_session("T-1", "tool");
        advance_main(&lv, core, "tool", "b.txt", b"main\n");
        stop_move(core, &moved, "recheck");
        let new = stopping(core, "new.seed_files").new(None, &[rn("tool")]);
        new.unwrap_err();
        let mut all = core.store.sessions().unwrap().into_iter();
        let made = all.find(|r| r.lifecycle == Lifecycle::Creating);
        let made = made.expect("a half made session").manifest.id;

        let d = look();
        let (trees, state) = (of(&moved, "trees"), format!("session:{made}/state"));
        assert_check(&d, &trees, "fail", "move_interrupted");
        assert_step(&d, &trees, "human", RESTART);
        assert_check(&d, &state, "fail", "create_interrupted");
        assert_step(&d, &state, "human", RESTART);
        // Until then no other move of the workspace begins.
        assert_check(&d, &of(&moved, "files"), "pass", "ok");
        assert_blocked(&d, &of(&moved, "deps"), &trees);
        assert_blocked(&d, &of(&moved, "sync"), &trees);
        let sync = lv.run(&["sync", "--session", "T-1", "--repo", "tool"]);
        assert_eq!(sync.err_code(), "Busy", "{sync:?}");
        (moved, made)
    });
    let (trees, sync) = (of(&moved, "trees"), of(&moved, "sync"));
    let state = format!("session:{made}/state");

    // A daemon that works on them gets the time.
    let held = hold_lock(&lv.home);
    let row = |kind: &str, s: &SessionId| json!({ "kind": kind, "session": s, "repo": "tool" });
    let rows = [row("move", &moved), row("session_create", &made)];
    let working = fake(&lv.home, json!({ "activity": rows }));
    let d = look();
    assert_check(&d, &trees, "pass", "moving");
    assert_check(&d, &state, "pass", "creating");
    drop(working);
    // So does a merge that has built this workspace and is at another.
    let row = |repo: &str| json!({ "kind": "move", "session": moved, "repo": repo });
    let merge = json!({ "method": "merge", "session": moved, "repo": null });
    let merging = json!({ "activity": [row("web")], "inflight": [merge] });
    let working = fake(&lv.home, merging);
    assert_check(&look(), &trees, "pass", "moving");
    drop(working);
    // A move of another workspace alone says nothing about this one.
    let working = fake(&lv.home, json!({ "activity": [row("web")] }));
    assert_check(&look(), &trees, "fail", "move_interrupted");
    drop((working, held));

    await_unlocked(&lv.home);
    lv.serve(|_| {
        let d = look();
        assert_check(&d, &trees, "pass", "ok");
        assert_check(&d, &sync, "warn", "behind_main");
        session_step(&lv.home, &d, &sync);
        assert_check(&look(), &sync, "pass", "ok");
        assert_check(&d, &state, "fail", "create_interrupted");
        human_step(&lv.home, &d, &state);
    });
}

/// `resolve` takes one of its two choices, the one that fits where the move
/// stopped, and refuses the other. Doctor names the one it takes.
#[test]
fn a_failed_move_is_resolved_by_the_choice_given() {
    let lv = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    let ends = [
        ("recheck", "abandon"),
        ("swap", "abandon"),
        ("pin", "accept"),
        ("record", "accept"),
    ];
    let sessions = lv.serve(|core| {
        let sessions = ends.map(|(phase, _)| lv.new_session(phase, "tool"));
        advance_main(&lv, core, "tool", "b.txt", b"main\n");
        for (s, (phase, _)) in sessions.iter().zip(ends) {
            if phase != "recheck" {
                stop_move(core, s, phase);
                continue;
            }
            // The move is swapping a moment before its phase says so.
            stop_move(core, s, "swap");
            let moves = core.store.move_intents(s).unwrap();
            let repo = rn("tool");
            core.store
                .set_move_phase(s, &repo, moves[0].n, phase)
                .unwrap();
        }
        sessions
    });
    await_unlocked(&lv.home);
    // The daemon's start leaves these to a person.
    lv.serve(|_| {
        for (s, (phase, choice)) in sessions.iter().zip(ends) {
            let look = || lv.run(&["doctor", "--session", s.as_str(), "--json"]).ok();
            let files = format!("workspace:{s}/tool/files");
            let d = look();
            assert_check(&d, &files, "fail", "move_failed");
            let c = check(&d, &files);
            assert_eq!(c["evidence"]["phase"], phase);
            let run = c["next"]["run"].as_str().unwrap();
            assert!(run.ends_with(&format!(" --{choice}")), "{phase}: {run}");
            // Only the swap leaves it open, and the note says how to tell.
            let note = c["next"]["note"].as_str().unwrap();
            assert_eq!(note.contains("detail.matches"), phase == "swap", "{note}");
            human_step(&lv.home, &d, &files);

            // What the command sends once a person confirmed it.
            let resolve = |choice: &str| {
                let params = json!({
                    "session": s, "repo": "tool",
                    "abandon": choice == "abandon", "accept": choice == "accept",
                });
                strata_client::call(&lv.home.socket(), "resolve_move", params, Kind::Write)
            };
            let other = ends.iter().map(|(_, c)| *c).find(|c| *c != choice);
            let refused = resolve(other.unwrap()).unwrap_err().into_error();
            assert_eq!(refused.detail.unwrap()["matches"], choice, "{phase}");
            resolve(choice).unwrap();
            assert_check(&look(), &files, "pass", "ok");
        }
    });
}

/// `add` builds a workspace beside the others and moves it into its place
/// before the store has it. What a failed one left stays with the session.
#[test]
fn what_a_failed_add_left_is_found() {
    let lv = Live::new(&["tool", "web"], &[("a.txt", b"one\n")]);
    let look = || lv.run(&["doctor", "--json"]).ok();
    let (s, left) = lv.serve(|_| {
        let new = lv.run(&["new", "--ticket", "T-1", "--repo", "tool"]).ok();
        let s = new["manifest"]["id"].as_str().unwrap().to_string();
        let left = format!("session:{s}/leftovers");
        assert_check(&look(), &left, "pass", "ok");

        let root = lv.root.join("sessions").join(&s);
        write(
            &root,
            ".strata-tmp-add-web-0a1b2c3d4e5f6071/a.txt",
            b"one\n",
        );
        let d = look();
        assert_check(&d, &left, "warn", "add_leftover");
        assert_no_command(&d, &left);
        write(&root, "web/a.txt", b"one\n");
        let d = look();
        let evidence = &check(&d, &left)["evidence"];
        assert_eq!(evidence["count"], 2, "{evidence:#}");
        let last = evidence["paths"][1].as_str().unwrap();
        assert!(last.ends_with(&format!("{s}/web")), "{last}");
        // As the note says.
        let add = lv.run(&["add", "--session", &s, "--repo", "web"]);
        assert_eq!(add.reason(), "add_leftover", "{add:?}");
        (s, left)
    });
    // An `add` that runs has these too.
    let _held = hold_lock(&lv.home);
    let adding = json!({ "kind": "session_create", "session": s, "repos": ["web"] });
    let _daemon = fake(&lv.home, json!({ "activity": [adding] }));
    assert_check(&look(), &left, "pass", "adding");
}

/// Sessions go on working while doctor looks. What only looks wrong because
/// the session moved, or went away, meanwhile is not a finding.
#[test]
fn a_session_that_changes_meanwhile_is_no_finding() {
    let lv = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    lv.serve(|core| {
        // This git waits where doctor asks for main, which is after it read
        // the sessions and before it looks at a workspace.
        let (asked, go) = (lv.sb.join("asked"), lv.sb.join("go"));
        let waits = format!(
            "#!/bin/sh\nPATH=\"${{PATH#*:}}\"\ncase \"$*\" in\n\
             *refs/strata/remotes/*) touch '{}'; while [ ! -e '{}' ]; do sleep 0.05; done ;;\n\
             esac\nexec git \"$@\"\n",
            asked.display(),
            go.display()
        );
        let bin = lv.sb.join("waits");
        write(&bin, "git", waits.as_bytes());
        fs::set_permissions(bin.join("git"), fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let look_while = |change: &dyn Fn()| {
            for f in [&asked, &go] {
                let _ = fs::remove_file(f);
            }
            let args = ["doctor", "--timeout", "0", "--json"];
            let mut doctor = lv.home.cmd(&args);
            doctor.env("PATH", &path);
            doctor.stdout(std::process::Stdio::piped());
            doctor.stderr(std::process::Stdio::piped());
            let doctor = doctor.spawn().unwrap();
            let started = Instant::now();
            while !asked.exists() && started.elapsed() < Duration::from_secs(60) {
                std::thread::sleep(Duration::from_millis(20));
            }
            change();
            write(&lv.sb, "go", b"");
            let d = Run::from(doctor.wait_with_output().unwrap())
                .with_args(&args)
                .ok();
            assert!(asked.exists(), "it waited: {d:#}");
            d
        };

        let s = lv.new_session("T-1", "tool");
        let sync = ["sync", "--session", s.as_str(), "--repo", "tool"];
        let d = look_while(&|| {
            advance_main(&lv, core, "tool", "b.txt", b"main\n");
            lv.run(&sync).ok();
        });
        assert_check(&d, &format!("workspace:{s}/tool/sync"), "pass", "ok");
        assert_eq!(d["healthy"], true, "{d:#}");

        let d = look_while(&|| {
            lv.run(&["rm", "--session", s.as_str()]).ok();
        });
        assert_eq!(find(&d, &format!("workspace:{s}/tool/files")), None);
        assert_eq!(d["healthy"], true, "{d:#}");
    });
}

#[test]
fn a_missing_checkout_blocks_its_own_repo_and_no_other() {
    let lv = Live::new(&["tool", "web"], &[("a.txt", b"one\n")]);
    lv.serve(|_| {
        let s = lv.new_session("T-1", "tool,web");
        fs::rename(lv.main("tool"), lv.sb.join("elsewhere")).unwrap();
        let d = lv.run(&["doctor", "--json"]).ok();
        assert_status(&d, "repo:tool/checkout", "fail");
        assert_no_command(&d, "repo:tool/checkout");
        assert_blocked(&d, "repo:tool/chain", "repo:tool/checkout");
        for c in ["files", "deps", "sync"] {
            let tool = format!("workspace:{s}/tool/{c}");
            assert_blocked(&d, &tool, "repo:tool/checkout");
            assert_status(&d, &format!("workspace:{s}/web/{c}"), "pass");
        }
        assert_status(&d, &format!("workspace:{s}/tool/trees"), "pass");

        fs::remove_dir_all(lv.ws(&s, "web")).unwrap();
        let d = lv.run(&["doctor"]).ok();
        let files = format!("workspace:{s}/web/files");
        assert_check(&d, &files, "fail", "workspace_missing");
    });
}
