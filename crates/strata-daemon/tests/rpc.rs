//! daemon.md Task 1: the json-lines envelope. The `no_*` tests pin what the
//! envelope is not (no handshake, token, scope, binary framing or
//! encryption); each asserts the observable shape of requests and replies.

mod support;

use std::io::{BufRead, BufReader, Cursor, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use strata_daemon::rpc::{self, Frame, Method, Params, Reply, parse_request};
use strata_daemon::{MAX_FRAME, RpcReject};
use strata_types::{Code, StrataError};

fn req(v: Value) -> Result<rpc::Request, Reply> {
    parse_request(&serde_json::to_vec(&v).unwrap())
}

fn rejected(v: Value) -> Value {
    req(v).expect_err("must be refused").0
}

fn rpc_of(reply: &Value) -> &str {
    reply["error"]["rpc"].as_str().unwrap_or("")
}

fn src_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

/// Every source file of the crate, concatenated.
fn sources() -> String {
    let mut out = String::new();
    for e in std::fs::read_dir(src_dir()).unwrap() {
        let p = e.unwrap().path();
        if p.extension().is_some_and(|x| x == "rs") {
            out.push_str(&std::fs::read_to_string(p).unwrap());
        }
    }
    out
}

fn status_req(id: Value) -> Value {
    json!({ "id": id, "method": "status", "params": { "cwd": null, "session": null, "all": true } })
}

/// A socket in a short temp dir, served by `serve_connection` with an echo
/// handler that answers `{"method": name}`.
struct Echo {
    _dir: tempfile::TempDir,
    sock: PathBuf,
}

fn echo_server(limit: usize) -> Echo {
    let dir = tempfile::Builder::new()
        .prefix("sd-")
        .tempdir_in("/tmp")
        .unwrap();
    let sock = dir.path().join("daemon.sock");
    let l = UnixListener::bind(&sock).unwrap();
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(s) = s else { return };
            std::thread::spawn(move || {
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut w = s;
                let _ = rpc::serve_connection(&mut r, &mut w, limit, &mut |q| {
                    Reply::ok(&q.id, json!({ "method": q.method.name() }))
                });
            });
        }
    });
    Echo { _dir: dir, sock }
}

fn roundtrip(sock: &Path, lines: &[&[u8]]) -> Vec<Value> {
    let s = UnixStream::connect(sock).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut w = s.try_clone().unwrap();
    for l in lines {
        w.write_all(l).unwrap();
    }
    w.flush().unwrap();
    let mut r = BufReader::new(s);
    let mut out = Vec::new();
    for _ in lines {
        let mut buf = String::new();
        r.read_line(&mut buf).unwrap();
        out.push(serde_json::from_str(&buf).unwrap());
    }
    out
}

#[test]
fn method_table_has_the_documented_names() {
    let names: Vec<&str> = Method::ALL.iter().map(|m| m.name()).collect();
    assert_eq!(
        names,
        [
            "new",
            "add",
            "status",
            "sync",
            "checkpoint",
            "mark",
            "restore",
            "grep",
            "files",
            "diff",
            "deps_propose",
            "deps_approve",
            "deps_list",
            "publish",
            "publish_plan",
            "push",
            "assign",
            "rm",
            "gc",
            "resolve_move",
            "chain_resolve",
            "config_relax",
            "config_reload",
            "daemon_status",
            "du",
            "ports_ensure",
            "ports_reassign",
            "drain",
            "webhook_emit",
            "webhook_test",
            "flow_lock",
            "flow_locks",
            "archive_stats",
            "archive_list",
            "archive_show",
            "archive_run",
            "history_list",
            "history_show",
            "history_diff",
            "snapshot_create",
            "snapshot_show",
            "snapshot_list",
            "snapshot_drop",
            "publish_prepare",
            "publish_execute",
            "publish_status",
            "fork",
            "compare",
            "merge",
            "memory_resolve",
        ]
    );
    let ro: Vec<&str> = Method::ALL
        .iter()
        .filter(|m| m.is_read_only())
        .map(|m| m.name())
        .collect();
    assert_eq!(
        ro,
        [
            "status",
            "grep",
            "files",
            "diff",
            "deps_list",
            "publish_plan",
            "daemon_status",
            "du",
            "flow_locks",
            "archive_stats",
            "archive_list",
            "archive_show",
            "history_list",
            "history_show",
            "history_diff",
            "snapshot_show",
            "snapshot_list",
            "publish_status",
            "memory_resolve",
        ]
    );
    for m in Method::ALL {
        assert_eq!(Method::from_name(m.name()), Some(*m));
    }
}

#[test]
fn memory_resolve_requires_an_id_and_accepts_only_optional_cwd_and_repo() {
    let frame = |params: Value| json!({"id":1,"method":"memory_resolve","params":params});
    let q = req(frame(json!({"session":"s-abcdefgh"}))).unwrap();
    assert!(q.method.is_read_only());
    assert!(matches!(q.params, Params::MemoryResolve(p)
        if p.session.as_str() == "s-abcdefgh" && p.cwd.is_none() && p.repo.is_none()));
    let q = req(frame(
        json!({"session":"s-abcdefgh","cwd":"/fixture","repo":"api"}),
    ))
    .unwrap();
    assert!(matches!(q.params, Params::MemoryResolve(p)
        if p.cwd.as_deref() == Some(Path::new("/fixture")) && p.repo.as_ref().unwrap().as_str() == "api"));
    for params in [
        json!({}),
        json!({"session":null}),
        json!({"session":"private-ticket"}),
        json!({"session":"s-abcdefgh","cwd":true}),
        json!({"session":"s-abcdefgh","repo":"../private-repo"}),
        json!({"session":"s-abcdefgh","repo":["api"]}),
        json!({"session":"s-abcdefgh","private-field":"private-value"}),
        json!({"session":"s-abcdefgh","path":"/private-root"}),
    ] {
        let reply = rejected(frame(params));
        assert_eq!(rpc_of(&reply), "Failed");
        assert!(!reply.to_string().contains("private-"));
    }
}

#[test]
fn memory_discovery_is_read_only_during_drain_and_rechecks_the_caller() {
    use support::snap::{call, ok, refused, session, with_server};
    let fx = support::Dfx::with(&["tool", "sibling"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let id = session(server);
        let ws = support::ws(&core, &id, "tool");
        let stale = ws.with_file_name(".strata-tmp-move-tool-2");
        std::fs::create_dir(&stale).unwrap();
        let lock = ok(call(server, "drain", json!({"on":true})))["lease_id"].clone();
        let before = core.store.sync_counts();
        let read = |params| call(server, "memory_resolve", params);
        let probe = ok(call(server, "daemon_status", json!({})));
        let empty = ok(read(json!({"session":id})));
        assert_eq!(
            empty,
            json!({
                "generation":probe["config"]["generation"], "source_hash":probe["config"]["hash"],
                "repos":[{"repo":"tool","state":"empty","revision":null,"path":null,
                    "entries":0,"bytes":0,"oldest_at":null,"newest_at":null,
                    "max_entries":256,"max_bytes":268435456,"reason":null}]
            })
        );
        assert_eq!(
            ok(read(json!({"session":id,"cwd":ws,"repo":"tool"}))),
            empty
        );
        let denial = read(json!({"session":id,"repo":"sibling"}));
        assert_eq!(refused(&denial), ("InvalidInput", "memory_scope"));
        assert_eq!(read(json!({"session":id,"repo":"unconfigured"})), denial);
        assert_eq!(read(json!({"session":id,"cwd":"/"})), denial);
        assert_eq!(read(json!({"session":id,"cwd":"relative"})), denial);
        assert_eq!(
            refused(&read(json!({"session":id,"cwd":stale}))),
            ("NoSuchSession", "stale_cwd")
        );
        assert_eq!(core.store.sync_counts(), before);
        assert!(!core.store.root().join("memory").exists());
        ok(call(server, "drain", json!({"on":false,"lease_id":lock})));
    });
}

