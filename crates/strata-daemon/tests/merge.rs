//! Merging a fork through the daemon (daemon.md, "Merging a fork"). What a
//! merge makes of the files is tested in strata-overlay and strata-session;
//! here it is the reply, the guard of the caller's directory, the queues, and
//! what the next daemon finds after one that was stopped in the middle.

mod support;

use std::fs;

use serde_json::{Value, json};
use strata_daemon::handlers::Server;
use strata_daemon::startup::Core;
use strata_session::SessionSeam;
use strata_types::SessionId;
use support::close;
use support::snap::*;
use support::*;

const START: &str = "one\ntwo\nthree\nfour\nfive\nsix\nseven\n";

/// A session that tracks `repos` and has an unpublished edit in each, and a
/// fork of it.
struct Pair {
    parent: SessionId,
    fork: SessionId,
}

impl Pair {
    fn new(core: &Core, server: &Server<'_, '_>, repos: &[&str]) -> Pair {
        let parent = close::new_in(server, repos);
        for repo in repos {
            write(core, &parent, repo, START);
        }
        let snap = create(server, &parent);
        let made = ok(call(server, "fork", one(&snap)));
        let fork = serde_json::from_value(made["manifest"]["id"].clone()).unwrap();
        Pair { parent, fork }
    }

    fn ask(&self, dry_run: bool) -> Value {
        json!({ "from": self.fork, "into": self.parent, "dry_run": dry_run })
    }

    fn merge(&self, server: &Server<'_, '_>) -> Value {
        call(server, "merge", self.ask(false))
    }

    fn command(&self) -> String {
        format!(
            "git-strata merge --from {} --into {}",
            self.fork, self.parent
        )
    }
}

fn put(core: &Core, id: &SessionId, repo: &str, path: &str, text: &str) {
    fs::write(ws(core, id, repo).join(path), text).unwrap();
}

fn read(core: &Core, id: &SessionId, repo: &str, path: &str) -> String {
    fs::read_to_string(ws(core, id, repo).join(path)).unwrap()
}

fn status(server: &Server<'_, '_>, id: &SessionId) -> Value {
    let ask = json!({ "session": id, "cwd": null, "all": false });
    ok(call(server, "status", ask))["sessions"][0]["status"].clone()
}

/// The `kind` of every warning.
fn kinds(report: &Value) -> Vec<&str> {
    let all = report["warnings"].as_array().unwrap().iter();
    all.map(|w| w["kind"].as_str().unwrap()).collect()
}

