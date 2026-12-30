//! Read-only project memory with a temporary HOME and local repos.
mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use strata_daemon::memory::{self, format, vault};
use strata_daemon::startup::Core;
use strata_types::SessionId;
use support::doctor::rn;
use support::live::Live;
use support::tree::Tree;
use support::{FakeDaemon, Home, Run};

const FIRST: &str = "plan-abcdefgh";
const SECOND: &str = "plan-bcdefghi";
const THIRD: &str = "plan-cdefghij";

fn seed(core: &Core, session: &SessionId, name: &str) -> (PathBuf, String, u64) {
    seed_at(
        core,
        session,
        name,
        &[
            (FIRST, 42_000, format::Outcome::Pushed),
            (SECOND, 9000, format::Outcome::Pushed),
        ],
    )
}

fn seed_at(
    core: &Core,
    session: &SessionId,
    name: &str,
    records: &[(&str, u64, format::Outcome)],
) -> (PathBuf, String, u64) {
    let repo = rn(name);
    let binding = memory::read(core, session, None, Some(&repo), |_, binding| {
        binding.clone()
    })
    .unwrap()
    .remove(&repo)
    .unwrap()
    .unwrap();
    let plan_repo = serde_json::from_value(json!({
        "repo":repo,"batches":[],
        "target":{"branch":"main","base":"1".repeat(40),"base_tree":"d".repeat(40),"origin":"2".repeat(40)},
        "tree":"c".repeat(40),"diff":[{"path":"private-filename"}],
        "message":{"source":"flag","text":"private-message"},"rules":{}
    })).unwrap();
    for &(plan, millis, outcome) in records {
        let entry = format::project(
            &binding,
            &plan_repo,
            &format::Evidence {
                run: &"r-abcdefghij".to_owned().try_into().unwrap(),
                plan: &plan.to_owned().try_into().unwrap(),
                round: 1,
                scope: "private-scope",
                inputs: &"b".repeat(64).try_into().unwrap(),
                commit: &"e".repeat(40).try_into().unwrap(),
                outcome,
                completed_at: SystemTime::UNIX_EPOCH + Duration::from_millis(millis),
            },
        )
        .unwrap();
        assert!(vault::publish_for_test(core, &repo, entry, |_| Ok(())).unwrap());
    }
    let edition = vault::read(core, &repo, &binding).unwrap().unwrap();
    let root = core
        .store
        .root()
        .join("memory/v1/repos")
        .join(binding.key());
    (root, edition.revision().to_owned(), edition.bytes())
}

#[track_caller]
fn clean(run: &Run) -> Value {
    let data = run.ok();
    assert_eq!(run.env(), json!({"ok":true,"data":data,"error":null}));
    assert!(run.stderr.is_empty(), "{run:?}");
    for marker in [
        "private-",
        "plan-abcdefgh",
        "r-abcdefghij",
        "Strict flow result",
        "pending_proposals",
        "source_hash",
    ] {
        assert!(!run.stdout.contains(marker), "{marker}");
    }
    data
}

#[track_caller]
fn refusal(run: Run, code: &str, reason: &str) {
    assert_eq!(run.err_code(), code, "{run:?}");
    assert_eq!(run.reason(), reason, "{run:?}");
    assert_eq!(run.env()["data"], json!({}));
    assert!(run.stderr.is_empty());
    assert!(!run.stdout.contains("private-"));
}

