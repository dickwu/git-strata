//! `history_list`, `history_show` and `history_diff` (daemon.md "Session
//! history"), on sessions made, moved, removed and archived over RPC.

mod support;

use std::collections::BTreeSet;
use std::fs;
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use strata_daemon::STORE_GC_KEEP;
use strata_daemon::handlers::{Server, Trackers};
use strata_daemon::history::{
    self, LIST_LIMIT, MAX_FILE_BYTES, MAX_FILES, MAX_TEXT_BYTES, SHOW_LIMIT,
};
use strata_daemon::rpc::parse_request;
use strata_daemon::startup::{Core, Daemon};
use strata_overlay::ExportRequest;
use strata_store::Lifecycle;
use strata_types::{CheckpointId, RepoPath, SessionId, serde_rfc3339};
use support::*;

fn call(server: &Server<'_, '_>, method: &str, params: Value) -> Value {
    let line = json!({ "id": 1, "method": method, "params": params }).to_string();
    server.handle(parse_request(line.as_bytes()).unwrap()).0
}

fn data(reply: Value) -> Value {
    assert_eq!(reply["ok"], true, "{reply}");
    reply["data"].clone()
}

/// The error of a refused call, which must have this code and reason.
#[track_caller]
fn refused(reply: Value, code: &str, reason: &str) -> Value {
    assert_eq!(reply["ok"], false, "{reply}");
    let e = &reply["error"];
    assert_eq!(
        (&e["code"], &e["detail"]["reason"]),
        (&json!(code), &json!(reason)),
        "{reply}"
    );
    e.clone()
}

fn serve<T>(core: &Core, f: impl FnOnce(&Server<'_, '_>) -> T) -> T {
    let daemon = Daemon::start(core).unwrap();
    let trackers = Trackers::new(core);
    let out = f(&Server::new(&daemon, &trackers));
    trackers.clear();
    out
}

fn new_session(server: &Server<'_, '_>, repos: &[&str]) -> SessionId {
    let made = data(call(
        server,
        "new",
        json!({ "ticket": "PROJ-1", "repos": repos }),
    ));
    serde_json::from_value(made["session"]["manifest"]["id"].clone()).unwrap()
}

/// Write `files` in the session's workspace of tool and checkpoint it.
fn save(fx: &Dfx, core: &Core, id: &SessionId, files: &[(&str, &[u8])]) -> u64 {
    for (path, content) in files {
        fx.sb.write(&ws(core, id, "tool"), path, content);
    }
    checkpoint(core, id, "tool").id.get()
}

fn close(core: &Core, id: &SessionId, at: SystemTime) {
    use Lifecycle::{Active, Removed, Removing};
    for (from, to) in [(Active, Removing), (Removing, Removed)] {
        assert!(core.store.set_lifecycle(id, from, to, None, at).unwrap());
    }
}