#[test]
fn memory_reply_limit_counts_the_encoded_id_and_never_truncates_rows() {
    let fx = support::Dfx::new();
    let core = fx.prepare().unwrap();
    support::snap::with_server(&core, |_, _, server| {
        let session = support::snap::session(server);
        let request =
            req(json!({"id":"","method":"memory_resolve","params":{"session":session}})).unwrap();
        let remaining = MAX_FRAME + 1 - server.handle(request.clone()).to_line().len();
        let resolve = |len| {
            let mut q = request.clone();
            q.id = Value::String("x".repeat(len));
            server.handle(q)
        };
        let exact = resolve(remaining);
        assert!(exact.0["ok"] == true);
        assert_eq!(exact.to_line().len(), MAX_FRAME + 1);
        let over = resolve(remaining + 1);
        assert_eq!(
            support::snap::refused(&over.0),
            ("TooLarge", "memory_read_limit")
        );
        assert!(over.0.get("data").is_none());
        assert_eq!(over.0["id"].as_str().unwrap().len(), remaining + 1);
        assert!(over.to_line().len() <= MAX_FRAME + 1);
        // The largest legal request id can leave less room than even the
        // error envelope requires.
        let frame = json!({"id":"","method":"memory_resolve","params":{"session":session}});
        let huge = resolve(MAX_FRAME - frame.to_string().len());
        assert_eq!(
            support::snap::refused(&huge.0),
            ("TooLarge", "memory_read_limit")
        );
        assert!(huge.0["id"].is_null());
        assert!(huge.to_line().len() <= MAX_FRAME + 1);
    });
}

#[test]
fn unknown_method_is_rpc_unknown_method_without_code() {
    let r = rejected(json!({ "id": 7, "method": "ping", "params": {} }));
    assert_eq!(r["id"], 7);
    assert_eq!(r["ok"], false);
    assert_eq!(rpc_of(&r), "UnknownMethod");
    assert!(r["error"].get("code").is_none(), "{r}");
}

#[test]
fn bad_envelope_or_params_is_rpc_failed_without_code() {
    let cases = [
        json!({ "method": "status", "params": {} }),
        json!({ "id": "a", "params": {} }),
        json!({ "id": "a", "method": "status" }),
        json!({ "id": true, "method": "status", "params": {} }),
        json!({ "id": "a", "method": "status", "params": { "cwd": null, "session": null } }),
        json!({ "id": "a", "method": "status", "params": { "cwd": null, "session": null, "all": "yes" } }),
        json!({ "id": "a", "method": "status", "params": { "cwd": null, "session": null, "all": true, "x": 1 } }),
        json!({ "id": "a", "method": "status", "params": [] }),
        json!({ "id": "a", "method": "chain_resolve", "params": { "repo": "tool", "choice": "Force" } }),
        json!({ "id": "a", "method": "resolve_move", "params": { "session": "s-abcdefgh", "repo": "tool", "abandon": true, "accept": true } }),
        json!({ "id": "a", "method": "resolve_move", "params": { "session": "s-abcdefgh", "repo": "tool", "abandon": false, "accept": false } }),
        json!([1, 2]),
    ];
    for c in cases {
        let r = rejected(c.clone());
        assert_eq!(rpc_of(&r), "Failed", "{c} -> {r}");
        assert!(r["error"].get("code").is_none(), "{r}");
        assert!(r["error"]["message"].is_string());
    }
    let r = parse_request(b"{not json").unwrap_err().0;
    assert_eq!(rpc_of(&r), "Failed");
    assert_eq!(r["id"], Value::Null);
}

#[test]
fn id_is_echoed_as_string_or_number() {
    for id in [json!("abc"), json!(42), json!(1.5)] {
        let q = req(status_req(id.clone())).unwrap();
        assert_eq!(q.id, id);
        let r = Reply::ok(&q.id, Value::Null).0;
        assert_eq!(r, json!({ "id": id, "ok": true, "data": {} }));
    }
}

#[test]
fn upstream_error_carries_code_message_detail() {
    let e = StrataError::new(Code::Busy, "held").with_detail(json!({ "repo": "tool" }));
    let r = Reply::error(&json!(3), &e).0;
    assert_eq!(
        r,
        json!({ "id": 3, "ok": false, "error": { "code": "Busy", "message": "held", "detail": { "repo": "tool" } } })
    );
    let r = Reply::error(&json!(3), &StrataError::new(Code::Conflict, "x")).0;
    assert!(r["error"].get("detail").is_none());
    assert!(r["error"].get("rpc").is_none());
}

#[test]
fn every_method_parses_its_documented_params() {
    // Shared with the release tarball contract. A new method must have a real frame.
    let cases: std::collections::BTreeMap<String, Value> =
        serde_json::from_str(include_str!("fixtures/wire_contract.json")).unwrap();
    assert_eq!(cases.len(), Method::ALL.len());
    for method in Method::ALL {
        let name = method.name();
        let q = req(json!({ "id": 1, "method": name, "params": cases[name] }))
            .unwrap_or_else(|r| panic!("{name}: {:?}", r.0));
        assert_eq!(q.method, *method);
    }
    let q = req(json!({ "id": 1, "method": "new", "params": { "ticket": null, "repos": ["tool"], "only": true } })).unwrap();
    assert!(matches!(q.params, Params::New(ref p) if p.only));
    let q =
        req(json!({ "id": 1, "method": "new", "params": { "ticket": null, "repos": ["tool"] } }))
            .unwrap();
    assert!(matches!(q.params, Params::New(ref p) if !p.only));
    let q =
        req(json!({ "id": 1, "method": "daemon_status", "params": { "verify": true } })).unwrap();
    assert_eq!(
        q.params,
        Params::DaemonStatus(rpc::DaemonStatusParams {
            verify: true,
            stages: false,
            webhooks: false,
            runs: false,
        })
    );
    let q =
        req(json!({ "id": 1, "method": "daemon_status", "params": { "stages": true } })).unwrap();
    assert_eq!(
        q.params,
        Params::DaemonStatus(rpc::DaemonStatusParams {
            verify: false,
            stages: true,
            webhooks: false,
            runs: false,
        })
    );
    let q =
        req(json!({ "id": 1, "method": "daemon_status", "params": { "webhooks": true } })).unwrap();
    assert!(matches!(q.params, Params::DaemonStatus(p) if p.webhooks && !p.stages && !p.verify));
    let q = req(json!({ "id": 1, "method": "daemon_status", "params": { "runs": true } })).unwrap();
    assert!(matches!(q.params, Params::DaemonStatus(p) if p.runs && !p.webhooks && !p.verify));
}