#[test]
fn a_dry_run_tells_what_the_merge_then_does() {
    let fx = Dfx::with(&["tool", "front"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let pair = Pair::new(&core, server, &["tool"]);
        let (parent, fork) = (&pair.parent, &pair.fork);
        write(&core, fork, "tool", &START.replace("two", "TWO"));
        put(&core, fork, "tool", "new.txt", "from the fork\n");
        write(&core, parent, "tool", &START.replace("six", "SIX"));
        put(&core, parent, "tool", "own.txt", "of the parent\n");
        // The daemon's Trackers have seen both workspaces.
        let saved = |id: &SessionId| {
            let ask = json!({ "session": id, "repo": "tool", "paths": [], "reason": { "kind": "Manual", "message": "work" } });
            ok(call(server, "checkpoint", ask))["checkpoint"].clone()
        };
        let (ours, theirs) = (saved(parent), saved(fork));
        let rows = |id: &SessionId| core.store.checkpoints(id, None).unwrap().len();
        let had = (rows(parent), rows(fork));

        let plan = ok(call(server, "merge", pair.ask(true)));
        assert_eq!(
            (&plan["dry_run"], &plan["clean"]),
            (&json!(true), &json!(true))
        );
        let files = json!([
            { "path": "new.txt", "change": "added" },
            { "path": "src/index.ts", "change": "modified" },
        ]);
        assert_eq!(plan["repos"]["tool"]["files"], files);
        assert_eq!(plan["repos"]["tool"]["merged"], json!(["src/index.ts"]));
        assert_eq!(plan["repos"].as_object().unwrap().len(), 1, "tracked repos");
        assert_eq!(plan["next"], pair.command());
        assert_eq!((plan.get("merge"), plan.get("snapshot")), (None, None));
        assert_eq!((rows(parent), rows(fork)), had);
        assert!(!ws(&core, parent, "tool").join("new.txt").exists());

        let done = ok(pair.merge(server));
        assert_eq!(
            (&done["dry_run"], &done["clean"]),
            (&json!(false), &json!(true))
        );
        let row = &done["repos"]["tool"];
        assert_eq!(row["files"], files);
        assert_eq!(
            (&row["before"], &row["fork_to"]),
            (&ours["id"], &theirs["id"])
        );
        assert_eq!(done["warnings"], json!([]), "{done:#}");
        let both = START.replace("two", "TWO").replace("six", "SIX");
        assert_eq!(read(&core, parent, "tool", "src/index.ts"), both);
        assert_eq!(read(&core, parent, "tool", "new.txt"), "from the fork\n");
        assert_eq!(read(&core, parent, "tool", "own.txt"), "of the parent\n");
        let kept = ok(call(server, "snapshot_list", json!({ "session": parent })));
        let kept = kept["snapshots"].as_array().unwrap().iter();
        assert!(
            kept.clone().any(|s| s["id"] == done["snapshot"]),
            "{kept:?}"
        );

        // The merge recorded this state with a message of strata's own, which
        // no commit quotes. What the agent says of it is recorded beside that.
        let noted = saved(parent);
        assert_ne!(noted["id"], row["after"]);
        assert_eq!(noted["reason"]["message"], "work");
        assert_eq!(saved(parent)["id"], noted["id"], "nothing new was said");

        // The Tracker of the workspace that is gone does not answer for this one.
        put(&core, parent, "tool", "own.txt", "of the parent, later\n");
        let later = saved(parent);
        let entries = later["entries"].as_array().unwrap().iter();
        let paths: Vec<&str> = entries.map(|e| e["path"].as_str().unwrap()).collect();
        assert_eq!(paths, ["new.txt", "own.txt", "src/index.ts"]);

        // All of it is there, so the same merge again has nothing to do.
        let again = ok(pair.merge(server));
        assert_eq!(again["repos"]["tool"]["files"], json!([]));
        let next = again["next"].as_str().unwrap();
        assert!(next.starts_with("nothing to do"), "{next}");
    });
}

#[test]
fn a_conflict_is_a_refusal_that_carries_the_report() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let pair = Pair::new(&core, server, &["tool"]);
        write(
            &core,
            &pair.fork,
            "tool",
            &START.replace("two", "of the fork"),
        );
        write(
            &core,
            &pair.parent,
            "tool",
            &START.replace("two", "of the parent"),
        );
        put(&core, &pair.fork, "tool", "new.txt", "from the fork\n");

        let plan = ok(call(server, "merge", pair.ask(true)));
        assert_eq!(plan["clean"], false);
        let no = pair.merge(server);
        assert_eq!(refused(&no), ("Conflict", "merge_conflicts"));
        let detail = &no["error"]["detail"];
        let conflicts = &detail["repos"]["tool"]["conflicts"];
        assert_eq!(conflicts, &plan["repos"]["tool"]["conflicts"]);
        assert_eq!(conflicts.as_array().unwrap().len(), 1);
        let (path, kind) = (&conflicts[0]["path"], &conflicts[0]["kind"]);
        assert_eq!((path, kind), (&json!("src/index.ts"), &json!("text")));
        let hunk = &conflicts[0]["hunks"][0];
        assert_eq!(hunk["base"], "two\n");
        assert_eq!(hunk["ours"], "of the parent\n");
        assert_eq!(hunk["theirs"], "of the fork\n");
        assert_eq!(detail["fix"], plan["next"]);
        assert_eq!(detail.get("next"), None);

        let parent = ws(&core, &pair.parent, "tool");
        assert!(!parent.join("new.txt").exists(), "nothing was merged");
        assert_eq!(status(server, &pair.parent).get("half_merged"), None);
    });
}