fn archive(server: &Server<'_, '_>) {
    let run = data(call(
        server,
        "archive_run",
        json!({ "retention_secs": 0, "compact": false }),
    ));
    assert_eq!(run["archived_sessions"], 1, "{run}");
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
fn history_outlives_a_base_move_the_removal_and_the_archive() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    serve(&core, |server| {
        let id = new_session(server, &["tool"]);
        let first = save(
            &fx,
            &core,
            &id,
            &[
                ("src/index.ts", b"export const a = 1;\n"),
                ("notes.txt", b"n\n"),
            ],
        );
        fx.sb.commit(
            &fx.main("tool"),
            &[("docs/up.md", b"from upstream\n")],
            "upstream",
        );
        fx.sb
            .git(&fx.main("tool"), &["push", "-q", "origin", "main"]);
        let moved = data(call(server, "sync", json!({ "session": id })));
        assert_eq!(moved["repos"]["tool"]["result"], "moved", "{moved}");
        let last = save(
            &fx,
            &core,
            &id,
            &[("src/index.ts", b"export const a = 2;\n")],
        );

        let list = |extra: Value| {
            let mut p = json!({ "session": id });
            p.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            data(call(server, "history_list", p))
        };
        let open = list(json!({}));
        assert_eq!(open["session"]["state"], "open");
        assert_eq!(open["session"]["ticket"], "PROJ-1");
        assert_eq!(open["session"]["retention"], Value::Null);
        assert_eq!(
            (ids(&open)[0], *ids(&open).last().unwrap()),
            (last, first),
            "newest first"
        );
        assert_eq!(
            ids(&list(json!({ "path": "notes.txt", "reasons": ["manual"] }))),
            [last, first]
        );
        let page = list(json!({ "limit": 1 }));
        assert_eq!(ids(&page), [last]);

        // Two bases: upstream's file is a difference between the versions,
        // though neither checkpoint recorded it.
        let diff = |from: Value| {
            data(call(
                server,
                "history_diff",
                json!({ "session": id, "from": from, "to": last }),
            ))
        };
        let across = diff(json!(first));
        assert_eq!(
            (&across["same_base"], &across["repo"]),
            (&json!(false), &json!("tool"))
        );
        assert_ne!(across["from"]["base"], across["to"]["base"]);
        assert_eq!(paths(&across["files"]), ["docs/up.md", "src/index.ts"]);
        assert_eq!(across["files"][0]["kind"], "Added");
        let hunk = &across["files"][1]["content"]["hunks"][0];
        assert_eq!(hunk["text"], "-export const a = 1;\n+export const a = 2;\n");
        // Against its own base: the session's changes and nothing else.
        let own = diff(Value::Null);
        assert_eq!(
            (&own["same_base"], &own["from"]["checkpoint"]),
            (&json!(true), &Value::Null)
        );
        assert_eq!(paths(&own["files"]), ["notes.txt", "src/index.ts"]);

        let removed = SystemTime::now() - Duration::from_secs(3600);
        close(&core, &id, removed);
        let closed = list(json!({}));
        assert_eq!(closed["session"]["state"], "closed");
        assert_eq!(closed["checkpoints"], open["checkpoints"]);
        let until = serde_rfc3339::format(&(removed + STORE_GC_KEEP)).unwrap();
        assert_eq!(
            closed["session"]["retention"],
            json!({ "days": 30, "reclaimable_from": until, "content_pinned": true })
        );
        // Every other way to name a session still leaves a closed one out.
        for (method, params) in [
            (
                "status",
                json!({ "cwd": null, "session": id, "all": false }),
            ),
            ("sync", json!({ "session": id, "check": true })),
            (
                "checkpoint",
                json!({ "session": id, "repo": "tool", "reason": { "kind": "Manual", "message": "m" }, "paths": [] }),
            ),
            (
                "restore",
                json!({ "session": id, "repo": "tool", "checkpoint": first, "paths": null }),
            ),
        ] {
            let reply = call(server, method, params);
            assert_eq!(reply["error"]["code"], "NoSuchSession", "{method}: {reply}");
        }

        archive(server);
        assert!(core.store.session(&id).unwrap().is_none());
        let archived = list(json!({}));
        assert_eq!(archived["session"]["state"], "archived");
        assert!(archived["session"]["archived"].is_string());
        assert_eq!(archived["checkpoints"], open["checkpoints"]);
        assert_eq!(
            archived["session"]["retention"],
            json!({ "days": null, "reclaimable_from": null, "content_pinned": false })
        );
        // The page read while the session was open goes on where it ended.
        let rest = list(json!({ "limit": 500, "cursor": page["next_cursor"] }));
        assert_eq!(ids(&rest), ids(&open)[1..]);
        assert_eq!(rest["next_cursor"], Value::Null);
        let again = diff(json!(first));
        assert_eq!(
            (&again["files"], &again["totals"]),
            (&across["files"], &across["totals"])
        );
        assert!(
            core.store.session(&id).unwrap().is_none(),
            "reading it brings nothing back"
        );
    });
    core.close().unwrap();
}