#[test]
fn webhook_rpc_params_are_closed_and_default_to_async_delivery() {
    assert!(strata_daemon::FEATURES.contains(&"webhook.emit"));
    let frame = |method: &str, params: Value| json!({"id": 7, "method": method, "params": params});
    let q = req(frame("webhook_emit", json!({"event":"flow.failed"}))).unwrap();
    assert!(
        matches!(q.params, Params::WebhookEmit(p) if p.event_id.is_none()
        && p.hooks.is_empty() && !p.sync && !p.dry_run && p.diagnostics.is_none())
    );
    let q = req(frame(
        "webhook_emit",
        json!({"event":"flow.parked",
        "diagnostics":{"exit_code":2, "step_reason":"candidate_changed"}}),
    ))
    .unwrap();
    assert!(matches!(q.params, Params::WebhookEmit(p)
        if p.diagnostics.as_ref().is_some_and(|d| d.exit_code == Some(2) && d.signal.is_none())));
    let q = req(frame(
        "webhook_emit",
        json!({
            "event":"flow.waiting_human", "event_id":"r-k3q7xm2abc.4", "hooks":["bot"],
            "run_id":"r-k3q7xm2abc", "flow":"release", "session":"s-abcdefgh", "ticket":"123",
            "step":"06-gate", "status":"waiting_human", "reason":"blocked", "summary":"review",
            "action_required":{"gate":"review", "command":"check", "resume":null, "see":null},
            "verdict":{"kind":"review", "status":"blocked", "round":1, "scope":"all",
                "blocking":2, "summary":"check", "path":"verdict.json"},
            "handoff_manifest":null, "sync":true, "dry_run":true
        }),
    ))
    .unwrap();
    assert!(
        matches!(q.params, Params::WebhookEmit(p) if p.sync && p.dry_run
        && p.hooks == ["bot"] && p.verdict.as_ref().unwrap().blocking == Some(2))
    );
    let q = req(frame("webhook_test", json!({"name":"bot"}))).unwrap();
    assert!(matches!(q.params, Params::WebhookTest(p) if p.name == "bot"));
    for bad in [
        frame("webhook_emit", json!({})),
        frame("webhook_emit", json!({"event":1})),
        frame("webhook_emit", json!({"event":"flow.failed", "sync":"yes"})),
        frame(
            "webhook_emit",
            json!({"event":"flow.failed", "diagnostics":{"env":{}}}),
        ),
        frame(
            "webhook_emit",
            json!({"event":"flow.failed", "diagnostics":{"exit_code":"2"}}),
        ),
        frame(
            "webhook_emit",
            json!({"event":"flow.failed", "url":"override"}),
        ),
        frame(
            "webhook_emit",
            json!({"event":"flow.failed", "action_required":{"extra":1}}),
        ),
        frame("webhook_test", json!({})),
        frame("webhook_test", json!({"name":false})),
        frame("webhook_test", json!({"name":"bot", "headers":{}})),
    ] {
        let r = rejected(bad);
        assert_eq!(r["id"], 7);
        assert_eq!(rpc_of(&r), "Failed");
        assert!(r["error"].get("code").is_none());
    }
}

#[test]
fn fork_params_name_a_snapshot_and_nothing_of_its_parent() {
    let frame = |params: Value| json!({"id": 7, "method": "fork", "params": params});
    let q = req(frame(json!({"snapshot":"snap-abcdefgh"}))).unwrap();
    assert!(
        matches!(q.params, Params::Fork(p) if p.ticket.is_none() && p.agent.is_none() && !p.no_seed_caches)
    );
    let all = json!({"snapshot":"snap-abcdefgh", "ticket":"try-a", "agent":"codex", "no_seed_caches":true});
    let q = req(frame(all)).unwrap();
    assert!(
        matches!(q.params, Params::Fork(p) if p.ticket.as_deref() == Some("try-a")
        && p.agent.as_deref() == Some("codex") && p.no_seed_caches)
    );
    for bad in [
        json!({}),
        json!({"snapshot":"s-abcdefgh"}),
        json!({"snapshot":"snap-abcdefgh", "session":"s-abcdefgh"}),
        json!({"snapshot":"snap-abcdefgh", "repos":["tool"]}),
    ] {
        let r = rejected(frame(bad.clone()));
        assert_eq!(rpc_of(&r), "Failed", "{bad}");
    }
}

#[test]
fn compare_and_merge_params_are_closed_and_default_to_the_careful_choice() {
    let frame = |method: &str, params: Value| json!({"id": 7, "method": method, "params": params});
    let q = req(frame("compare", json!({"parent":"s-abcdefgh"}))).unwrap();
    assert!(matches!(q.params, Params::Compare(p) if !p.no_checks));
    let q = req(frame(
        "compare",
        json!({"parent":"s-abcdefgh", "no_checks":true}),
    ))
    .unwrap();
    assert!(matches!(q.params, Params::Compare(p) if p.no_checks));

    let ends = json!({"from":"s-bcdefghi", "into":"s-abcdefgh"});
    let q = req(frame("merge", ends)).unwrap();
    assert!(
        matches!(q.params, Params::Merge(p) if p.from.as_str() == "s-bcdefghi"
        && p.into.as_str() == "s-abcdefgh" && !p.dry_run && p.cwd.is_none()
        && p.caller_pids.is_empty() && !p.allow_cwd && !p.allow_cwd_holders)
    );
    let all = json!({"from":"s-bcdefghi", "into":"s-abcdefgh", "dry_run":true, "cwd":"/",
        "caller_pids":[1], "allow_cwd":true, "allow_cwd_holders":true});
    let q = req(frame("merge", all)).unwrap();
    assert!(
        matches!(q.params, Params::Merge(p) if p.dry_run && p.cwd.is_some()
        && p.caller_pids == [1] && p.allow_cwd && p.allow_cwd_holders)
    );

    for bad in [
        frame("compare", json!({})),
        frame("compare", json!({"parent":"snap-abcdefgh"})),
        frame("compare", json!({"parent":"s-abcdefgh", "forks":[]})),
        frame("merge", json!({"from":"s-bcdefghi"})),
        frame("merge", json!({"into":"s-abcdefgh"})),
        frame(
            "merge",
            json!({"from":"s-bcdefghi", "into":"s-abcdefgh", "force":true}),
        ),
    ] {
        let r = rejected(bad.clone());
        assert_eq!(rpc_of(&r), "Failed", "{bad}");
    }
}

#[test]
fn snapshot_rpc_params_are_closed_and_default_to_a_plain_capture() {
    let frame = |method: &str, params: Value| json!({"id": 7, "method": method, "params": params});
    let q = req(frame("snapshot_create", json!({"session":"s-abcdefgh"}))).unwrap();
    assert!(
        matches!(q.params, Params::SnapshotCreate(p) if !p.strict && p.ttl_s.is_none() && p.note.is_none())
    );
    let all = json!({"session":"s-abcdefgh", "strict":true, "ttl_s":3600, "note":"before review"});
    let q = req(frame("snapshot_create", all)).unwrap();
    assert!(
        matches!(q.params, Params::SnapshotCreate(p) if p.strict && p.ttl_s == Some(3600)
        && p.note.as_deref() == Some("before review"))
    );
    let q = req(frame("snapshot_list", json!({}))).unwrap();
    assert!(matches!(q.params, Params::SnapshotList(p) if p.session.is_none() && !p.all));
    for bad in [
        frame("snapshot_create", json!({})),
        frame("snapshot_create", json!({"session":"tool"})),
        frame(
            "snapshot_create",
            json!({"session":"s-abcdefgh", "ttl_s":-1}),
        ),
        frame(
            "snapshot_create",
            json!({"session":"s-abcdefgh", "force":true}),
        ),
        frame("snapshot_show", json!({})),
        frame("snapshot_show", json!({"snapshot":"s-abcdefgh"})),
        frame(
            "snapshot_show",
            json!({"snapshot":"snap-abcdefgh", "all":true}),
        ),
        frame("snapshot_list", json!({"session":"snap-abcdefgh"})),
        frame("snapshot_drop", json!({"snapshot":"snap-ABCDEFGH"})),
        frame(
            "snapshot_drop",
            json!({"snapshot":"snap-abcdefgh", "force":true}),
        ),
    ] {
        let r = rejected(bad.clone());
        assert_eq!(rpc_of(&r), "Failed", "{bad}");
        assert!(r["error"].get("code").is_none());
    }
}