/// The CLI sends where it was called from. A shell in a workspace that is
/// replaced would go on in the old one.
#[test]
fn the_caller_must_not_stand_in_what_is_replaced() {
    let fx = Dfx::with(&["tool", "front"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let pair = Pair::new(&core, server, &["tool", "front"]);
        put(&core, &pair.fork, "tool", "new.txt", "from the fork\n");
        let from = |cwd: &std::path::Path, more: Value| {
            let mut ask = pair.ask(false);
            ask["cwd"] = json!(cwd);
            for (key, value) in more.as_object().unwrap() {
                ask[key] = value.clone();
            }
            call(server, "merge", ask)
        };
        // Also in one that this merge happens not to change.
        for repo in ["tool", "front"] {
            let no = from(&ws(&core, &pair.parent, repo).join("src"), json!({}));
            assert_eq!(refused(&no), ("OpenFiles", "caller_cwd"), "{no:#}");
            let fix = format!("cd ~ && {}", pair.command());
            assert_eq!(no["error"]["detail"]["fix"], fix);
        }
        let inside = ws(&core, &pair.parent, "tool");
        ok(from(&inside, json!({ "dry_run": true })));
        assert!(!inside.join("new.txt").exists());
        ok(from(&inside, json!({ "allow_cwd": true })));
        assert!(inside.join("new.txt").exists());

        put(&core, &pair.fork, "tool", "more.txt", "from the fork\n");
        ok(from(&ws(&core, &pair.fork, "tool"), json!({})));
        assert!(inside.join("more.txt").exists());
    });
}

#[test]
fn warnings_name_what_a_reader_has_to_do_something_about() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let pair = Pair::new(&core, server, &["tool"]);
        put(&core, &pair.fork, "tool", "bun.lock", "lock v2\n");
        let socket = ws(&core, &pair.fork, "tool").join("run.sock");
        let _socket = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        // The fork's rules hide a file of the parent.
        let ignore = ".DS_Store\nnode_modules/\n.cache/\n*.log\n";
        put(&core, &pair.fork, "tool", ".gitignore", ignore);
        put(&core, &pair.parent, "tool", "own.log", "of the parent\n");

        let done = ok(pair.merge(server));
        assert_eq!(
            kinds(&done),
            ["uncaptured", "install_inputs", "now_ignored"],
            "{done:#}"
        );
        let said = |at: usize| done["warnings"][at]["message"].as_str().unwrap();
        assert!(said(0).starts_with("tool: the merge leaves out sockets"));
        assert!(said(1).ends_with("bun.lock"), "{}", said(1));
        assert!(said(2).ends_with("own.log"), "{}", said(2));
        assert_eq!(done["repos"]["tool"]["install_inputs"], json!(["bun.lock"]));
        assert_eq!(
            read(&core, &pair.parent, "tool", "own.log"),
            "of the parent\n"
        );
    });
}

/// A reply stays readable: a list has at most 200 rows, and says how many more
/// there are. The regions in conflict have 256 KiB for all files together, and
/// what does not fit leaves the shorter ones after it in.
#[test]
fn long_lists_and_regions_are_cut() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let parent = close::new_in(server, &["tool"]);
        // Thirty regions, each as long as a reply shows of one.
        let long = |word: &str| {
            let region = format!("{word}\n").repeat(1000);
            let each = (0..30).map(|n| format!("{region}between {n}\nand {n}\n"));
            each.collect::<String>()
        };
        put(&core, &parent, "tool", "long.txt", &long("start"));
        put(&core, &parent, "tool", "short.txt", "start\n");
        let snap = create(server, &parent);
        let made = ok(call(server, "fork", one(&snap)));
        let fork = serde_json::from_value(made["manifest"]["id"].clone()).unwrap();
        let pair = Pair { parent, fork };
        for (id, word) in [(&pair.parent, "ours"), (&pair.fork, "theirs")] {
            put(&core, id, "tool", "long.txt", &long(word));
            put(&core, id, "tool", "short.txt", &format!("{word}\n"));
        }
        for n in 0..205 {
            put(&core, &pair.fork, "tool", &format!("n{n:03}.txt"), "new\n");
        }
        let plan = ok(call(server, "merge", pair.ask(true)));
        let row = &plan["repos"]["tool"];
        assert_eq!(row["files"].as_array().unwrap().len(), 200);
        assert_eq!(row["omitted"], json!({ "files": 5 }));
        let [long, short] = row["conflicts"].as_array().unwrap().as_slice() else {
            panic!("{:#}", row["conflicts"]);
        };
        assert_eq!(long["path"], "long.txt");
        // 21 times three sides of 4 KiB.
        assert_eq!(long["hunks"].as_array().unwrap().len(), 21);
        assert_eq!(long["omitted"], json!({ "hunks": 9 }));
        assert_eq!(short["hunks"][0]["theirs"], "theirs\n");
        assert_eq!(short.get("omitted"), None);
    });
}