#[test]
fn ordered_ready_and_empty_rows_are_read_only_and_command_specific() {
    let lv = Live::new(&["web", "api", "sibling"], &[("src/file", b"fixture")]);
    lv.serve_scripted(vec![], |core, prompts| {
        let id = lv.new_session("private-ticket", "web,api");
        let ws = lv.ws(&id, "api").join("src");
        let (dir, revision, bytes) = seed(core, &id, "web");
        let path = dir.join("editions").join(&revision).join("bundle");
        assert!(path.join("index.md").is_file());

        // A normal session command would include this unrelated proposal.
        let pending = strata_store::NewProposal {
            repo: rn("sibling"), origin: None, from_head: None,
            from: "1".repeat(64).try_into().unwrap(), from_inputs: "2".repeat(64),
            to: "3".repeat(64).try_into().unwrap(), to_inputs: "4".repeat(64),
            tree: Some("a".repeat(40).try_into().unwrap()),
            head: Some("b".repeat(40).try_into().unwrap()),
        };
        core.store.record_proposal(&pending, None, SystemTime::now()).unwrap().unwrap();
        assert_eq!(git_strata::ro::pending_proposals(&core.config, &id).len(), 1);
        let agents = lv.home.path().join(".agents/skills/git-strata");
        fs::create_dir_all(&agents).unwrap();
        fs::write(agents.join("SKILL.md"), "private-local-edit").unwrap();
        let before = Tree::of(&lv.root.join("memory"));
        let global = Tree::of(&lv.home.path().join(".agents"));
        let syncs = core.store.sync_counts();
        lv.requests.lock().unwrap().clear();
        let ready = json!({"repo":"web","state":"ready","revision":revision,"path":path});
        let empty = json!({"repo":"api","state":"empty","revision":null,"path":null});
        // Hold both the session queue and the vault's writer lock. Discovery
        // has no place in either and must still return the ready edition.
        let lock = fs::File::open(dir.join(".lock")).unwrap();
        lock.try_lock().unwrap();
        let all = core.locks.with_sessions(std::slice::from_ref(&id), || {
            Ok(clean(&lv.run_in(&ws, &["memory", "path"])))
        }).unwrap();
        assert_eq!(all, json!({"repos":[empty,ready]}));
        assert_eq!(lv.requests.lock().unwrap().as_slice(), ["daemon_status","memory_resolve"]);
        assert_eq!(clean(&lv.run_in(&ws, &["memory","path","--repo","web"])),
            json!({"repos":[ready]}));
        let status = clean(&lv.run(&["memory","status","--session","private-ticket"]));
        assert_eq!(status, json!({"repos":[
            {"repo":"api","state":"empty","revision":null,"reason":null,"entries":0,"bytes":0,
             "oldest_at":null,"newest_at":null,"max_entries":256,"max_bytes":268435456},
            {"repo":"web","state":"ready","revision":revision,"reason":null,"entries":2,"bytes":bytes,
             "oldest_at":"1970-01-01T00:00:09Z","newest_at":"1970-01-01T00:00:42Z",
             "max_entries":256,"max_bytes":268435456}
        ]}));
        assert_eq!(clean(&lv.run(&["memory","status","--session",id.as_str(),"--repo","web"])),
            json!({"repos":[status["repos"][1]]}));
        assert_eq!(core.store.sync_counts(), syncs);
        before.assert_same(&lv.root.join("memory"));
        global.assert_same(&lv.home.path().join(".agents"));
        assert!(prompts.shown().is_empty());
    });
}

#[test]
fn unavailable_rows_keep_healthy_siblings_and_hide_damaged_contents() {
    let lv = Live::new(&["api", "web"], &[("a", b"file")]);
    lv.serve(|core| {
        let id = lv.new_session("private-damaged", "api,web");
        let ws = lv.ws(&id, "web");
        let (api, _, _) = seed(core, &id, "api");
        let (web, revision, _) = seed(core, &id, "web");
        fs::write(api.join("CURRENT"), "private-corrupt-pointer").unwrap();
        let before = Tree::of(&lv.root.join("memory"));
        let paths = clean(&lv.run_in(&ws, &["memory","path"]));
        assert_eq!(paths, json!({"repos":[
            {"repo":"api","state":"unavailable","revision":null,"path":null,"reason":"memory_manifest"},
            {"repo":"web","state":"ready","revision":revision,
             "path":web.join("editions").join(&revision).join("bundle")}
        ]}));
        let status = clean(&lv.run_in(&ws, &["memory","status","--repo","api"]));
        assert_eq!(status, json!({"repos":[
            {"repo":"api","state":"unavailable","revision":null,"entries":null,"bytes":null,
             "oldest_at":null,"newest_at":null,"max_entries":256,"max_bytes":268435456,
             "reason":"memory_manifest"}
        ]}));
        before.assert_same(&lv.root.join("memory"));
    });
}

