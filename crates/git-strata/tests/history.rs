//! `git-strata history list|show|diff|export` end to end (cli.md "Session
//! history").

mod support;

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use support::live::{Live, write};
use support::{FakeDaemon, git};

fn live() -> Live {
    Live::new(&["tool"], &[("a.txt", b"one\n"), ("docs/up.md", b"old\n")])
}

fn checkpoint(lv: &Live, ws: &Path, message: &str) -> String {
    let made = lv.run_in(ws, &["checkpoint", "-m", message]).ok();
    made["checkpoints"][0]["id"].to_string()
}

fn stop(lv: &Live) {
    let _ = fs::remove_file(lv.home.socket());
}

fn ids(page: &Value) -> Vec<u64> {
    let rows = page["checkpoints"].as_array().unwrap();
    rows.iter().map(|c| c["id"].as_u64().unwrap()).collect()
}

fn paths(rows: &Value) -> Vec<&str> {
    rows.as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect()
}

#[test]
fn the_answers_are_the_same_with_and_without_a_daemon() {
    let lv = live();
    let asks = |first: &str, last: &str| -> Vec<Vec<String>> {
        [
            "history list".to_owned(),
            "history list --session T-1 --repo tool --reason manual --path b.txt --limit 1".into(),
            format!("history show {last} --limit 1"),
            format!("history diff {first} {last}"),
            format!("history diff {last} --base --path docs/ --path a.txt"),
            format!("history diff {first} {last} --max-files 1 --max-text-bytes 0"),
        ]
        .iter()
        .map(|a| a.split(' ').map(str::to_owned).collect())
        .collect()
    };
    let run = |ws: &Path, args: &[String]| {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        lv.run_in(ws, &args).ok()
    };
    let (ws, first, last, with) = lv.serve(|_| {
        let s = lv.new_session("T-1", "tool");
        let ws = lv.ws(&s, "tool");
        write(&ws, "b.txt", b"beta\n");
        let first = checkpoint(&lv, &ws, "first");
        write(&lv.main("tool"), "docs/up.md", b"new\n");
        git(
            &lv.main("tool"),
            lv.home.path(),
            &["commit", "-qam", "upstream"],
        );
        git(
            &lv.main("tool"),
            lv.home.path(),
            &["push", "-q", "origin", "main"],
        );
        let moved = lv.run(&["sync", "--session", "T-1"]).ok();
        assert_eq!(moved["repos"]["tool"]["result"], "moved", "{moved}");
        write(&ws, "a.txt", b"two\n");
        let last = checkpoint(&lv, &ws, "last");
        lv.requests.lock().unwrap().clear();
        let with: Vec<Value> = asks(&first, &last).iter().map(|a| run(&ws, a)).collect();
        let asked = lv.requests.lock().unwrap().clone();
        for method in ["history_list", "history_show", "history_diff"] {
            assert!(asked.iter().any(|m| m == method), "{method}: {asked:?}");
        }
        (ws, first, last, with)
    });
    stop(&lv);
    for (args, with) in asks(&first, &last).iter().zip(&with) {
        assert_eq!(&run(&ws, args), with, "{args:?}");
    }

    let [all, filtered, shown, across, own, cut] = &with[..] else {
        panic!("{with:?}")
    };
    assert_eq!(all["session"]["state"], "open");
    assert_eq!(
        (
            ids(all)[0].to_string(),
            ids(all).last().unwrap().to_string()
        ),
        (last, first)
    );
    assert_eq!(ids(filtered), ids(all)[..1]);
    assert_eq!(paths(&shown["changes"]), ["a.txt"]);
    // Main's change is between the two versions, not in the last one's own.
    assert_eq!(
        (&across["same_base"], paths(&across["files"])),
        (&json!(false), vec!["a.txt", "docs/up.md"])
    );
    assert_eq!(
        across["files"][1]["content"]["hunks"][0]["text"],
        "-old\n+new\n"
    );
    assert_eq!(paths(&own["files"]), ["a.txt"]);
    assert_eq!(
        (&cut["truncated"], &cut["totals"]["files"]),
        (&json!(true), &json!(2))
    );

    // The daemon's cursor goes on in the store read directly.
    let cursor = shown["next_cursor"].as_str().unwrap();
    let rest = lv
        .run_in(
            &ws,
            &[
                "history",
                "show",
                &ids(all)[0].to_string(),
                "--cursor",
                cursor,
            ],
        )
        .ok();
    assert_eq!(
        (paths(&rest["changes"]), &rest["next_cursor"]),
        (vec!["b.txt"], &Value::Null)
    );
}