#[test]
fn what_gc_took_from_an_archived_session_is_reported_gone() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    serve(&core, |server| {
        let id = new_session(server, &["tool"]);
        let cp = save(
            &fx,
            &core,
            &id,
            &[("src/index.ts", b"changed\n"), ("notes.txt", b"mine\n")],
        );
        let show = || {
            data(call(
                server,
                "history_show",
                json!({ "session": id, "checkpoint": cp }),
            ))
        };
        let kept = show();
        assert_eq!(
            (&kept["base_stored"], &kept["checkpoint"]["entries"]),
            (&json!(true), &json!(2))
        );
        assert_eq!(paths(&kept["changes"]), ["notes.txt", "src/index.ts"]);
        assert_eq!(
            (&kept["changes"][0]["stored"], &kept["changes"][0]["size"]),
            (&json!(true), &json!(5))
        );

        // A later base, so that nothing but the session holds on to its own.
        close(&core, &id, SystemTime::now() - Duration::from_secs(3600));
        archive(server);
        fx.sb.commit(
            &fx.main("tool"),
            &[("docs/up.md", b"from upstream\n")],
            "upstream",
        );
        fx.sb
            .git(&fx.main("tool"), &["push", "-q", "origin", "main"]);
        new_session(server, &["tool"]);
        let report = core
            .store
            .gc_repo(&repo_name("tool"), Duration::ZERO)
            .unwrap();
        assert_eq!(report.base_gens, 1, "{report:?}");
        let blob = kept["changes"][0]["blob"].as_str().unwrap();
        fs::remove_file(
            fx.config
                .paths
                .root
                .join("store/blobs")
                .join(&blob[..2])
                .join(blob),
        )
        .unwrap();

        let gone = show();
        assert_eq!(gone["session"]["state"], "archived");
        assert_eq!(gone["base_stored"], false);
        assert_eq!(
            paths(&gone["changes"]),
            ["notes.txt", "src/index.ts"],
            "what changed is still known"
        );
        assert_eq!(
            (&gone["changes"][0]["stored"], &gone["changes"][0]["size"]),
            (&json!(false), &Value::Null)
        );
        assert_eq!(gone["changes"][1]["stored"], true);

        let reply = call(
            server,
            "history_diff",
            json!({ "session": id, "from": null, "to": cp }),
        );
        let e = refused(reply, "NoSuchPath", "base_missing");
        assert_eq!(e["detail"]["session_state"], "archived");
        assert!(
            e["message"].as_str().unwrap().contains("is archived"),
            "{e}"
        );

        // What the store still has of it can be taken out.
        let export = |path: &str, to: &str| {
            let paths = [RepoPath::try_from(path.to_owned()).unwrap()];
            let target = fx.sb.root.join(to);
            let req = ExportRequest {
                paths: &paths,
                target: &target,
                protected: &[],
            };
            let done = history::export(&core.store, &id, CheckpointId::try_from(cp).unwrap(), &req);
            (done, target)
        };
        let (done, target) = export("src/index.ts", "kept");
        assert_eq!(done.unwrap()["session"]["state"], "archived");
        assert_eq!(fs::read(target.join("src/index.ts")).unwrap(), b"changed\n");
        for (path, reason) in [("notes.txt", "content_missing"), ("src", "base_missing")] {
            let (refused, target) = export(path, "gone");
            let detail = refused.unwrap_err().detail.unwrap();
            assert_eq!(
                (&detail["reason"], &detail["session_state"]),
                (&json!(reason), &json!("archived"))
            );
            assert!(!target.exists());
        }
    });
    core.close().unwrap();
}

#[test]
fn an_unknown_session_is_told_about_the_retention() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    serve(&core, |server| {
        let id = "s-zzzzzzzz";
        for (method, params) in [
            ("history_list", json!({ "session": id })),
            ("history_show", json!({ "session": id, "checkpoint": 1 })),
            (
                "history_diff",
                json!({ "session": id, "from": null, "to": 1 }),
            ),
        ] {
            let e = refused(call(server, method, params), "NoSuchSession", "no_history");
            assert_eq!(e["detail"]["retention_days"], 30);
            let m = e["message"].as_str().unwrap();
            assert!(m.contains("gc --store") && m.contains("30 days"), "{m}");
        }
        let id = new_session(server, &["tool"]);
        let e = call(
            server,
            "history_show",
            json!({ "session": id, "checkpoint": 999 }),
        );
        assert_eq!(e["error"]["code"], "NoSuchCheckpoint", "{e}");
    });
    core.close().unwrap();
}