#[test]
fn only_the_live_tracked_workspace_or_a_unique_external_selector_can_discover() {
    let lv = Live::new(&["tool", "sibling"], &[("a", b"fixture")]);
    lv.serve(|_| {
        let id = lv.new_session("private-ticket", "tool");
        let other = lv.new_session("private-ticket", "tool");
        let ws = lv.ws(&id, "tool");
        let stale = ws.with_file_name(".strata-tmp-move-tool-2");
        fs::create_dir(&stale).unwrap();
        refusal(
            lv.run_in(&lv.main("tool"), &["memory", "path"]),
            "NoSuchSession",
            "memory_session",
        );
        refusal(
            lv.run(&["memory", "status", "--session", "private-ticket"]),
            "AmbiguousMatch",
            "memory_session",
        );
        refusal(
            lv.run(&["memory", "path", "--session", "private-absent"]),
            "NoSuchSession",
            "memory_session",
        );
        refusal(
            lv.run_in(&stale, &["memory", "path", "--session", other.as_str()]),
            "NoSuchSession",
            "stale_cwd",
        );
        for (cwd, selector) in [(&ws, other.as_str()), (&lv.ws(&id, "sibling"), id.as_str())] {
            refusal(
                lv.run_in(cwd, &["memory", "status", "--session", selector]),
                "InvalidInput",
                "memory_scope",
            );
        }
        let denied = |repo| lv.run_in(&ws, &["memory", "path", "--repo", repo]);
        let sibling = denied("sibling");
        assert_eq!(sibling.env(), denied("private-missing").env());
        refusal(sibling, "InvalidInput", "memory_scope");
        refusal(denied("../private-key"), "InvalidInput", "memory_scope");
        let out = clean(&lv.run_in(&ws, &["memory", "path", "--session", id.as_str()]));
        assert_eq!(
            out,
            json!({"repos":[{"repo":"tool","state":"empty","revision":null,"path":null}]})
        );
        assert!(!lv.root.join("memory").exists());
    });
}

#[test]
fn discovery_never_connects_to_an_activation_socket_without_a_running_instance() {
    let home = Home::new();
    let daemon = FakeDaemon::start(&home.socket(), |_| Value::Null);
    let before = Tree::of(home.path());
    for command in ["path", "status", "lint"] {
        refusal(
            home.run(&["memory", command, "--session", "private-ticket"]),
            "Busy",
            "daemon_down",
        );
    }
    refusal(
        home.run(&[
            "memory",
            "query",
            "--session",
            "private-ticket",
            "private-text",
        ]),
        "Busy",
        "daemon_down",
    );
    refusal(
        home.run(&["memory", "private-unknown"]),
        "InvalidInput",
        "unknown_command",
    );
    refusal(
        home.run(&["memory", "path", "--private-flag"]),
        "InvalidInput",
        "args",
    );
    refusal(
        home.run(&["memory", "status", "--repo", "one", "--repo", "two"]),
        "InvalidInput",
        "args",
    );
    assert_eq!(daemon.connections(), 0);
    before.assert_same(home.path());
}

#[test]
fn edited_config_cannot_redirect_discovery_before_or_during_resolution() {
    let lv = Live::new(&["tool"], &[("a", b"fixture")]);
    lv.serve(|_| {
        let id = lv.new_session("private-ticket", "tool");
        let config = lv.home.config_dir().join("config.toml");
        let text = fs::read_to_string(&config).unwrap();
        let redirect = lv.sb.join("private-other-root");
        let edit = text.replace(lv.root.to_str().unwrap(), redirect.to_str().unwrap());
        let read = || lv.run(&["memory", "path", "--session", id.as_str()]);
        lv.requests.lock().unwrap().clear();
        fs::write(&config, &edit).unwrap();
        refusal(read(), "Drift", "memory_changed");
        assert_eq!(lv.requests.lock().unwrap().as_slice(), ["daemon_status"]);
        fs::write(&config, text).unwrap();
        lv.on_request.lock().unwrap().push((
            "memory_resolve".into(),
            Box::new(move |_| {
                fs::write(config, edit).unwrap();
            }),
        ));
        refusal(read(), "Drift", "memory_changed");
        assert!(!redirect.exists());
        assert!(!lv.root.join("memory").exists());
    });
}

