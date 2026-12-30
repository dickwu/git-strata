//! Read-only project memory discovery with a temporary HOME and local repos.
mod support;

use std::fs;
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

fn seed(core: &Core, session: &SessionId, name: &str) -> (PathBuf, String, u64) {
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
    for (plan, seconds) in [("plan-abcdefgh", 42), ("plan-bcdefghi", 9)] {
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
                outcome: format::Outcome::Pushed,
                completed_at: SystemTime::UNIX_EPOCH + Duration::from_secs(seconds),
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
    for command in ["path", "status"] {
        refusal(
            home.run(&["memory", command, "--session", "private-ticket"]),
            "Busy",
            "daemon_down",
        );
    }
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