/// Nothing else gets to work in either session while they are merged.
#[test]
fn a_merge_keeps_both_sessions_to_itself() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |d, trackers, server| {
        let pair = Pair::new(&core, server, &["tool"]);
        put(&core, &pair.fork, "tool", "new.txt", "from the fork\n");
        let phase = "merge.build".into();
        d.sessions.arm(SessionSeam::PauseAt { phase });
        std::thread::scope(|s| {
            let _go_on = Unpause(d);
            let merge = s.spawn(|| pair.merge(&Server::new(d, trackers)));
            assert!(d.sessions.wait_paused_timeout(LONG));
            for id in [&pair.parent, &pair.fork] {
                let ask = json!({ "session": id, "repo": "tool", "paths": [], "reason": { "kind": "Manual", "message": "work" } });
                let no = call(server, "checkpoint", ask);
                assert_eq!(refused(&no), ("Busy", "lock_wait"), "{id}: {no:#}");
            }
            d.sessions.release();
            ok(merge.join().unwrap());
        });
        assert!(ws(&core, &pair.parent, "tool").join("new.txt").exists());
    });
}

/// Up to its first swap a merge has changed nothing. So it waits for a repo
/// that something else writes to as long as any request, and gives up.
#[test]
fn a_busy_repo_ends_a_merge_that_has_changed_nothing() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |d, trackers, server| {
        let pair = Pair::new(&core, server, &["tool"]);
        put(&core, &pair.fork, "tool", "new.txt", "from the fork\n");
        let phase = "merge.verify".into();
        d.sessions.arm(SessionSeam::PauseAt { phase });
        let no = std::thread::scope(|s| {
            let _go_on = Unpause(d);
            let merge = s.spawn(|| pair.merge(&Server::new(d, trackers)));
            assert!(d.sessions.wait_paused_timeout(LONG));
            let busy = holding(s, |hold| core.locks.with_repo(&repo_name("tool"), hold));
            d.sessions.release();
            let no = merge.join().unwrap();
            drop(busy);
            no
        });
        assert_eq!(refused(&no), ("Busy", "lock_wait"), "{no:#}");
        assert_eq!(no["error"]["detail"].get("merge"), None, "{no:#}");
        let tool = ws(&core, &pair.parent, "tool");
        assert!(!tool.join("new.txt").exists());
        let beside = fs::read_dir(tool.parent().unwrap()).unwrap();
        let beside: Vec<_> = beside.map(|e| e.unwrap().file_name()).collect();
        assert_eq!(beside, ["tool"], "what was built is gone");
        ok(pair.merge(server));
        assert!(tool.join("new.txt").exists());
    });
}

/// With one workspace replaced, the others are worth a longer wait than half a
/// merge is.
#[test]
fn a_busy_repo_does_not_end_a_merge_halfway() {
    let fx = Dfx::with(&["tool", "front"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |d, trackers, server| {
        let pair = Pair::new(&core, server, &["tool", "front"]);
        for repo in ["tool", "front"] {
            put(&core, &pair.fork, repo, "new.txt", "from the fork\n");
        }
        let new = |repo: &str| ws(&core, &pair.parent, repo).join("new.txt").exists();
        let phase = "merge.swap@front".into();
        d.sessions.arm(SessionSeam::PauseAt { phase });
        std::thread::scope(|s| {
            let _go_on = Unpause(d);
            let merge = s.spawn(|| pair.merge(&Server::new(d, trackers)));
            assert!(d.sessions.wait_paused_timeout(LONG));
            let busy = holding(s, |hold| core.locks.with_repo(&repo_name("tool"), hold));
            d.sessions.release();
            until("the first repo was not merged", || new("front"));
            std::thread::sleep(fx.lock_wait * 4);
            let waits = !merge.is_finished();
            drop(busy);
            ok(merge.join().unwrap());
            assert!(waits, "it did not wait for the lock");
        });
        assert_eq!((new("front"), new("tool")), (true, true));
        assert_eq!(status(server, &pair.parent).get("half_merged"), None);
    });
}

/// The daemon is stopped between two repos. The next one says so, and the same
/// merge does the rest and no more.
#[test]
fn a_merge_that_was_cut_off_is_finished_by_the_same_merge() {
    let fx = Dfx::with(&["tool", "front"]);
    let core = fx.prepare().unwrap();
    let mut pair = None;
    with_server(&core, |d, _, server| {
        let two = Pair::new(&core, server, &["tool", "front"]);
        for repo in ["tool", "front"] {
            put(&core, &two.fork, repo, "new.txt", "from the fork\n");
        }
        let phase = "merge.swap@tool".into();
        d.sessions.arm(SessionSeam::StopAt { phase });
        let no = two.merge(server);
        assert_eq!(no["ok"], false, "{no:#}");
        pair = Some(two);
    });
    let pair = pair.unwrap();
    core.close().unwrap();

    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let new = |repo: &str| ws(&core, &pair.parent, repo).join("new.txt").exists();
        assert_eq!((new("front"), new("tool")), (true, false));
        let half = status(server, &pair.parent)["half_merged"].clone();
        assert_eq!(half["from"], json!(pair.fork));
        assert_eq!(half["merged"], json!(["front"]));
        assert_eq!(half["not_merged"], json!(["tool"]));
        assert_eq!(half["fix"], pair.command());

        // What the parent does with the merged part is its own.
        put(&core, &pair.parent, "front", "new.txt", "changed since\n");
        let done = ok(pair.merge(server));
        let files = |repo: &str| done["repos"][repo]["files"].as_array().unwrap().len();
        assert_eq!((files("front"), files("tool")), (0, 1), "{done:#}");
        assert_eq!((new("front"), new("tool")), (true, true));
        let kept = read(&core, &pair.parent, "front", "new.txt");
        assert_eq!(kept, "changed since\n");
        assert_eq!(status(server, &pair.parent).get("half_merged"), None);
    });
}