#[test]
fn strict_plan_rpc_params_take_a_group_or_a_plan_id_and_nothing_else() {
    let frame = |method: &str, params: Value| json!({"id": 7, "method": method, "params": params});
    let group = json!({"id": 0, "batches": []});
    let ask = json!({"group": group, "message": "m", "message_for": {"tool": "t"}});
    let q = req(frame("publish_prepare", ask)).unwrap();
    assert!(
        matches!(q.params, Params::PublishPrepare(p) if p.message.as_deref() == Some("m") && p.message_for.len() == 1 && !p.validate_group && p.memory_run.is_none())
    );
    let combined = json!({"group": group, "validate_group": true});
    let q = req(frame("publish_prepare", combined.clone())).unwrap();
    assert!(matches!(q.params, Params::PublishPrepare(p) if p.validate_group));
    for method in ["publish_plan", "publish"] {
        assert_eq!(rpc_of(&rejected(frame(method, combined.clone()))), "Failed");
    }
    for bad in [json!(1), json!(null), json!("true")] {
        let ask = json!({"group": group, "validate_group": bad});
        assert_eq!(rpc_of(&rejected(frame("publish_prepare", ask))), "Failed");
    }
    for method in ["publish_execute", "publish_status"] {
        let q = req(frame(method, json!({"plan": "plan-abcdefgh"}))).unwrap();
        let (Params::PublishExecute(p) | Params::PublishStatus(p)) = q.params else {
            panic!("{method}");
        };
        assert_eq!(p.plan.as_str(), "plan-abcdefgh");
        for bad in [
            json!({}),
            json!({"plan": "s-abcdefgh"}),
            json!({"plan": "plan-abcdefgh", "confirm": true}),
            json!({"plan": "plan-abcdefgh", "group": group}),
        ] {
            let r = rejected(frame(method, bad.clone()));
            assert_eq!(rpc_of(&r), "Failed", "{method} {bad}");
        }
    }
    for bad in [json!({}), json!({"group": group, "shown": {}})] {
        assert_eq!(rpc_of(&rejected(frame("publish_prepare", bad))), "Failed");
    }
}

#[test]
fn only_prepare_accepts_a_typed_memory_hint_and_no_archive_inputs() {
    let group = json!({"id":0,"batches":[]});
    let frame = |method: &str, params: Value| json!({"id":7,"method":method,"params":params});
    let prepare = |run: Value| frame("publish_prepare", json!({"group":group,"memory_run":run}));
    let q = req(prepare(json!("r-abcdefghij"))).unwrap();
    assert!(!q.method.is_read_only());
    assert!(matches!(q.params, Params::PublishPrepare(p)
        if p.memory_run.as_ref().unwrap().as_str() == "r-abcdefghij" && !p.validate_group));
    let q = req(prepare(Value::Null)).unwrap();
    assert!(matches!(q.params, Params::PublishPrepare(p) if p.memory_run.is_none()));
    for bad in [
        json!(123),
        json!("../private-run"),
        json!({"path":"private-path"}),
        json!(true),
    ] {
        let reply = rejected(prepare(bad));
        assert_eq!(rpc_of(&reply), "Failed");
        assert!(!reply.to_string().contains("private-"));
    }
    for key in ["path", "entry", "verdict", "plan", "command", "destination"] {
        let mut ask = prepare(json!("r-abcdefghij"));
        ask["params"][key] = json!("private-content");
        let reply = rejected(ask);
        assert_eq!(rpc_of(&reply), "Failed");
        assert!(!reply.to_string().contains("private-"));
    }
    for method in [
        "publish",
        "publish_plan",
        "publish_status",
        "publish_execute",
    ] {
        let mut params = if matches!(method, "publish" | "publish_plan") {
            json!({"group":group})
        } else {
            json!({"plan":"plan-abcdefgh"})
        };
        params["memory_run"] = json!("r-abcdefghij");
        assert_eq!(rpc_of(&rejected(frame(method, params))), "Failed");
    }
}