#[test]
fn a_closed_session_is_read_by_its_exact_id_alone() {
    let lv = live();
    let id = lv.serve(|_| {
        let s = lv.new_session("T-1", "tool");
        let ws = lv.ws(&s, "tool");
        write(&ws, "b.txt", b"beta\n");
        let cp = checkpoint(&lv, &ws, "keep this");
        fs::remove_file(ws.join("b.txt")).unwrap();
        let s = s.as_str();
        lv.run(&["rm", "--session", s]).ok();

        let closed = lv.run(&["history", "list", "--session", s]).ok();
        assert_eq!(
            (&closed["session"]["state"], &closed["session"]["ticket"]),
            (&json!("closed"), &json!("T-1"))
        );
        assert_eq!(closed["session"]["retention"]["days"], 30);
        assert!(ids(&closed).contains(&cp.parse().unwrap()), "{closed}");
        let by_ticket = lv.run(&["history", "list", "--session", "T-1"]);
        assert_eq!(by_ticket.err_code(), "NoSuchSession");
        assert!(
            by_ticket.stdout.contains("exact id"),
            "{}",
            by_ticket.stdout
        );
        for args in [
            vec!["status", "--session", s],
            vec!["files", "--session", s],
            vec!["diff", "--session", s],
            vec!["restore", &cp, "--session", s],
            vec!["checkpoint", "-m", "again", "--session", s],
        ] {
            assert_eq!(lv.run(&args).err_code(), "NoSuchSession", "{args:?}");
        }

        lv.run(&["archive", "run", "--retention-secs", "0", "--no-compact"])
            .ok();
        let archived = lv.run(&["history", "list", "--session", s]).ok();
        assert_eq!(archived["session"]["state"], "archived");
        assert_eq!(archived["checkpoints"], closed["checkpoints"]);
        let out = lv.sb.join("recovered");
        let done = lv.run(&[
            "history",
            "export",
            &cp,
            "--session",
            s,
            "--path",
            "b.txt",
            "--to",
            out.to_str().unwrap(),
        ]);
        assert_eq!(done.ok()["session"]["state"], "archived");
        assert_eq!(fs::read(out.join("b.txt")).unwrap(), b"beta\n");
        assert_eq!(
            lv.run(&["ls"]).ok()["sessions"],
            json!([]),
            "nothing came back"
        );
        s.to_owned()
    });
    stop(&lv);
    let local = lv.run(&["history", "list", "--session", &id]).ok();
    assert_eq!(local["session"]["state"], "archived");
    let never = lv.run(&["history", "list", "--session", "s-zzzzzzzz"]);
    assert_eq!(
        (never.err_code(), never.reason()),
        ("NoSuchSession".into(), "no_history".into())
    );
    assert!(never.stdout.contains("30 days"), "{}", never.stdout);
}

#[test]
fn an_older_daemon_is_named_and_export_asks_none() {
    let lv = live();
    let (ws, cp) = lv.serve(|_| {
        let ws = lv.ws(&lv.new_session("T-1", "tool"), "tool");
        write(&ws, "b.txt", b"beta\n");
        let cp = checkpoint(&lv, &ws, "m");
        (ws, cp)
    });
    stop(&lv);
    let daemon = FakeDaemon::start(
        &lv.home.socket(),
        |q| json!({ "id": q["id"], "ok": true, "data": { "features": ["store.archive"] } }),
    );
    for args in [
        vec!["history", "list"],
        vec!["history", "show", &cp],
        vec!["history", "diff", &cp, "--base"],
    ] {
        let r = lv.run_in(&ws, &args);
        assert_eq!(
            (r.err_code().as_str(), r.reason().as_str()),
            ("Unsupported", "daemon_too_old"),
            "{args:?}"
        );
    }
    assert!(
        daemon.operations().is_empty(),
        "nothing it does not know was sent"
    );
    let asked = daemon.requests().len();
    let out = lv.sb.join("out");
    lv.run_in(
        &ws,
        &[
            "history",
            "export",
            &cp,
            "--path",
            "b.txt",
            "--to",
            out.to_str().unwrap(),
        ],
    )
    .ok();
    assert_eq!(fs::read(out.join("b.txt")).unwrap(), b"beta\n");
    assert_eq!(daemon.requests().len(), asked);
}