#[test]
fn a_merge_that_cannot_work_is_refused() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let pair = Pair::new(&core, server, &["tool"]);
        let other = close::new_in(server, &["tool"]);
        let ask = |from: &SessionId, into: &SessionId| {
            call(server, "merge", json!({ "from": from, "into": into }))
        };
        let no = ask(&other, &pair.parent);
        assert_eq!(refused(&no), ("InvalidInput", "not_a_fork"));
        let no = ask(&pair.fork, &other);
        assert_eq!(refused(&no), ("InvalidInput", "not_the_parent"));
        assert_eq!(no["error"]["detail"]["parent"], json!(pair.parent));

        let gone = json!({ "session": pair.parent, "discard": false });
        // The parent's work is in no commit, so a human would have to agree.
        assert_eq!(refused(&call(server, "rm", gone.clone())).0, "Dirty");
        fx.sb.git(
            &ws(&core, &pair.parent, "tool"),
            &["checkout", "-q", "--", "."],
        );
        ok(call(server, "rm", gone));
        assert_eq!(refused(&pair.merge(server)).0, "NoSuchSession");

        core.locks.shutdown();
        let no = pair.merge(server);
        assert_eq!(refused(&no), ("ReadOnly", "shutting_down"));
    });
}

/// From one parent to its forks and back: what the fork did is published by
/// the parent, which is closed then, and the other fork stays.
#[test]
fn the_parent_publishes_what_was_merged() {
    let fx = close::opted_in(&["tool"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let pair = Pair::new(&core, server, &["tool"]);
        let snap = create(server, &pair.parent);
        let other = ok(call(server, "fork", one(&snap)))["manifest"]["id"].clone();
        put(&core, &pair.fork, "tool", "new.txt", "from the fork\n");
        ok(pair.merge(server));
        let paths = ["src/index.ts", "new.txt"];
        let out = ok(close::publish(server, &core, &pair.parent, "tool", &paths));
        let commit = out["published"][0]["commit"].as_str().unwrap();
        let shown = |path: &str| {
            fx.sb
                .git(&fx.main("tool"), &["show", &format!("{commit}:{path}")])
        };
        assert_eq!(shown("new.txt"), "from the fork");
        assert_eq!(shown("src/index.ts"), START.trim_end());
        let message = fx
            .sb
            .git(&fx.main("tool"), &["log", "-1", "--format=%B", commit]);
        assert!(!message.contains(pair.fork.as_str()), "{message}");
        assert_eq!(out["closed"], true, "{out:#}");
        let other: SessionId = serde_json::from_value(other).unwrap();
        for fork in [&pair.fork, &other] {
            assert_eq!(status(server, fork)["state"], "Active");
        }
    });
}
