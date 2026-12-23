//! A checkpoint that shares its entry list (store.md §4.4d) is compared with,
//! restored and published like any other.
mod support;

use std::fs;

use serde_json::json;
use strata_daemon::handlers::{Server, Trackers};
use strata_daemon::startup::Daemon;
use strata_store::sql;
use strata_types::{CheckpointId, CheckpointReason};
use support::close::{call, new_only, ok};
use support::*;

#[test]
fn a_shared_list_is_compared_with_restored_and_published() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&d, &trackers);
    let s = new_only(&server, &["tool"]);
    let dir = ws(&core, &s, "tool");
    fs::write(dir.join("new.txt"), b"new\n").unwrap();
    fs::remove_file(dir.join("patches/a.patch")).unwrap();
    fs::rename(dir.join("src/index.ts"), dir.join("src/main.ts")).unwrap();

    // An agent's hook records every tool call, also one that changed nothing.
    for call_id in ["call-1", "call-2", "call-3"] {
        let reason = CheckpointReason::ToolCall { id: call_id.into() };
        let params = json!({ "session": s, "repo": "tool", "reason": reason, "paths": [] });
        ok(call(&server, "checkpoint", params));
    }
    let id = |n: u64| CheckpointId::try_from(n).unwrap();
    let first = core.store.checkpoint(&s, id(1)).unwrap();
    let last = core.store.checkpoint(&s, id(3)).unwrap();
    assert_eq!(last.entries, first.entries);
    assert_eq!(first.entries.len(), 3, "{:?}", first.entries);
    let db = core.store.root().join("store/store.db");
    let c = sql::open(&db, sql::Mode::Shared).unwrap();
    let lists = ["overlay_entries", "checkpoint_overlay_refs"].map(|table| {
        let q = format!("SELECT count(*) FROM {table}");
        c.query_row(&q, (), |r| r.get::<_, i64>(0)).unwrap()
    });
    assert_eq!(lists, [3, 2], "one list, two references");

    // What changed since the last checkpoint is told from its shared list.
    let read = |rel: &str| fs::read_to_string(dir.join(rel)).ok();
    fs::write(dir.join("new.txt"), b"later\n").unwrap();
    let reason = CheckpointReason::ToolCall {
        id: "call-4".into(),
    };
    let params = json!({ "session": s, "repo": "tool", "reason": reason, "paths": [] });
    let next = ok(call(&server, "checkpoint", params));
    assert_eq!(next["changed"], json!(["new.txt"]), "{next:#}");

    fs::remove_file(dir.join("src/main.ts")).unwrap();
    fs::write(dir.join("patches/a.patch"), b"back\n").unwrap();
    let to = json!({ "session": s, "repo": "tool", "checkpoint": id(2), "paths": null });
    ok(call(&server, "restore", to));
    assert_eq!(read("new.txt").as_deref(), Some("new\n"));
    assert_eq!(read("src/main.ts").as_deref(), Some("export {}\n"));
    assert_eq!(
        (read("patches/a.patch"), read("src/index.ts")),
        (None, None)
    );

    let paths = ["new.txt", "patches/a.patch", "src/main.ts"];
    let group = group(vec![batch(&s, "tool", id(3), &paths)]);
    let params = json!({ "group": group, "shown": {} });
    ok(call(&server, "publish", params));
    let chain = "refs/strata/publish/main";
    let list = ["ls-tree", "-r", "--name-only", chain];
    let published = fx.sb.git(&fx.main("tool"), &list);
    let has = |file: &str| published.lines().any(|line| line == file);
    assert!(has("new.txt") && has("src/main.ts"), "{published}");
    assert!(
        !has("src/index.ts") && !has("patches/a.patch"),
        "{published}"
    );
}