/// A gc up to 0.3.14 deleted the checkpoints of a session before the session, and
/// one that was interrupted left it without any. From the day gc may delete it, a
/// session without any counts as one that lost them.
#[test]
fn a_session_without_checkpoints_past_the_retention_is_reported_deleted() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    serve(&core, |server| {
        let closed = |ago: Duration, files: &[(&str, &[u8])]| {
            let id = new_session(server, &["tool"]);
            if !files.is_empty() {
                save(&fx, &core, &id, files);
            }
            close(&core, &id, SystemTime::now() - ago);
            id
        };
        let ask = |method: &str, id: &SessionId, mut p: Value| {
            p["session"] = json!(id);
            call(server, method, p)
        };
        let past = STORE_GC_KEEP + Duration::from_secs(86_400);

        let old = closed(past, &[]);
        for state in ["closed", "archived"] {
            let mut errors: Vec<Value> = [
                ("history_list", json!({})),
                ("history_list", json!({ "path": "notes.txt" })),
                ("history_show", json!({ "checkpoint": 1 })),
                ("history_diff", json!({ "from": null, "to": 1 })),
            ]
            .into_iter()
            .map(|(method, p)| ask(method, &old, p)["error"].clone())
            .collect();
            let req = ExportRequest {
                paths: &[],
                target: &fx.sb.root.join("out"),
                protected: &[],
            };
            let one = CheckpointId::try_from(1u64).unwrap();
            errors.push(json!(
                history::export(&core.store, &old, one, &req).unwrap_err()
            ));
            for e in errors {
                assert_eq!(e["code"], "NoSuchSession", "{state}: {e}");
                assert_eq!(
                    e["detail"],
                    json!({ "reason": "history_deleted", "session": old, "retention_days": 30 })
                );
                assert!(e["message"].as_str().unwrap().contains("30 days"), "{e}");
            }
            if state == "closed" {
                archive(server);
            }
        }

        // One closed later never had any.
        let recent = closed(STORE_GC_KEEP - Duration::from_secs(600), &[]);
        assert!(ids(&data(ask("history_list", &recent, json!({})))).is_empty());
        let e = ask("history_show", &recent, json!({ "checkpoint": 1 }));
        assert_eq!(e["error"]["code"], "NoSuchCheckpoint", "{e}");

        // Nor is a history deleted that a filter or an id does not match.
        let kept = closed(past, &[("notes.txt", b"n\n")]);
        assert_eq!(ids(&data(ask("history_list", &kept, json!({})))).len(), 1);
        let other = ask("history_list", &kept, json!({ "path": "other.txt" }));
        assert!(ids(&data(other)).is_empty());
        let e = ask("history_show", &kept, json!({ "checkpoint": 999 }));
        assert_eq!(e["error"]["code"], "NoSuchCheckpoint", "{e}");
    });
    core.close().unwrap();
}

