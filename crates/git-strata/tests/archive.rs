//! CLI integration tests for `git-strata archive stats|list|show|run --json`.

mod support;

use std::fs::OpenOptions;
use std::io::Write;

use serde_json::Value;
use support::live::Live;

fn parse_ok(stdout: &str) -> Value {
    let env: Value =
        serde_json::from_str(stdout).unwrap_or_else(|e| panic!("bad json: {e}: {stdout}"));
    assert_eq!(env["ok"], true, "expected ok envelope: {env}");
    env["data"].clone()
}

#[test]
fn cli_archive_stats_run_list_show_round_trip() {
    let live = Live::new(&["tool"], &[]);
    {
        // Keep background sweep from racing our explicit `archive run`.
        let mut cfg = OpenOptions::new()
            .append(true)
            .open(live.home.config_dir().join("config.toml"))
            .unwrap();
        writeln!(cfg, "\n[store.archive]\nstartup_delay_secs = 3600\n").unwrap();
    }
    live.serve(|_core| {
        // Create a session, checkpoint it, then remove it.
        let sid = live.new_session("ARCH-CLI", "tool");
        let sid_str = sid.as_str().to_string();
        let cp_run = live.run(&["checkpoint", "--session", &sid_str, "-m", "cli-archive-cp"]);
        assert_eq!(cp_run.code, 0, "{cp_run:?}");

        let rm_run = live.run(&["rm", "--session", &sid_str]);
        assert_eq!(rm_run.code, 0, "{rm_run:?}");

        // 1. archive stats --json (before run: 0 shards, 0 open_shards).
        let st0 = live.run(&["archive", "stats", "--json"]);
        assert_eq!(st0.code, 0, "{st0:?}");
        let st0_data = parse_ok(&st0.stdout);
        assert_eq!(st0_data["shard_count"], 0);
        assert_eq!(st0_data["session_count"], 0);
        assert_eq!(st0_data["open_shards"], 0);

        // 2. archive run --retention-secs 0 --no-compact --json.
        let run_out = live.run(&[
            "archive",
            "run",
            "--retention-secs",
            "0",
            "--no-compact",
            "--json",
        ]);
        assert_eq!(run_out.code, 0, "{run_out:?}");
        let run_data = parse_ok(&run_out.stdout);
        assert_eq!(run_data["archived_sessions"], 1);
        assert_eq!(run_data["open_shards"], 0);

        // 3. archive list --repo tool --json (opens 0 shards).
        let list_out = live.run(&["archive", "list", "--repo", "tool", "--json"]);
        assert_eq!(list_out.code, 0, "{list_out:?}");
        let list_data = parse_ok(&list_out.stdout);
        assert_eq!(list_data["open_shards"], 0);
        let sessions = list_data["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["session_id"], sid_str);
        assert_eq!(sessions[0]["name"], "ARCH-CLI");

        // 4. archive show <sid> --json (lazily opens 1 shard).
        let show_out = live.run(&["archive", "show", &sid_str, "--json"]);
        assert_eq!(show_out.code, 0, "{show_out:?}");
        let show_data = parse_ok(&show_out.stdout);
        assert_eq!(show_data["open_shards"], 1);
        assert_eq!(show_data["session"]["manifest"]["id"], sid_str);
        assert_eq!(show_data["session"]["manifest"]["ticket"], "ARCH-CLI");
        assert!(!show_data["checkpoints"].as_array().unwrap().is_empty());

        // 5. archive stats --json reflects 1 shard, 1 session, 1 open shard.
        let st1 = live.run(&["archive", "stats", "--json"]);
        assert_eq!(st1.code, 0, "{st1:?}");
        let st1_data = parse_ok(&st1.stdout);
        assert_eq!(st1_data["shard_count"], 1);
        assert_eq!(st1_data["session_count"], 1);
        assert_eq!(st1_data["open_shards"], 1);
    });
}
