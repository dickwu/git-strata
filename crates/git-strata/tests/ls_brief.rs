//! status-perf C: `ls` (envelope and `--table`) and `status --brief`, from
//! the daemon's `status{summary:true}`, the store directly when no daemon
//! listens, and the store directly when the daemon predates `summary`.

mod support;

use serde_json::{Value, json};
use support::FakeDaemon;
use support::live::{Live, write};

fn old_daemon(req: &Value) -> Value {
    // An old daemon: `deny_unknown_fields` refuses `summary` before dispatch.
    json!({ "id": req["id"], "ok": false, "error": {
        "rpc": "Failed",
        "message": "invalid params: unknown field `summary`, expected one of `cwd`, `session`, `all`",
    } })
}

fn old_daemon_workspaces(req: &Value) -> Value {
    json!({ "id": req["id"], "ok": false, "error": {
        "rpc": "Failed",
        "message": "invalid params: unknown field `workspaces`, expected one of `cwd`, `session`, `all`, `chains`, `summary`",
    } })
}

fn busy_daemon(req: &Value) -> Value {
    json!({ "id": req["id"], "ok": false, "error": { "code": "Busy", "message": "busy", "detail": { "reason": "x" } } })
}

#[test]
fn ls_and_status_brief_daemon_local_and_old_daemon() {
    let lv = Live::new(&["tool"], &[("a.txt", b"alpha\n")]);
    let (a, b, ws) = lv.serve(|_| {
        let a = lv.new_session("T-1", "tool");
        let b = lv.new_session("T-2", "tool");
        let ws = lv.ws(&a, "tool");
        write(&ws, "b.txt", b"beta\n");
        lv.run_in(&ws, &["checkpoint", "-m", "one"]).ok();
        // From the daemon.
        let l = lv.run(&["ls"]).ok();
        assert!(l.get("source").is_none(), "{l:#}");
        let ids: Vec<&str> = l["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["id"].as_str().unwrap())
            .collect();
        let mut want = vec![a.as_str(), b.as_str()];
        want.sort();
        assert_eq!(ids, want, "by id");
        assert_eq!(l["sessions"][0]["repos"], json!(["tool"]));
        let t = lv.run(&["ls", "--table"]);
        assert_eq!(t.code, 0, "{t:?}");
        assert!(t.stdout.starts_with("ID"), "{t:?}");
        assert!(
            t.stdout
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .eq(["ID", "TICKET", "STATE", "MARK", "REPOS", "CREATED"])
        );
        assert!(
            t.stdout.contains("T-1") && t.stdout.contains(a.as_str()),
            "{t:?}"
        );
        assert!(
            serde_json::from_str::<Value>(t.stdout.trim()).is_err(),
            "a table, not an envelope"
        );
        let br = lv.run_in(&ws, &["status", "--brief"]).ok();
        assert_eq!(br["id"], json!(a.as_str()), "{br:#}");
        assert_eq!(br["ticket"], "T-1");
        assert_eq!(br["workspaces"][0]["repo"], "tool");
        assert_eq!(br["workspaces"][0]["checkpoint"], json!(1), "{br:#}");
        assert_eq!(br["workspaces"][0]["health_stored"], "Ok");
        assert!(
            br.get("drift").is_none() && br.get("source").is_none(),
            "{br:#}"
        );
        let all = lv.run(&["status", "--brief", "--all"]).ok();
        assert_eq!(all["sessions"].as_array().unwrap().len(), 2, "{all:#}");
        let one = lv.run(&["status", "--brief", "--session", "T-2"]).ok();
        assert_eq!(one["id"], json!(b.as_str()), "{one:#}");
        let r = lv.run(&["status", "--brief", "--all", "--session", "T-2"]);
        assert_eq!(
            (r.err_code().as_str(), r.reason().as_str()),
            ("InvalidInput", "both_selectors")
        );
        (a, b, ws)
    });
    // No daemon: the store directly.
    let _ = std::fs::remove_file(lv.home.socket());
    let l = lv.run(&["ls"]).ok();
    assert_eq!(l["source"], "local", "{l:#}");
    assert_eq!(l["sessions"].as_array().unwrap().len(), 2);
    let br = lv.run_in(&ws, &["status", "--brief"]).ok();
    assert_eq!(
        (br["id"].clone(), br["source"].clone()),
        (json!(a.as_str()), json!("local")),
        "{br:#}"
    );
    assert_eq!(br["workspaces"][0]["checkpoint"], json!(1), "{br:#}");
    let t = lv.run(&["ls", "--table"]);
    assert_eq!(t.code, 0, "{t:?}");
    assert!(t.stdout.contains(b.as_str()), "{t:?}");
    // A workspace directory gone: still listed, recorded health.
    let away = ws.with_file_name("tool.away");
    std::fs::rename(&ws, &away).unwrap();
    let br = lv.run(&["status", "--brief", "--session", a.as_str()]).ok();
    assert_eq!(br["workspaces"][0]["health_stored"], "Ok", "{br:#}");
    std::fs::rename(&away, &ws).unwrap();
    // An old daemon refusing `summary` / `workspaces`: the store directly.
    for reply in [old_daemon as fn(&Value) -> Value, old_daemon_workspaces] {
        let d = FakeDaemon::start(&lv.home.socket(), reply);
        let l = lv.run(&["ls"]).ok();
        assert_eq!(l["source"], "local", "{l:#}");
        let br = lv.run_in(&ws, &["status", "--brief"]).ok();
        assert_eq!(br["source"], "local", "{br:#}");
        assert!(
            d.operations()
                .iter()
                .all(|r| r["params"]["summary"] == json!(true)),
            "{:?}",
            d.operations()
        );
        drop(d);
        let _ = std::fs::remove_file(lv.home.socket());
    }
    // Any other daemon error is the answer, not a fallback.
    let d = FakeDaemon::start(&lv.home.socket(), busy_daemon);
    let r = lv.run(&["ls"]);
    assert_eq!(r.err_code(), "Busy", "{r:?}");
    let t = lv.run(&["ls", "--table"]);
    assert_eq!(t.code, 1, "{t:?}");
    assert_eq!(t.err_code(), "Busy", "an error stays an envelope: {t:?}");
    let r = lv.run_in(&ws, &["status", "--brief"]);
    assert_eq!(r.err_code(), "Busy", "{r:?}");
    drop(d);
    let _ = b;
}

#[test]
fn checkpoint_tool_call_exact_lookup_offline_restart_collision_and_partial_retry() {
    let lv = Live::new(
        &["alpha", "beta", "docs"],
        &[(
            "a.txt", b"one
",
        )],
    );
    let (sid, ws_alpha, ws_beta, manual_id, tc_alpha_id, tc_beta_id) = lv.serve(|_| {
        let sid = lv.new_session("T-A1", "alpha,beta");
        // docs is configured but not in --repos, so it has an untracked workspace.
        let ws_alpha = lv.ws(&sid, "alpha");
        let ws_beta = lv.ws(&sid, "beta");

        // Empty history: status --brief reports null checkpoints for all repos.
        let br0 = lv.run_in(&ws_alpha, &["status", "--brief"]).ok();
        for w in br0["workspaces"].as_array().unwrap() {
            assert!(
                w["checkpoint"].is_null(),
                "empty history should have null checkpoint: {br0:#}"
            );
        }

        // Manual checkpoint with message == "tu-shared" must NOT collide with --tool-call tu-shared.
        write(
            &ws_alpha, "m.txt", b"manual
",
        );
        let man = lv
            .run_in(&ws_alpha, &["checkpoint", "-m", "tu-shared"])
            .ok();
        let manual_id = man["checkpoints"][0]["id"].as_u64().unwrap();

        // Bash-style --tool-call without paths covers all tracked repos (alpha & beta, not untracked docs).
        write(
            &ws_alpha,
            "a.txt",
            b"alpha-v2
",
        );
        write(
            &ws_beta,
            "a.txt",
            b"beta-v2
",
        );
        let first = lv
            .run_in(&ws_alpha, &["checkpoint", "--tool-call", "tu-shared"])
            .ok();
        let cps = first["checkpoints"].as_array().unwrap();
        assert_eq!(
            cps.len(),
            2,
            "only tracked repos should be checkpointed: {first:#}"
        );
        let tc_alpha = cps.iter().find(|c| c["repo"] == "alpha").unwrap();
        let tc_beta = cps.iter().find(|c| c["repo"] == "beta").unwrap();
        let tc_alpha_id = tc_alpha["id"].as_u64().unwrap();
        let tc_beta_id = tc_beta["id"].as_u64().unwrap();
        assert_ne!(
            tc_alpha_id, manual_id,
            "manual message must not collide with tool_call"
        );
        assert_ne!(tc_alpha_id, tc_beta_id);

        // status --brief reflects latest checkpoint IDs for tracked repos and null for untracked.
        let br1 = lv.run_in(&ws_alpha, &["status", "--brief"]).ok();
        let ws_arr = br1["workspaces"].as_array().unwrap();
        assert_eq!(
            ws_arr.iter().find(|w| w["repo"] == "alpha").unwrap()["checkpoint"],
            json!(tc_alpha_id)
        );
        assert_eq!(
            ws_arr.iter().find(|w| w["repo"] == "beta").unwrap()["checkpoint"],
            json!(tc_beta_id)
        );
        assert!(ws_arr.iter().find(|w| w["repo"] == "docs").unwrap()["checkpoint"].is_null());

        // Full status still agrees on latest checkpoint IDs.
        let full = lv.run_in(&ws_alpha, &["status"]).ok();
        let full_ws = &full["workspaces"];
        assert_eq!(
            full_ws["alpha"]["checkpoint"],
            json!(tc_alpha_id),
            "{full:#}"
        );
        assert_eq!(full_ws["beta"]["checkpoint"], json!(tc_beta_id), "{full:#}");
        assert!(full_ws["docs"]["checkpoint"].is_null(), "{full:#}");

        (sid, ws_alpha, ws_beta, manual_id, tc_alpha_id, tc_beta_id)
    });

    // Offline hit (daemon stopped): returns exact cached records without talking to daemon.
    let _ = std::fs::remove_file(lv.home.socket());
    let offline = lv
        .run_in(&ws_alpha, &["checkpoint", "--tool-call", "tu-shared"])
        .ok();
    let off_cps = offline["checkpoints"].as_array().unwrap();
    assert_eq!(off_cps.len(), 2, "{offline:#}");
    assert_eq!(
        off_cps.iter().find(|c| c["repo"] == "alpha").unwrap()["id"],
        json!(tc_alpha_id)
    );
    assert_eq!(
        off_cps.iter().find(|c| c["repo"] == "beta").unwrap()["id"],
        json!(tc_beta_id)
    );
    assert_ne!(manual_id, tc_alpha_id);

    // Daemon restart: hit still returns the exact same IDs and partial failure retries only the missing repo.
    lv.serve(|_| {
        let after_restart = lv
            .run_in(&ws_alpha, &["checkpoint", "--tool-call", "tu-shared"])
            .ok();
        let rcps = after_restart["checkpoints"].as_array().unwrap();
        assert_eq!(rcps.len(), 2);
        assert_eq!(
            rcps.iter().find(|c| c["repo"] == "alpha").unwrap()["id"],
            json!(tc_alpha_id)
        );
        assert_eq!(
            rcps.iter().find(|c| c["repo"] == "beta").unwrap()["id"],
            json!(tc_beta_id)
        );

        // Partial failure: break beta workspace temporarily so repo 1 (alpha) succeeds and repo 2 (beta) fails.
        write(
            &ws_alpha,
            "p.txt",
            b"partial-alpha
",
        );
        write(
            &ws_beta,
            "p.txt",
            b"partial-beta
",
        );
        let beta_away = ws_beta.with_file_name("beta.away");
        std::fs::rename(&ws_beta, &beta_away).unwrap();
        let partial = lv.run_in(&ws_alpha, &["checkpoint", "--tool-call", "tu-partial"]);
        assert_ne!(
            partial.code, 0,
            "beta missing should fail partial checkpoint: {partial:?}"
        );
        let partial_env: Value = serde_json::from_str(&partial.stdout).unwrap();
        let partial_cps = partial_env["data"]["checkpoints"].as_array().unwrap();
        assert_eq!(
            partial_cps.len(),
            1,
            "alpha should have succeeded: {partial_env:#}"
        );
        assert_eq!(partial_cps[0]["repo"], "alpha");
        let alpha_partial_cp = partial_cps[0].clone();

        // Restore beta workspace, mutate alpha further, then retry --tool-call tu-partial:
        // alpha must NOT be re-created (ID and entries stay identical), while beta IS created.
        std::fs::rename(&beta_away, &ws_beta).unwrap();
        write(
            &ws_alpha,
            "p.txt",
            b"mutated-after-partial
",
        );
        let retried = lv
            .run_in(&ws_alpha, &["checkpoint", "--tool-call", "tu-partial"])
            .ok();
        let retried_cps = retried["checkpoints"].as_array().unwrap();
        assert_eq!(retried_cps.len(), 2, "{retried:#}");
        let alpha_after = retried_cps.iter().find(|c| c["repo"] == "alpha").unwrap();
        let beta_after = retried_cps.iter().find(|c| c["repo"] == "beta").unwrap();
        assert_eq!(
            alpha_after, &alpha_partial_cp,
            "alpha checkpoint ID and content must stay unchanged"
        );
        assert_ne!(beta_after["id"], alpha_after["id"]);
    });
    let _ = sid;
}