#[test]
fn prepare_offers_only_recorded_single_session_candidates_and_a_hint_proves_nothing() {
    use std::time::{Instant, SystemTime};
    use strata_daemon::memory::worker::{Event, Worker};
    use support::close::new_only;
    use support::snap::{call, ok, with_server, write};
    use support::{Dfx, batch, checkpoint, group};

    let fx = Dfx::with(&["tool", "web"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |_, _, server| {
        let mut worker = Worker::attach(&core).unwrap();
        let make = |repo: &str| {
            let session = new_only(server, &[repo]);
            write(&core, &session, repo, "private-source\n");
            let cp = checkpoint(&core, &session, repo);
            batch(&session, repo, cp.id, &["src/index.ts"])
        };
        let tool = make("tool");
        let web = make("web");
        let prepare = |batches| {
            ok(call(
                server,
                "publish_prepare",
                json!({"group":group(batches),"message":"private-subject","memory_run":"r-abcdefghij"}),
            ))
        };
        let mixed = prepare(vec![tool.clone(), web.clone()]);
        assert_eq!(mixed["repos"].as_array().unwrap().len(), 2);
        assert_eq!(core.memory_queue_for_test(), 0);
        let plan = prepare(vec![tool.clone()]);
        assert!(plan["plan_id"].is_string());
        assert!(!plan.to_string().contains("r-abcdefghij"));
        assert_eq!(
            plan,
            ok(call(
                server,
                "publish_status",
                json!({"plan":plan["plan_id"]})
            ))
        );
        assert_eq!(core.memory_queue_for_test(), 1);
        assert!(!core.store.root().join("memory").exists());
        let outcome = ok(call(
            server,
            "publish_execute",
            json!({"plan":plan["plan_id"]}),
        ));
        assert_eq!(outcome["state"], "done");
        let cp = checkpoint(&core, &tool.session, "tool");
        let tool = batch(&tool.session, "tool", cp.id, &["src/index.ts"]);
        let again = prepare(vec![tool.clone()]);
        assert!(again["plan_id"].is_null());
        // The second session still disqualifies the group even when all
        // of its paths moved to the already-landed part of the plan.
        let mixed = prepare(vec![tool, web]);
        assert_eq!(mixed["repos"].as_array().unwrap().len(), 1);
        assert_eq!(mixed["landed"].as_array().unwrap().len(), 1);
        assert_eq!(core.memory_queue_for_test(), 1);
        let pending = core.store.root().join("memory/v1/pending");
        let mut staged = None;
        let mut polled = Vec::new();
        let mut wrote = false;
        worker.pass(SystemTime::now(), Instant::now(), &|| false, |event| {
            match event {
                Event::Staged => {
                    let file = std::fs::read_dir(&pending)?.next().unwrap()?;
                    staged = Some(std::fs::read_to_string(file.path())?);
                }
                Event::Poll(id) => polled.push(id.to_string()),
                Event::Write(..) => wrote = true,
                _ => (),
            }
            Ok(())
        });
        // The worker isolates panics in its pass. Assert outside the hook.
        let staged = staged.unwrap();
        assert!(!staged.contains("private-") && !staged.contains("src/index.ts"));
        let locator: Value = serde_json::from_str(&staged).unwrap();
        assert_eq!(locator["run"], "r-abcdefghij");
        assert_eq!(locator["plan"], plan["plan_id"]);
        assert_eq!(
            locator["session"],
            plan["repos"][0]["batches"][0]["session"]
        );
        assert_eq!(locator["repos"].as_object().unwrap().len(), 1);
        assert!(locator["repos"]["tool"].is_string());
        assert_eq!(json!(polled), json!([plan["plan_id"]]));
        assert!(!wrote, "a fabricated locator cannot publish");
        assert_eq!(std::fs::read_dir(pending).unwrap().count(), 0);
        assert!(!core.store.root().join("memory/v1/repos").exists());
        assert_eq!(core.store.publishes().unwrap().len(), 1);
    });
}

#[test]
fn flow_lock_rpc_params_are_closed() {
    assert!(strata_daemon::FEATURES.contains(&"flow.lock"));
    let frame = |method: &str, params: Value| json!({"id": 7, "method": method, "params": params});
    let q = req(frame(
        "flow_lock",
        json!({"op":"acquire", "name":"gwd-release", "run_id":"r-k3q7xm2abc"}),
    ))
    .unwrap();
    assert!(
        matches!(q.params, Params::FlowLock(p) if p.op == "acquire" && p.lease_id.is_none()
        && p.ttl_s.is_none() && p.flow.is_none() && p.step.is_none() && p.pid.is_none())
    );
    let q = req(frame(
        "flow_lock",
        json!({
            "op":"renew", "name":"gwd-release", "run_id":"r-k3q7xm2abc",
            "lease_id":"0123456789abcdef0123456789abcdef", "ttl_s":300,
            "flow":"release", "step":"build", "pid":4242
        }),
    ))
    .unwrap();
    assert!(
        matches!(q.params, Params::FlowLock(p) if p.ttl_s == Some(300) && p.pid == Some(4242)
        && p.flow.as_deref() == Some("release") && p.step.as_deref() == Some("build"))
    );
    let q = req(frame(
        "flow_lock",
        json!({
            "op":"enqueue", "name":"gwd-release", "run_id":"r-k3q7xm2abc",
            "settle_secs":5, "queued_at_ms":1766361600000u64
        }),
    ))
    .unwrap();
    assert!(
        matches!(q.params, Params::FlowLock(p) if p.settle_secs == Some(5)
        && p.queued_at_ms == Some(1766361600000))
    );
    let q = req(frame("flow_locks", json!({}))).unwrap();
    assert!(matches!(q.params, Params::FlowLocks(_)));
    let ok = json!({"op":"acquire", "name":"x", "run_id":"r-k3q7xm2abc"});
    for bad in [
        frame("flow_lock", json!({})),
        frame("flow_lock", json!({"op":"acquire", "name":"x"})),
        frame(
            "flow_lock",
            json!({"op":1, "name":"x", "run_id":"r-k3q7xm2abc"}),
        ),
        frame("flow_lock", {
            let mut v = ok.clone();
            v["ttl_s"] = json!(-1);
            v
        }),
        frame("flow_lock", {
            let mut v = ok.clone();
            v["pid"] = json!("4242");
            v
        }),
        frame("flow_lock", {
            let mut v = ok.clone();
            v["state"] = json!("suspended");
            v
        }),
        frame("flow_locks", json!({"name":"x"})),
    ] {
        let r = rejected(bad);
        assert_eq!(r["id"], 7);
        assert_eq!(rpc_of(&r), "Failed");
        assert!(r["error"].get("code").is_none());
    }
}

#[test]
fn history_rpc_params_are_closed_and_name_the_session_and_both_sides() {
    assert!(strata_daemon::FEATURES.contains(&"session.history"));
    let frame = |method: &str, params: Value| json!({"id": 1, "method": method, "params": params});
    let q = req(frame("history_list", json!({"session":"s-abcdefgh"}))).unwrap();
    assert_eq!(
        q.params,
        Params::HistoryList(rpc::HistoryListParams {
            session: strata_types::SessionId::try_from("s-abcdefgh".to_string()).unwrap(),
            repo: None,
            reasons: vec![],
            path: None,
            limit: None,
            cursor: None,
        })
    );
    // The base is asked for by name: a forgotten `from` is not taken for it.
    let both = json!({"session":"s-abcdefgh","from":null,"to":7});
    let q = req(frame("history_diff", both)).unwrap();
    assert!(
        matches!(q.params, Params::HistoryDiff(ref p) if p.from.is_none() && p.paths.is_empty())
    );
    for bad in [
        frame("history_list", json!({})),
        frame("history_list", json!({"session":"PROJ-1"})),
        frame(
            "history_list",
            json!({"session":"s-abcdefgh","reasons":["rebase"]}),
        ),
        frame(
            "history_list",
            json!({"session":"s-abcdefgh","path":"../x"}),
        ),
        frame(
            "history_list",
            json!({"session":"s-abcdefgh","ticket":"PROJ-1"}),
        ),
        frame("history_show", json!({"session":"s-abcdefgh"})),
        frame(
            "history_show",
            json!({"session":"s-abcdefgh","checkpoint":-1}),
        ),
        frame("history_diff", json!({"session":"s-abcdefgh","to":7})),
        frame("history_diff", json!({"session":"s-abcdefgh","from":3})),
        frame(
            "history_diff",
            json!({"session":"s-abcdefgh","from":3,"to":7,"export":"/tmp/x"}),
        ),
    ] {
        assert_eq!(rpc_of(&rejected(bad.clone())), "Failed", "{bad}");
    }
}

#[test]
fn drain_accepts_only_the_lease_and_seal_shapes() {
    let accepted = [
        json!({ "on": true }),
        json!({ "on": true, "ttl_s": 120, "lease_id": "abc" }),
        json!({ "on": false, "lease_id": "abc" }),
        json!({ "on": false }),
        json!({ "seal": true, "lease_id": "abc", "then": "hold" }),
        json!({ "seal": true, "lease_id": "abc", "then": "stop" }),
        json!({ "seal": true, "lease_id": "abc", "then": "restart" }),
    ];
    for params in accepted {
        let q = req(json!({ "id": 7, "method": "drain", "params": params })).unwrap();
        assert!(matches!(q.params, Params::Drain(_)));
    }

    let refused = [
        json!({}),
        json!({ "enabled": true }),
        json!({ "on": true, "ttl": 120 }),
        json!({ "on": true, "seal": false }),
        json!({ "on": true, "ttl_s": -1 }),
        json!({ "on": true, "ttl_s": u64::from(u32::MAX) + 1 }),
        json!({ "seal": false, "lease_id": "abc", "then": "stop" }),
        json!({ "seal": true, "then": "stop" }),
        json!({ "seal": true, "lease_id": "abc" }),
        json!({ "seal": true, "lease_id": "abc", "then": "quit" }),
        json!({ "seal": true, "lease_id": "abc", "then": "hold", "ttl_s": 120 }),
        json!({ "seal": true, "lease_id": "abc", "then": "stop", "on": false }),
    ];
    for params in refused {
        let r = rejected(json!({ "id": 7, "method": "drain", "params": params }));
        assert_eq!(r["id"], 7);
        assert_eq!(rpc_of(&r), "Failed", "{params}");
    }
}

/// `new.agent`: `agent` is optional, nullable, and a plain string on the
/// wire (the handler validates the name); a non-string is a shape error.
#[test]
fn du_cancel_is_an_optional_bool() {
    let du = |p: Value| req(json!({ "id": 1, "method": "du", "params": p }));
    let of = |q: rpc::Request| match q.params {
        Params::Du(p) => (p.refresh, p.cancel),
        other => panic!("{other:?}"),
    };
    assert_eq!(of(du(json!({})).unwrap()), (false, false));
    assert_eq!(of(du(json!({ "cancel": true })).unwrap()), (false, true));
    let r = du(json!({ "cancel": "yes" }))
        .expect_err("a string is a shape error")
        .0;
    assert_eq!(rpc_of(&r), "Failed", "{r:#}");
}

#[test]
fn new_agent_is_an_optional_string() {
    let new = |p: Value| req(json!({ "id": 1, "method": "new", "params": p }));
    let agent_of = |q: rpc::Request| match q.params {
        Params::New(p) => p.agent,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        agent_of(new(json!({ "ticket": null, "repos": ["tool"] })).unwrap()),
        None
    );
    assert_eq!(
        agent_of(new(json!({ "ticket": null, "repos": ["tool"], "agent": null })).unwrap()),
        None
    );
    assert_eq!(
        agent_of(new(json!({ "ticket": null, "repos": ["tool"], "agent": "codex" })).unwrap()),
        Some("codex".into())
    );
    // Not validated here: the handler answers InvalidInput reason agent.
    assert_eq!(
        agent_of(new(json!({ "ticket": null, "repos": ["tool"], "agent": "bad name" })).unwrap()),
        Some("bad name".into())
    );
    let r = new(json!({ "ticket": null, "repos": ["tool"], "agent": 5 }))
        .expect_err("a number is a shape error")
        .0;
    assert_eq!(rpc_of(&r), "Failed", "{r:#}");
}

#[test]
fn new_no_seed_caches_is_an_optional_bool() {
    let new = |mut p: Value| {
        p["ticket"] = Value::Null;
        p["repos"] = json!(["tool"]);
        req(json!({ "id": 1, "method": "new", "params": p }))
    };
    let skips = |p: Value| match new(p).unwrap().params {
        Params::New(p) => p.no_seed_caches,
        other => panic!("{other:?}"),
    };
    assert!(!skips(json!({})), "an older CLI sends no such field");
    assert!(!skips(json!({ "no_seed_caches": false })));
    assert!(skips(json!({ "no_seed_caches": true })));
    for bad in [json!("true"), json!(1), Value::Null] {
        let r = new(json!({ "no_seed_caches": bad }))
            .expect_err("only a bool is a bool")
            .0;
        assert_eq!(rpc_of(&r), "Failed", "{bad}: {r:#}");
    }
}

#[test]
fn too_large_line_is_code_too_large() {
    // The real limit: one byte over MAX_FRAME, then a normal request.
    let mut big = vec![b'x'; MAX_FRAME + 1];
    big.push(b'\n');
    big.extend_from_slice(&serde_json::to_vec(&status_req(json!(1))).unwrap());
    big.push(b'\n');
    let mut r = Cursor::new(big);
    assert_eq!(rpc::read_frame(&mut r).unwrap(), Frame::TooLarge);
    assert!(matches!(rpc::read_frame(&mut r).unwrap(), Frame::Line(_)));
    assert_eq!(rpc::read_frame(&mut r).unwrap(), Frame::Eof);
    let reply = Reply::too_large(MAX_FRAME).0;
    assert_eq!(reply["error"]["code"], "TooLarge");
    assert!(reply["error"].get("rpc").is_none());
    // Exactly MAX_FRAME is accepted.
    let mut ok = vec![b'y'; MAX_FRAME];
    ok.push(b'\n');
    assert!(
        matches!(rpc::read_frame(&mut Cursor::new(ok)).unwrap(), Frame::Line(l) if l.len() == MAX_FRAME)
    );
}

// ---- What the envelope is not.

#[test]
fn no_auth_facade_observation() {
    for extra in ["scope", "token", "observed", "auth"] {
        let mut v = status_req(json!(1));
        v[extra] = json!("x");
        assert_eq!(rpc_of(&rejected(v)), "Failed", "{extra}");
    }
    // Plain json lines from the same uid are the whole connection.
    let e = echo_server(MAX_FRAME);
    let out = roundtrip(&e.sock, &[format!("{}\n", status_req(json!(1))).as_bytes()]);
    assert_eq!(out[0]["data"]["method"], "status");
}

#[test]
fn no_auth_reply_token() {
    let r = Reply::ok(&json!(1), json!({ "x": 1 })).0;
    let keys: Vec<&String> = r.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["data", "id", "ok"]);
}