#[test]
fn discovery_rejects_changed_catalogs_partial_membership_and_untrusted_descriptors() {
    use strata_client::{Kind, call};
    use support::doctor::{fake_in_turn, hold_lock};

    let lv = Live::new(&["tool"], &[("a", b"fixture")]);
    let (id, reply) = lv.serve(|core| {
        let id = lv.new_session("private-ticket", "tool");
        seed(core, &id, "tool");
        let data = call(
            &lv.home.socket(),
            "memory_resolve",
            json!({"session":id}),
            Kind::Read,
        )
        .unwrap();
        (id, data)
    });
    let _held = hold_lock(&lv.home);
    let run = |mut data: Value, cmd: &str| {
        let probe =
            json!({"config":{"generation":reply["generation"], "hash":reply["source_hash"]}});
        // A newer peer may have extra fields. No free text can become output.
        data["extra"] = json!("private-diagnostic");
        let peer = fake_in_turn(&lv.home, move |n| {
            Some(if n == 0 { probe.clone() } else { data.clone() })
        });
        let run = lv.run(&["memory", cmd, "--session", id.as_str()]);
        assert_eq!(peer.operations().len(), 1);
        run
    };
    let mut additive = reply.clone();
    additive["repos"][0]["extra"] = json!("private-content");
    let status = clean(&run(additive, "status"));
    assert!(status["repos"][0].get("path").is_none());
    for (field, value) in [
        ("generation", json!(77)),
        ("source_hash", json!("a".repeat(64))),
        ("repos", json!([])),
        ("repos", json!([reply["repos"][0], reply["repos"][0]])),
    ] {
        let mut changed = reply.clone();
        changed[field] = value;
        refusal(run(changed, "path"), "Drift", "memory_changed");
    }
    for (field, value) in [
        ("repo", json!("private-foreign")),
        ("state", json!("private-reason")),
        ("oldest_at", json!("private-date")),
        ("entries", json!(257)),
        ("reason", json!("private-message")),
    ] {
        let mut changed = reply.clone();
        changed["repos"][0][field] = value;
        refusal(run(changed, "status"), "Drift", "memory_changed");
    }
    let path = reply["repos"][0]["path"].as_str().unwrap();
    let revision = reply["repos"][0]["revision"].as_str().unwrap();
    for bad in [
        "/private-location".to_owned(),
        path.replace(revision, &"0".repeat(64)),
        path.replace("/editions/", "/./editions/"),
        path.replace("/bundle", "/private-note"),
    ] {
        let mut changed = reply.clone();
        changed["repos"][0]["path"] = json!(bad);
        refusal(run(changed, "path"), "InvalidInput", "memory_root");
    }
}

#[test]
fn the_discovery_deadline_covers_the_probe_without_an_extra_diagnostic_call() {
    let home = Home::new();
    let _held = support::doctor::hold_lock(&home);
    let peer = FakeDaemon::start(&home.socket(), |_| {
        std::thread::sleep(Duration::from_millis(400));
        Value::Null
    });
    refusal(
        home.run(&["memory", "status", "--timeout", "0.15"]),
        "TooLarge",
        "memory_read_limit",
    );
    assert_eq!(peer.requests().len(), 1);
    assert!(peer.operations().is_empty());
}

#[test]
fn invalid_searches_are_private_and_rejected_before_discovery() {
    use std::os::unix::ffi::OsStrExt;
    let home = Home::new();
    let _held = support::doctor::hold_lock(&home);
    let peer = FakeDaemon::start(&home.socket(), |_| Value::Null);
    let before = Tree::of(home.path());
    let mut raw = home.cmd(&["memory", "query", "--"]);
    raw.arg(std::ffi::OsStr::from_bytes(b"private-\xff"));
    refusal(
        Run::from(raw.output().unwrap()),
        "InvalidInput",
        "memory_query",
    );
    for term in ["", " \t\u{3000}", &"é".repeat(257), &"a".repeat(513)] {
        refusal(
            home.run(&["memory", "query", "--", term]),
            "InvalidInput",
            "memory_query",
        );
    }
    for n in [
        "0",
        "-1",
        "21",
        "1.5",
        "private-limit",
        "999999999999999999999",
    ] {
        refusal(
            home.run(&["memory", "query", "--limit", n, "private-term"]),
            "InvalidInput",
            "memory_query",
        );
    }
    assert_eq!(peer.connections(), 0);
    before.assert_same(home.path());
}