#[test]
fn export_creates_one_new_directory_and_nothing_else() {
    let lv = live();
    let (ws, cp) = lv.serve(|_| {
        let ws = lv.ws(&lv.new_session("T-1", "tool"), "tool");
        write(&ws, "b.txt", b"beta\n");
        let cp = checkpoint(&lv, &ws, "m");
        (ws, cp)
    });
    stop(&lv);
    write(&ws, "b.txt", b"later work\n");
    let outside = lv.sb.join("elsewhere");
    fs::create_dir(&outside).unwrap();
    let id = lv.run_in(&ws, &["status"]).ok()["manifest"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let export = |dir: &Path, to: &str, path: &str| {
        lv.run_in(
            dir,
            &[
                "history",
                "export",
                &cp,
                "--session",
                &id,
                "--path",
                path,
                "--to",
                to,
            ],
        )
    };

    // A relative directory is taken from where the command runs.
    let done = export(&outside, "copy", "docs/").ok();
    assert_eq!(done["target"], json!(outside.join("copy")));
    assert_eq!(
        (&done["files"], &done["symlinks"], &done["bytes"]),
        (&json!(1), &json!(0), &json!(4))
    );
    assert_eq!(fs::read(outside.join("copy/docs/up.md")).unwrap(), b"old\n");

    let refused = |to: PathBuf, path: &str, code: &str, reason: &str| {
        let r = export(&outside, to.to_str().unwrap(), path);
        assert_eq!(
            (r.err_code().as_str(), r.reason().as_str()),
            (code, reason),
            "{}",
            to.display()
        );
    };
    refused(outside.join("copy"), "b.txt", "Exists", "target_exists");
    for inside in [
        ws.join("x"),
        lv.main("tool").join("x"),
        lv.root.join("x"),
        lv.home.config_dir().join("x"),
    ] {
        refused(inside.clone(), "b.txt", "InvalidInput", "target_protected");
        assert!(!inside.exists());
    }
    refused(
        outside.join("new"),
        "nowhere.txt",
        "NoSuchPath",
        "not_in_version",
    );
    refused(outside.join("new"), "../a.txt", "InvalidInput", "path");
    let left: Vec<_> = fs::read_dir(&outside)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, ["copy"]);
    assert_eq!(
        fs::read(ws.join("b.txt")).unwrap(),
        b"later work\n",
        "the workspace is as it was"
    );
}

#[test]
fn a_bad_command_line_is_refused_before_anything_is_asked() {
    let lv = live();
    for args in [
        "history diff 1",
        "history diff 1 2 --base",
        "history list --reason rebase",
        "history export 1 --to /tmp/x",
        "history export 1 --path a.txt",
    ] {
        let r = lv.run(&args.split(' ').collect::<Vec<_>>());
        assert_eq!(
            (r.err_code().as_str(), r.reason().as_str()),
            ("InvalidInput", "args"),
            "{args}"
        );
    }
    let r = lv.run(&["history"]);
    assert_eq!(r.reason(), "unknown_command");
    let detail = r.env()["error"]["detail"].clone();
    assert_eq!(
        (&detail["group"], &detail["commands"]),
        (
            &json!("history"),
            &json!(["diff", "export", "list", "show"])
        )
    );

    lv.serve(|_| {
        let s = lv.new_session("T-1", "tool");
        lv.requests.lock().unwrap().clear();
        for (args, reason) in [
            ("show one", "id"),
            ("list --path /a", "path"),
            ("list --repo a/b", "repo_name"),
        ] {
            let args = format!("history {args} --session {s}");
            let r = lv.run(&args.split(' ').collect::<Vec<_>>());
            assert_eq!(
                (r.err_code().as_str(), r.reason().as_str()),
                ("InvalidInput", reason),
                "{args}"
            );
        }
        assert!(lv.requests.lock().unwrap().is_empty());
        let r = lv.run(&["history", "list", "--session", s.as_str(), "--limit", "501"]);
        assert_eq!(
            (r.err_code().as_str(), r.reason().as_str()),
            ("InvalidInput", "limit")
        );
        assert_eq!(r.env()["error"]["detail"]["max"], 500);
    });
}