#[test]
fn no_binary_frame() {
    // A short line is a frame; there is no 8192-byte fixed record.
    let mut r = Cursor::new(b"{}\n".to_vec());
    assert_eq!(
        rpc::read_frame(&mut r).unwrap(),
        Frame::Line(b"{}".to_vec())
    );
    let mut r = Cursor::new([vec![b'a'; 9000], b"\n".to_vec()].concat());
    assert!(matches!(rpc::read_frame(&mut r).unwrap(), Frame::Line(l) if l.len() == 9000));
}

#[test]
fn no_binary_reply_frame() {
    let line = Reply::ok(&json!(1), json!({})).to_line();
    assert_eq!(*line.last().unwrap(), b'\n');
    assert_eq!(line.iter().filter(|&&b| b == b'\n').count(), 1);
    assert!(serde_json::from_slice::<Value>(&line).is_ok());
}

#[test]
fn no_binary_tag_extension() {
    // Additions are serde fields; an unknown field is RPC Failed.
    let v = json!({ "id": 1, "method": "push", "params": { "repo": "tool", "tag": 1 } });
    assert_eq!(rpc_of(&rejected(v)), "Failed");
    assert_eq!(
        rpc_of(&parse_request(&[0x01, 0x02, 0x03]).unwrap_err().0),
        "Failed"
    );
}

#[test]
fn no_branch_page_frame() {
    // One request, one reply line, whatever its size.
    let e = echo_server(MAX_FRAME);
    let l1 = format!("{}\n", status_req(json!(1)));
    let l2 = format!("{}\n", status_req(json!(2)));
    let out = roundtrip(&e.sock, &[l1.as_bytes(), l2.as_bytes()]);
    assert_eq!(out.len(), 2);
    assert_eq!(out[0]["id"], 1);
    assert_eq!(out[1]["id"], 2);
}

#[test]
fn no_tcp_nodelay_auth() {
    let src = sources();
    for banned in ["TcpListener", "TcpStream", "set_nodelay", "TCP_NODELAY"] {
        assert!(!src.contains(banned), "{banned} in the daemon");
    }
}

#[test]
fn no_noise_window() {
    let src = sources().to_lowercase();
    for banned in ["noise", "ciphertext", "chacha", "x25519"] {
        assert!(!src.contains(banned), "{banned}");
    }
}

#[test]
fn no_nonce_record_limit() {
    // `FnOnce` is a closure bound, not a nonce.
    assert!(
        !sources()
            .replace("FnOnce", "")
            .to_lowercase()
            .contains("nonce")
    );
    assert!(!format!("{:?}", Code::TooLarge).contains("Record"));
    let reply = Reply::too_large(MAX_FRAME).0;
    assert_eq!(reply["error"]["code"], "TooLarge");
}

#[test]
fn no_encrypted_record() {
    // Requests and replies are readable json text in both directions.
    let e = echo_server(MAX_FRAME);
    let out = roundtrip(
        &e.sock,
        &[format!("{}\n", status_req(json!("q"))).as_bytes()],
    );
    assert_eq!(out[0]["ok"], true);
    assert!(!sources().to_lowercase().contains("encrypt"));
}

#[test]
fn no_tamper_replay_frame() {
    // The same line twice is two independent requests; no MAC, no replay
    // window.
    let a = req(status_req(json!(1))).unwrap();
    let b = req(status_req(json!(1))).unwrap();
    assert_eq!(a, b);
    assert!(!sources().to_lowercase().contains("hmac"));
}

#[test]
fn no_duplex_eof_fence() {
    // End of stream ends the connection; a trailing partial line is dropped.
    let mut r = Cursor::new(b"{\"id\":1".to_vec());
    assert_eq!(rpc::read_frame(&mut r).unwrap(), Frame::Eof);
    let mut out = Vec::new();
    let mut n = 0;
    rpc::serve_connection(
        &mut Cursor::new(Vec::new()),
        &mut out,
        MAX_FRAME,
        &mut |q| {
            n += 1;
            Reply::ok(&q.id, json!({}))
        },
    )
    .unwrap();
    assert_eq!(n, 0);
    assert!(out.is_empty());
}

#[test]
fn no_duplex_trailing_byte() {
    // Bytes after the last full line are not a protocol state; the full
    // lines before them are answered.
    let input = format!("{}\nxyz", status_req(json!(1)));
    let mut out = Vec::new();
    rpc::serve_connection(
        &mut Cursor::new(input.into_bytes()),
        &mut out,
        MAX_FRAME,
        &mut |q| Reply::ok(&q.id, json!({})),
    )
    .unwrap();
    assert_eq!(out.iter().filter(|&&b| b == b'\n').count(), 1);
}

#[test]
fn no_duplex_read_timeout() {
    // The server waits for the next line as long as the peer keeps the
    // connection open: no read timeout stage.
    let e = echo_server(MAX_FRAME);
    let s = UnixStream::connect(&e.sock).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let mut w = s.try_clone().unwrap();
    w.write_all(format!("{}\n", status_req(json!(9))).as_bytes())
        .unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["id"], 9);
    assert!(!sources().contains("set_read_timeout"));
}

#[test]
fn no_observed_prefix() {
    let mut line = b"observed:".to_vec();
    line.extend(serde_json::to_vec(&status_req(json!(1))).unwrap());
    assert_eq!(rpc_of(&parse_request(&line).unwrap_err().0), "Failed");
}

#[test]
fn no_observed_wrapping() {
    let v = json!({ "id": 1, "method": "status", "params": { "observed": status_req(json!(1)) } });
    assert_eq!(rpc_of(&rejected(v)), "Failed");
}