#[test]
fn local_search_matches_only_title_and_body_and_keeps_empty_audits() {
    let lv = Live::new(&["api", "web", "sibling"], &[("file", b"private-fixture")]);
    lv.serve_scripted(vec![], |core, prompts| {
        let id = lv.new_session("private-ticket", "api,web");
        let ws = lv.ws(&id, "web");
        let empty = json!({"repo":"api","state":"empty","revision":null,"hits":[]});
        let none = lv.run_in(&ws, &["memory", "query", "--repo", "api", "pushed"]);
        assert_eq!(none.ok(), json!({"repos":[empty]}));
        let empty_audit = json!({
            "repo":"api","state":"empty","revision":null,"passed":true,"counts":{}
        });
        assert_eq!(
            lv.run_in(&ws, &["memory", "lint", "--repo", "api"]).ok(),
            json!({"repos":[empty_audit]})
        );
        assert!(!lv.root.join("memory").exists());
        for command in [&["query", "private-query"][..], &["lint"][..]] {
            let run =
                |name| lv.run_in(&ws, &[&["memory"][..], command, &["--repo", name]].concat());
            assert_eq!(run("sibling").env(), run("private-unknown").env());
            refusal(run("sibling"), "InvalidInput", "memory_scope");
        }
        let (dir, revision, _) = seed(core, &id, "web");
        let lock = fs::File::open(dir.join(".lock")).unwrap();
        lock.try_lock().unwrap();
        let before = Tree::of(&lv.root.join("memory"));
        let syncs = core.store.sync_counts();
        lv.requests.lock().unwrap().clear();
        let data = clean(&lv.run(&["memory", "lint", "--session", "private-ticket"]));
        let ready = json!({
            "repo":"web","state":"ready","revision":revision,"passed":true,"counts":{}
        });
        assert_eq!(data, json!({"repos":[empty_audit, ready]}));
        assert_eq!(
            *lv.requests.lock().unwrap(),
            [
                "daemon_status",
                "memory_resolve",
                "daemon_status",
                "memory_resolve"
            ]
        );
        let no_hits = json!({"repo":"web","state":"ready","revision":revision,"hits":[]});
        for term in [
            "--repo",
            "-n",
            ".*",
            "pu[sh]",
            "pushed absent",
            "源",
            "required",
            "generated",
            "x-strata",
            "urn:git",
            &"é".repeat(256),
        ] {
            let run = lv.run_in(&ws, &["memory", "query", "--limit", "20", "--", term]);
            assert_eq!(clean(&run), json!({"repos":[empty, no_hits]}));
        }
        let run = lv.run_in(&ws, &["memory", "query", "PUsheD\u{3000}oRIgin.\nRECORD"]);
        let data = run.ok();
        assert_eq!(data["repos"][0], empty);
        let hits = data["repos"][1]["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0]["completed_at"], "1970-01-01T00:00:42Z");
        assert_eq!(hits[1]["completed_at"], "1970-01-01T00:00:09Z");
        for hit in hits {
            let id = hit["id"].as_str().unwrap();
            assert!(strata_types::BlobId::try_from(id.to_owned()).is_ok());
            assert_eq!(hit["path"], format!("wiki/sources/{id}.md"));
            assert_eq!(hit["outcome"], "pushed");
            let excerpt = hit["excerpt"].as_str().unwrap();
            assert!(excerpt.len() <= 512 && excerpt.contains("reached origin"));
            assert_eq!(hit.as_object().unwrap().len(), 5);
        }
        assert!(run.stderr.is_empty());
        for marker in [
            "private-",
            "r-abcdefghij",
            FIRST,
            "PUsheD",
            "pending_proposals",
            "resource:",
            dir.to_str().unwrap(),
        ] {
            assert!(!run.stdout.contains(marker), "{marker}");
        }
        assert!(prompts.shown().is_empty());
        assert_eq!(syncs, core.store.sync_counts());
        before.assert_same(&lv.root.join("memory"));
    });
}

#[test]
fn limit_is_global_before_grouping_and_ties_use_repo_then_id() {
    use format::Outcome::{Committed, Pushed};
    let lv = Live::new(&["web", "api", "docs"], &[("a", b"one")]);
    lv.serve(|core| {
        let id = lv.new_session("T", "web,api,docs");
        seed_at(
            core,
            &id,
            "api",
            &[
                (FIRST, 42_000, Pushed),
                (SECOND, 42_000, Pushed),
                (THIRD, 1000, Committed),
            ],
        );
        seed_at(
            core,
            &id,
            "web",
            &[
                (FIRST, 42_000, Pushed),
                (SECOND, 42_100, Committed),
                (THIRD, 2000, Committed),
            ],
        );
        let ws = lv.ws(&id, "api");
        let before = Tree::of(&lv.root.join("memory"));
        let query = |args: &[&str]| {
            lv.run_in(&ws, &[&["memory", "query", "strict"][..], args].concat())
                .ok()["repos"]
                .clone()
        };
        let rows = query(&[]);
        assert_eq!(rows.as_array().unwrap().len(), 3);
        assert_eq!(rows[0]["repo"], "api");
        assert_eq!(rows[1]["repo"], "docs");
        assert_eq!(rows[2]["repo"], "web");
        let api = &rows[0]["hits"];
        let web = &rows[2]["hits"];
        assert_eq!(api.as_array().unwrap().len(), 2);
        assert!(api[0]["id"].as_str() < api[1]["id"].as_str());
        assert_eq!(web.as_array().unwrap().len(), 3);
        assert_eq!(web[0]["outcome"], "committed");
        assert_eq!(web[1]["outcome"], "pushed");
        assert_eq!(web[2]["outcome"], "committed");
        assert_eq!(query(&["--limit", "1"])[2]["hits"], json!([web[0]]));
        let two = query(&["--limit", "2"]);
        assert_eq!(two[0]["hits"], json!([api[0]]));
        assert_eq!(two[1]["hits"], json!([]));
        assert_eq!(two[2]["hits"], json!([web[0]]));
        assert_eq!(
            query(&["--repo", "api", "--limit", "20"])[0]["hits"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        before.assert_same(&lv.root.join("memory"));
    });
}

#[test]
fn a_damaged_index_fails_both_explicit_reads_with_safe_partial_rows() {
    let lv = Live::new(&["api", "web"], &[("a", b"fixture")]);
    lv.serve(|core| {
        let id = lv.new_session("private-ticket", "api,web");
        let (dir, rev, _) = seed(core, &id, "api");
        seed(core, &id, "web");
        let index = dir.join("editions").join(&rev).join("bundle/index.md");
        fs::set_permissions(&index, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&index, "[private-index](../../private-link)\n").unwrap();
        fs::set_permissions(&index, fs::Permissions::from_mode(0o400)).unwrap();
        let before = Tree::of(&lv.root.join("memory"));
        for (args, reason) in [
            (
                &["memory", "query", "strict"][..],
                "memory_query_incomplete",
            ),
            (&["memory", "lint"][..], "memory_lint"),
        ] {
            let run = lv.run_in(&lv.ws(&id, "web"), args);
            assert_eq!(run.err_code(), "CheckFailed");
            assert_eq!(run.reason(), reason);
            assert!(run.stderr.is_empty());
            for marker in ["private-", dir.to_str().unwrap(), &rev, FIRST] {
                assert!(!run.stdout.contains(marker), "{marker}");
            }
            let rows = &run.env()["data"]["repos"];
            assert_eq!(rows.as_array().unwrap().len(), 2);
            let mut bad = json!({
                "repo":"api","state":"unavailable","revision":null,"reason":"memory_manifest"
            });
            if args[1] == "lint" {
                bad["passed"] = json!(false);
                bad["counts"] = json!({"memory_manifest":1});
                assert_eq!(rows[1]["passed"], true);
            } else {
                bad["hits"] = json!([]);
                assert_eq!(rows[1]["hits"].as_array().unwrap().len(), 2);
            }
            assert_eq!(rows[0], bad);
            assert_eq!(rows[1]["repo"], "web");
        }
        before.assert_same(&lv.root.join("memory"));
    });
}

#[test]
fn a_second_resolution_discards_a_rotated_edition() {
    let lv = Live::new(&["api"], &[("a", b"fixture")]);
    lv.serve(|core| {
        let id = lv.new_session("private-ticket", "api");
        seed_at(
            core,
            &id,
            "api",
            &[(FIRST, 42_000, format::Outcome::Pushed)],
        );
        let next = id.clone();
        let mut hooks = lv.on_request.lock().unwrap();
        hooks.push(("memory_resolve".into(), Box::new(|_| {})));
        hooks.push((
            "memory_resolve".into(),
            Box::new(move |core| {
                seed_at(
                    core,
                    &next,
                    "api",
                    &[(SECOND, 45_000, format::Outcome::Committed)],
                );
            }),
        ));
        drop(hooks);
        refusal(
            lv.run(&["memory", "query", "strict", "--session", id.as_str()]),
            "Drift",
            "memory_changed",
        );
        assert!(lv.on_request.lock().unwrap().is_empty());
    });
}

#[test]
fn a_ready_reply_cannot_make_the_cli_search_an_unverified_bundle_or_send_terms() {
    use support::doctor::{fake_in_turn, hold_lock};
    let lv = Live::new(&["api"], &[("a", b"fixture")]);
    let (id, data, index) = lv.serve(|core| {
        let id = lv.new_session("private-ticket", "api");
        let (dir, rev, _) = seed(core, &id, "api");
        let data = strata_client::call(
            &lv.home.socket(),
            "memory_resolve",
            json!({"session":id}),
            strata_client::Kind::Read,
        )
        .unwrap();
        (
            id,
            data,
            dir.join("editions")
                .join(rev)
                .join("bundle/wiki/sources/index.md"),
        )
    });
    let _held = hold_lock(&lv.home);
    let serve = |reply: Value| {
        let status =
            json!({"config":{"generation":reply["generation"],"hash":reply["source_hash"]}});
        fake_in_turn(&lv.home, move |n| {
            Some(if n % 2 == 0 {
                status.clone()
            } else {
                reply.clone()
            })
        })
    };
    let peer = serve(data.clone());
    let query = [
        "memory",
        "query",
        "--session",
        "private-ticket",
        "--",
        "private-query",
    ];
    let run = lv.run(&query);
    assert_eq!(clean(&run)["repos"][0]["hits"], json!([]));
    fs::set_permissions(&index, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&index, "private-query\n[private-link](../private-file)").unwrap();
    fs::set_permissions(&index, fs::Permissions::from_mode(0o400)).unwrap();
    let before = Tree::of(&lv.root.join("memory"));
    for args in [
        &query[..],
        &["memory", "lint", "--session", "private-ticket"],
    ] {
        let run = lv.run(args);
        assert_eq!(run.err_code(), "CheckFailed");
        assert_eq!(run.env()["data"]["repos"][0]["reason"], "memory_manifest");
        assert!(run.stderr.is_empty() && !run.stdout.contains("private-"));
    }
    let requests = peer.requests();
    assert_eq!(requests.len(), 12);
    for [probe, request] in requests.as_chunks::<2>().0 {
        assert_eq!(probe["method"], "daemon_status");
        assert_eq!(request["method"], "memory_resolve");
        assert_eq!(
            request["params"],
            json!({"session":id,"repo":null,"cwd":null})
        );
        assert!(request.get("request_id").is_none());
    }
    assert!(!json!(requests).to_string().contains("private-"));
    drop(peer);
    // Even a well-shaped descriptor must match before the damaged index
    // can be opened. No result from the other key or revision is usable.
    let path = data["repos"][0]["path"].as_str().unwrap();
    let other = "0".repeat(64);
    let mut foreign = data.clone();
    let key = path
        .split("/repos/")
        .nth(1)
        .unwrap()
        .split('/')
        .next()
        .unwrap();
    foreign["repos"][0]["path"] = json!(path.replace(key, &other));
    let peer = serve(foreign);
    refusal(lv.run(&query), "Drift", "memory_identity");
    drop(peer);
    let mut stale = data.clone();
    let revision = data["repos"][0]["revision"].as_str().unwrap();
    stale["repos"][0]["path"] = json!(path.replace(revision, &other));
    stale["repos"][0]["revision"] = json!(other);
    let _peer = serve(stale);
    refusal(lv.run(&query), "Drift", "memory_changed");
    before.assert_same(&lv.root.join("memory"));
}

#[test]
fn offline_doctor_checks_only_requested_vaults_and_preserves_cleanup_evidence() {
    use support::doctor::{assert_check, assert_no_command, check, fake, find};
    let lv = Live::new(&["api", "web"], &[("a", b"fixture")]);
    let (id, api, rev, web) = lv.serve(|core| {
        let id = lv.new_session("T-1", "api,web");
        let (api, rev, _) = seed(core, &id, "api");
        let (web, _, _) = seed(core, &id, "web");
        (id, api, rev, web)
    });
    support::doctor::await_unlocked(&lv.home);
    let activation = fake(&lv.home, json!({}));
    let doctor = |args: &[&str]| {
        let before = Tree::of(&lv.root.join("memory"));
        let run = lv.run(&[&["doctor", "--json"][..], args].concat());
        let d = run.ok();
        for marker in [
            "private-",
            api.file_name().unwrap().to_str().unwrap(),
            &rev,
            "Strict flow result",
        ] {
            assert!(!run.stdout.contains(marker));
        }
        assert!(run.stderr.is_empty());
        before.assert_same(&lv.root.join("memory"));
        d
    };
    let lock = fs::File::open(api.join(".lock")).unwrap();
    lock.try_lock().unwrap();
    fs::write(web.join("CURRENT"), "private-pointer").unwrap();
    assert!(find(&doctor(&[]), "repo:web/memory").is_none());
    let filtered = doctor(&["--session", id.as_str(), "--repo", "api"]);
    assert_check(&filtered, "repo:api/memory", "pass", "ok");
    assert!(find(&filtered, "repo:web/memory").is_none());
    let all = doctor(&["--session", "T-1"]);
    assert_check(&all, "repo:web/memory", "fail", "memory_manifest");
    assert_no_command(&all, "repo:web/memory");
    assert_eq!(check(&all, "repo:web/memory")["evidence"], json!({}));
    let leftover = api.join(".next");
    fs::write(&leftover, &rev).unwrap();
    fs::set_permissions(&leftover, fs::Permissions::from_mode(0o600)).unwrap();
    assert_check(
        &doctor(&["--repo", "api"]),
        "repo:api/memory",
        "warn",
        "memory_cleanup",
    );
    fs::remove_file(leftover).unwrap();
    let manifest = api.join("editions").join(&rev).join("manifest.json");
    fs::OpenOptions::new()
        .write(true)
        .open(&manifest)
        .unwrap()
        .set_len(memory::retention::MAX_METADATA_BYTES + 1)
        .unwrap();
    assert_check(
        &doctor(&["--repo", "api"]),
        "repo:api/memory",
        "fail",
        "memory_read_limit",
    );
    assert_eq!(activation.connections(), 0);
}

#[test]
fn query_and_lint_share_one_deadline_across_both_resolutions() {
    use support::doctor::{fake_in_turn, hold_lock};
    let lv = Live::new(&["api"], &[("a", b"fixture")]);
    let (id, data) = lv.serve(|_| {
        let id = lv.new_session("private-ticket", "api");
        let data = strata_client::call(
            &lv.home.socket(),
            "memory_resolve",
            json!({"session":id}),
            strata_client::Kind::Read,
        )
        .unwrap();
        (id, data)
    });
    let _held = hold_lock(&lv.home);
    for args in [&["query", "private-term"][..], &["lint"]] {
        let reply = data.clone();
        let status = json!({"config":{"generation":data["generation"],"hash":data["source_hash"]}});
        let first_probe = std::sync::OnceLock::new();
        let peer = fake_in_turn(&lv.home, move |n| {
            let start = first_probe.get_or_init(std::time::Instant::now);
            if n % 2 == 0 {
                Some(status.clone())
            } else {
                // Include the CLI's store open in the first interval. Each
                // reply fits its own 1.1 s budget, but together they take 1.4 s.
                let at = Duration::from_millis(if n == 1 { 700 } else { 1400 });
                std::thread::sleep(at.saturating_sub(start.elapsed()));
                Some(reply.clone())
            }
        });
        let argv = [
            &["memory"][..],
            args,
            &["--session", id.as_str(), "--timeout", "1.1"],
        ]
        .concat();
        refusal(lv.run(&argv), "TooLarge", "memory_read_limit");
        assert_eq!(peer.requests().len(), 4);
        assert_eq!(peer.operations().len(), 2);
    }
    assert!(!lv.root.join("memory").exists());
}

#[test]
fn a_filtered_lint_discards_results_if_another_repo_joins_the_session() {
    let lv = Live::new(&["api", "web"], &[("a", b"fixture")]);
    lv.serve(|core| {
        let id: SessionId = serde_json::from_value(
            lv.run(&["new", "--repo", "api"]).ok()["manifest"]["id"].clone(),
        )
        .unwrap();
        let other = lv.new_session("separate", "web");
        let mut web = core
            .store
            .session(&other)
            .unwrap()
            .unwrap()
            .manifest
            .repos
            .remove(&rn("web"))
            .unwrap();
        web.path = lv.ws(&id, "api").with_file_name("web");
        let next = id.clone();
        let mut hooks = lv.on_request.lock().unwrap();
        hooks.push(("memory_resolve".into(), Box::new(|_| {})));
        hooks.push((
            "memory_resolve".into(),
            Box::new(move |core| {
                // The selected api descriptor is unchanged across both replies.
                core.store
                    .add_workspaces(&next, &[(rn("web"), web)].into(), &Default::default())
                    .unwrap();
            }),
        ));
        drop(hooks);
        refusal(
            lv.run(&["memory", "lint", "--session", id.as_str(), "--repo", "api"]),
            "Drift",
            "memory_changed",
        );
        assert!(lv.on_request.lock().unwrap().is_empty());
        assert!(!lv.root.join("memory").exists());
    });
}

#[test]
fn a_stalled_local_binding_check_cannot_exceed_the_read_budget() {
    let lv = Live::new(&["api"], &[("a", b"fixture")]);
    lv.serve(|core| {
        let id = lv.new_session("T", "api");
        seed(core, &id, "api");
        let before = Tree::of(&lv.root.join("memory"));
        let bin = lv.sb.join("slow");
        // Only the child CLI sees the stand-in. Bound its lifetime too.
        let script = b"#!/bin/sh\n: > \"$HOME/started\"\nexec /bin/sleep 4\n";
        support::live::write(&bin, "git", script);
        fs::set_permissions(bin.join("git"), fs::Permissions::from_mode(0o755)).unwrap();
        let mut cmd = lv.home.cmd(&[
            "memory",
            "query",
            "--session",
            "T",
            "--timeout",
            "1.5",
            "private-term",
        ]);
        cmd.env("PATH", format!("{}:/usr/bin:/bin", bin.display()));
        lv.requests.lock().unwrap().clear();
        let start = std::time::Instant::now();
        let run = Run::from(cmd.output().unwrap());
        assert!(start.elapsed() < Duration::from_secs(4));
        assert!(lv.home.path().join("started").is_file());
        refusal(run, "TooLarge", "memory_read_limit");
        assert_eq!(
            *lv.requests.lock().unwrap(),
            ["daemon_status", "memory_resolve"]
        );
        before.assert_same(&lv.root.join("memory"));
    });
}