#[test]
fn pages_and_cut_diffs_say_so_and_can_be_continued() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    serve(&core, |server| {
        let id = new_session(server, &["tool"]);
        let names: Vec<String> = (0..5).map(|i| format!("n{i}.txt")).collect();
        let files: Vec<(&str, &[u8])> = names
            .iter()
            .map(|n| (n.as_str(), b"one\n".as_slice()))
            .collect();
        let cp = save(&fx, &core, &id, &files);

        // Follow the cursors of `method` to the end; (pages, what they held).
        let follow = |method: &str, mut p: Value, rows: &str| {
            let mut seen = Vec::new();
            for pages in 1.. {
                let page = data(call(server, method, p.clone()));
                seen.extend(paths(&page[rows]).into_iter().map(str::to_owned));
                if page["next_cursor"].is_null() {
                    return (pages, seen);
                }
                p["cursor"] = page["next_cursor"].clone();
            }
            unreachable!()
        };
        let show = json!({ "session": id, "checkpoint": cp, "limit": 2 });
        assert_eq!(follow("history_show", show, "changes"), (3, names.clone()));
        let diff = json!({ "session": id, "from": null, "to": cp, "max_files": 2 });
        assert_eq!(follow("history_diff", diff.clone(), "files"), (3, names));

        let first = data(call(server, "history_diff", diff));
        assert_eq!(
            (&first["truncated"], &first["totals"]["files"]),
            (&json!(true), &json!(5))
        );
        assert_eq!(
            first["truncation"],
            json!([{ "reason": "file_limit", "count": 3, "limit": 2 }])
        );
        assert_eq!(
            first["limits"],
            json!({ "max_files": 2, "max_file_bytes": 1 << 20, "max_text_bytes": 256 << 10 })
        );
        let named = json!({ "session": id, "from": null, "to": cp, "max_text_bytes": 0 });
        let named = data(call(server, "history_diff", named));
        assert_eq!(
            named["files"][0]["content"],
            json!({ "type": "omitted", "reason": "text_limit" })
        );
        assert_eq!(named["next_cursor"], Value::Null, "every file is listed");

        // A cursor goes with one method, session and set of filters.
        let c = first["next_cursor"].clone();
        for (method, params) in [
            (
                "history_diff",
                json!({ "session": id, "from": null, "to": cp, "paths": ["n1.txt"], "cursor": c }),
            ),
            (
                "history_diff",
                json!({ "session": id, "from": cp, "to": cp, "cursor": c }),
            ),
            (
                "history_show",
                json!({ "session": id, "checkpoint": cp, "cursor": c }),
            ),
            ("history_list", json!({ "session": id, "cursor": c })),
        ] {
            refused(
                call(server, method, params),
                "InvalidInput",
                "cursor_mismatch",
            );
        }
    });
    core.close().unwrap();
}

#[test]
fn a_limit_out_of_bounds_is_refused_with_the_bounds() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    serve(&core, |server| {
        let id = new_session(server, &["tool"]);
        let cp = save(&fx, &core, &id, &[("a.txt", b"a\n")]);
        let list = json!({ "session": id });
        let show = json!({ "session": id, "checkpoint": cp });
        let diff = json!({ "session": id, "from": null, "to": cp });
        for (method, params, b) in [
            ("history_list", &list, LIST_LIMIT),
            ("history_show", &show, SHOW_LIMIT),
            ("history_diff", &diff, MAX_FILES),
            ("history_diff", &diff, MAX_FILE_BYTES),
            ("history_diff", &diff, MAX_TEXT_BYTES),
        ] {
            let with = |n: u64| {
                let mut p = params.clone();
                p[b.field] = json!(n);
                call(server, method, p)
            };
            for n in BTreeSet::from([b.min, b.default, b.max]) {
                data(with(n));
            }
            let outside = [b.max + 1, b.min.wrapping_sub(1)];
            for n in outside.into_iter().filter(|n| !(b.min..=b.max).contains(n)) {
                let e = refused(with(n), "InvalidInput", "limit");
                assert_eq!(e["detail"]["field"], b.field);
                assert_eq!(
                    (&e["detail"]["min"], &e["detail"]["max"]),
                    (&json!(b.min), &json!(b.max))
                );
            }
        }
    });
    core.close().unwrap();
}

#[test]
fn checkpoints_of_two_repos_are_not_compared() {
    let fx = Dfx::with(&["front", "tool"]);
    let core = fx.prepare().unwrap();
    serve(&core, |server| {
        let id = new_session(server, &["front", "tool"]);
        let tool = save(&fx, &core, &id, &[("a.txt", b"a\n")]);
        fx.sb.write(&ws(&core, &id, "front"), "a.txt", b"a\n");
        let front = checkpoint(&core, &id, "front").id;
        let e = call(
            server,
            "history_diff",
            json!({ "session": id, "from": front, "to": tool }),
        );
        let e = refused(e, "InvalidInput", "repo_mismatch");
        assert_eq!(
            (&e["detail"]["from"], &e["detail"]["to"]),
            (&json!("front"), &json!("tool"))
        );
        let of = |repo: &str| {
            ids(&data(call(
                server,
                "history_list",
                json!({ "session": id, "repo": repo }),
            )))
        };
        assert_eq!((of("front"), of("tool")), (vec![front.get()], vec![tool]));
    });
    core.close().unwrap();
}