#[test]
fn no_zero_scope() {
    // An all-zero value is just an id.
    let q = req(status_req(json!(0))).unwrap();
    assert_eq!(q.id, 0);
    let q = req(status_req(json!("00000000000000000000000000000000"))).unwrap();
    assert_eq!(q.method, Method::Status);
}

#[test]
fn no_cleanup_tags() {
    let src = sources();
    for banned in ["Live", "Held", "Queued", "Gone"] {
        assert!(!src.contains(&format!("{banned} =")), "{banned} state byte");
    }
    assert!(Method::from_name("cleanup").is_none());
}

#[test]
fn no_traced_prefix_tag() {
    assert_eq!(
        rpc_of(&parse_request(b"\x00traced{}").unwrap_err().0),
        "Failed"
    );
}

#[test]
fn no_telemetry_beside_reply() {
    let e = echo_server(MAX_FRAME);
    let out = roundtrip(&e.sock, &[format!("{}\n", status_req(json!(1))).as_bytes()]);
    let keys: Vec<&String> = out[0].as_object().unwrap().keys().collect();
    assert_eq!(keys, ["data", "id", "ok"]);
}

#[test]
fn no_auth_observation_identity() {
    assert!(Method::from_name("observe").is_none());
    assert!(Method::from_name("worker").is_none());
    assert!(Method::from_name("status").is_some());
}

#[test]
fn no_auth_diagnostic_sink() {
    assert!(Method::from_name("diagnostics").is_none());
    assert!(!sources().contains("DiagnosticSink"));
}

#[test]
fn no_auth_traced_diagnostic() {
    // The connection is a plain unix stream.
    let e = echo_server(MAX_FRAME);
    let meta = std::fs::symlink_metadata(&e.sock).unwrap();
    use std::os::unix::fs::FileTypeExt;
    assert!(meta.file_type().is_socket());
}

#[test]
fn no_auth_traced_scope() {
    let r = Reply::error(&json!(1), &StrataError::new(Code::Busy, "b")).0;
    let keys: Vec<&String> = r.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["error", "id", "ok"]);
    let ek: Vec<&String> = r["error"].as_object().unwrap().keys().collect();
    assert_eq!(ek, ["code", "message"]);
}

/// The hook has exactly one removal route, and it cannot request discard.
#[test]
fn auto_close_never_discards() {
    let src = include_str!("../src/auto_close.rs");
    for banned in [
        "RemoveCall::Agent",
        "discard",
        "RemoveDiscard",
        "require_validated",
        "ConfirmToken",
        "remove(",
    ] {
        assert!(!src.contains(banned), "auto_close contains {banned}");
    }
    assert_eq!(src.matches("remove_session(").count(), 1);
    assert!(src.contains("remove_session(s, RemoveCall::AutoClose { upstream, by })"));
}

#[test]
fn features_lists_publish_auto_close() {
    assert!(strata_daemon::FEATURES.contains(&"publish.auto_close"));
    // PublishTarget keeps auto_close and still denies unknown sibling keys.
    let ok = strata_types::Config::parse(
        r#"
[paths]
root = "/tmp/strata-features-ac"
[repo.tool]
path = "/tmp/tool"
default_branch = "main"
deps_dirs = []
publish = { branch = "main", push = true, confirm = false, auto_close = true }
"#,
    );
    assert!(ok.is_ok(), "{ok:?}");
    let cfg = ok.unwrap();
    let tool = cfg.repos.keys().next().expect("tool");
    assert_eq!(cfg.repos[tool].publish.auto_close, Some(true));
    let bad = strata_types::Config::parse(
        r#"
[paths]
root = "/tmp/strata-features-ac"
[repo.tool]
path = "/tmp/tool"
default_branch = "main"
deps_dirs = []
publish = { branch = "main", push = true, confirm = false, auto_clse = true }
"#,
    );
    assert!(bad.is_err(), "unknown sibling key must fail");
}

/// FEATURES only grows: the strings shipped before keep their places, and
/// `daemon_status.activity` (the status-bar reply fields) comes right after
/// them, then `daemon_status.volume_name` (which volume `volume` measured),
/// `daemon.drain` and `new.fetch_skip` (new-lock §5: `NewWarning::FetchSkipped`
/// and the lock-free head step).
#[test]
fn features_keep_their_order_and_append_the_reply_capabilities() {
    let shipped = [
        "new.agent",
        "session.mark",
        "publish.auto_close",
        "session.ports",
        "status.upstream",
        "sync",
        "client.timeout",
        "old_tree.yield",
        "sync.cwd_guard",
        "deps.cwd_guard",
        "publish.message",
        "new.base",
        "rebase.quiet_scope",
        "config.reload",
    ];
    let features = strata_daemon::FEATURES;
    assert_eq!(&features[..shipped.len()], shipped, "{features:?}");
    assert_eq!(
        features.get(shipped.len()),
        Some(&"daemon_status.activity"),
        "{features:?}"
    );
    assert_eq!(
        features.get(shipped.len() + 1),
        Some(&"daemon_status.volume_name"),
        "{features:?}"
    );
    assert_eq!(
        features.get(shipped.len() + 2),
        Some(&"daemon.drain"),
        "{features:?}"
    );
    assert_eq!(
        features.get(shipped.len() + 3),
        Some(&"new.fetch_skip"),
        "{features:?}"
    );
    let handover = features
        .iter()
        .position(|f| *f == "daemon.handover")
        .unwrap();
    assert_eq!(
        features.get(handover + 1),
        Some(&"daemon.seal_check"),
        "{features:?}"
    );
    assert_eq!(
        features.get(handover + 2),
        Some(&"du.checkouts"),
        "{features:?}"
    );
    assert_eq!(
        features.get(handover + 3),
        Some(&"daemon.socket_activation"),
        "{features:?}"
    );
    assert_eq!(
        features.get(handover + 4),
        Some(&"daemon.hold_exit"),
        "{features:?}"
    );
    // Appended after 0.3.8: `measured_bytes` is the private size.
    let measured = features
        .iter()
        .position(|f| *f == "du.measured_private")
        .expect("du.measured_private");
    // Appended after 0.3.10: orphaned searches are stopped under a drain.
    assert_eq!(
        features.get(measured + 1),
        Some(&"daemon.request_stop"),
        "{features:?}"
    );
    assert_eq!(
        features.get(measured + 2),
        Some(&"webhook.emit"),
        "{features:?}"
    );
    assert_eq!(
        features.get(measured + 3),
        Some(&"flow.lock"),
        "{features:?}"
    );
    assert_eq!(
        features.get(measured + 4),
        Some(&"new.no_seed_caches"),
        "{features:?}"
    );
    assert_eq!(
        features.get(measured + 5),
        Some(&"flow.queue"),
        "{features:?}"
    );
    assert_eq!(
        features.get(measured + 6),
        Some(&"store.archive"),
        "{features:?}"
    );
    assert_eq!(
        features.get(measured + 7),
        Some(&"daemon_status.store_writer"),
        "{features:?}"
    );
    assert_eq!(
        features.get(measured + 8),
        Some(&"du.trash_on_request"),
        "{features:?}"
    );
    assert_eq!(
        features.get(measured + 9),
        Some(&"session.history"),
        "{features:?}"
    );
    assert_eq!(
        features.get(measured + 10),
        Some(&"daemon_status.stages"),
        "{features:?}"
    );
    assert_eq!(
        features.get(measured + 11),
        Some(&"snapshot"),
        "{features:?}"
    );
    assert_eq!(
        features.get(measured + 12),
        Some(&"publish.strict_plan"),
        "{features:?}"
    );
    assert_eq!(
        features.get(measured + 13),
        Some(&"session.fork"),
        "{features:?}"
    );
    assert_eq!(
        features.get(measured + 14),
        Some(&"session.compare"),
        "{features:?}"
    );
    assert_eq!(
        features.get(measured + 15),
        Some(&"session.merge"),
        "{features:?}"
    );
    assert_eq!(
        features.get(measured + 16),
        Some(&"daemon_status.catch_up"),
        "{features:?}"
    );
    assert_eq!(
        features.get(measured + 17),
        Some(&"daemon_status.webhooks"),
        "{features:?}"
    );
    assert_eq!(
        features.get(measured + 18),
        Some(&"daemon_status.runs"),
        "{features:?}"
    );
    assert_eq!(
        features.get(measured + 19),
        Some(&"gc.guarded"),
        "{features:?}"
    );
    assert_eq!(features.get(measured + 20), Some(&"publish.validate_group"));
    assert_eq!(features.get(measured + 21), Some(&"memory.read.v1"));
    assert_eq!(features.get(measured + 22), Some(&"memory.strict.v1"));
    assert_eq!(
        features.get(measured + 23),
        Some(&"webhook.flow_diagnostics")
    );
    assert_eq!(features.len(), measured + 24, "{features:?}");
    let mut seen = std::collections::BTreeSet::new();
    assert!(
        features.iter().all(|f| seen.insert(*f)),
        "no string twice: {features:?}"
    );
}

#[test]
fn guarded_gc_is_opt_in_and_strictly_typed() {
    for (params, expected) in [
        (json!({"repo": null}), false),
        (json!({"repo": "tool", "guarded": false}), false),
        (json!({"repo": null, "store": false, "guarded": true}), true),
    ] {
        let Params::Gc(p) = Params::parse(Method::Gc, params).unwrap() else {
            panic!("wrong method");
        };
        assert_eq!(p.guarded, expected);
        assert!(!p.store && !p.dry_run && !p.purge_now);
    }
    for bad in [
        json!({"repo": null, "guarded": 1}),
        json!({"repo": null, "guard": true}),
    ] {
        assert!(Params::parse(Method::Gc, bad).is_err());
    }
}

#[test]
fn confirm_is_not_channel_auth() {
    // A credential belongs to the action, not the connection: nothing in
    // the envelope or the socket carries one.
    let v = json!({ "id": 1, "method": "push", "params": { "repo": "tool" }, "confirm": "t" });
    assert_eq!(rpc_of(&rejected(v)), "Failed");
    assert!(!sources().contains("peer_cred"));
}

#[test]
fn same_machine_unix_socket() {
    let home = Path::new("/Users/someone");
    let dir = strata_daemon::config_dir_for_home(home);
    assert_eq!(
        dir,
        Path::new("/Users/someone/Library/Application Support/git-strata")
    );
    assert_eq!(strata_daemon::socket_path(&dir), dir.join("daemon.sock"));
    assert!(!sources().contains("daemonHost"));
}

#[test]
fn no_container_daemon_host() {
    let src = sources();
    assert!(!src.contains("LAYERFS_DAEMON_HOST"));
    assert!(!src.contains("127.0.0.1"));
    assert!(!src.contains("localhost"));
}

#[test]
fn readiness_is_socket_connect() {
    let dir = tempfile::Builder::new()
        .prefix("sd-")
        .tempdir_in("/tmp")
        .unwrap();
    let sock = dir.path().join("daemon.sock");
    assert!(!rpc::ready(&sock, Duration::from_millis(50)));
    let _l = UnixListener::bind(&sock).unwrap();
    assert!(rpc::ready(&sock, Duration::from_secs(1)));
}

#[test]
fn no_container_archive_of_the_binary() {
    let src = sources();
    for banned in ["tar::", "tar::Archive", "docker", "container"] {
        assert!(!src.contains(banned), "{banned}");
    }
}

#[test]
fn rpc_reject_variants() {
    assert_eq!(
        rpc_of(&Reply::rejected(&json!(1), RpcReject::Failed, "m").0),
        "Failed"
    );
    assert_eq!(
        rpc_of(&Reply::rejected(&json!(1), RpcReject::UnknownMethod, "m").0),
        "UnknownMethod"
    );
}

/// Review-3 T4: daemon.md §3's method inventory — the stated count, the
/// names and the read-only column — agrees with `Method::ALL`.
#[test]
fn daemon_md_method_table_matches_rpc() {
    let doc = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/modules/daemon.md"
    ))
    .unwrap();
    let marker = "除表里这 ";
    let at = doc.find(marker).expect("the method-count sentence");
    let rest = &doc[at + marker.len()..];
    let count: usize = rest[..rest.find(' ').unwrap()].parse().expect("a number");
    assert_eq!(count, Method::ALL.len(), "daemon.md states {count} methods");
    let table = &rest[rest.find("| method |").expect("the method table")..];
    let mut names = Vec::new();
    let mut ro = Vec::new();
    for line in table.lines().skip(2) {
        if !line.starts_with('|') {
            break;
        }
        let cells: Vec<&str> = line.split('|').map(str::trim).collect();
        let name = cells[1].trim_matches('`').to_string();
        if cells[cells.len() - 2] == "是" {
            ro.push(name.clone());
        }
        names.push(name);
    }
    let want: Vec<String> = Method::ALL.iter().map(|m| m.name().to_string()).collect();
    assert_eq!(names, want);
    let want_ro: Vec<String> = Method::ALL
        .iter()
        .filter(|m| m.is_read_only())
        .map(|m| m.name().to_string())
        .collect();
    assert_eq!(ro, want_ro);
}

#[test]
fn c1_client_floor_accepts_unannounced_clients_and_refuses_before_dispatch() {
    let lines = [
        None,
        Some("0.3.3"),
        Some("0.10.0"),
        Some("0.3.2"),
        Some("bad"),
    ];
    let mut bytes = Vec::new();
    for (id, client) in lines.iter().enumerate() {
        let mut q = status_req(json!(id));
        if let Some(version) = client {
            q["client"] = json!(version);
        }
        writeln!(&mut bytes, "{q}").unwrap();
    }
    let mut output = Vec::new();
    let mut admitted = vec![];
    rpc::serve_connection(&mut Cursor::new(bytes), &mut output, 4096, &mut |r| {
        admitted.push(r.id.clone());
        Reply::ok(&r.id, json!({}))
    })
    .unwrap();
    let replies: Vec<Value> = String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(admitted, [json!(0), json!(1), json!(2)]);
    assert_eq!(replies[3]["id"], 3);
    assert_eq!(replies[3]["error"]["code"], "InvalidInput");
    assert_eq!(replies[3]["error"]["detail"]["reason"], "client_too_old");
    assert_eq!(replies[3]["error"]["detail"]["min_client"], "0.3.3");
    assert_eq!(rpc_of(&replies[4]), "Failed");
    assert!(strata_daemon::FEATURES.contains(&"envelope.client"));
}

#[test]
fn u3_predispatch_handover_refusal_has_the_shipped_busy_shape() {
    let reply = Reply::error(
        &json!("42"),
        &StrataError::upgrading("handover-17", "park", 2000),
    )
    .0;
    assert_eq!(reply["id"], "42");
    assert_eq!(reply["error"]["code"], "Busy");
    assert_eq!(
        reply["error"]["detail"],
        json!({"reason":"upgrading","retry_safe":true,
            "retry_after_ms":2000,"handover_id":"handover-17","phase":"park"})
    );
}

#[test]
fn c1_version_floor_orders_prereleases_and_ignores_build_metadata() {
    for version in ["0.3.3+build.007", "0.10.0-rc.1"] {
        let mut q = status_req(json!(7));
        q["client"] = json!(version);
        req(q).unwrap();
    }
    let mut q = status_req(json!(7));
    q["client"] = json!("0.3.3-rc.1");
    assert_eq!(
        rejected(q.clone())["error"]["detail"]["reason"],
        "client_too_old"
    );
    for bad in [
        Value::Null,
        json!(3),
        json!("0.3.0-a..b"),
        json!("0.4.0-01"),
        json!("0.4.0+"),
    ] {
        q["client"] = bad;
        assert_eq!(rpc_of(&rejected(q.clone())), "Failed");
    }
}
