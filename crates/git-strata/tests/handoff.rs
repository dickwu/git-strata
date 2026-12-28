//! Local file protocol through the real CLI. The in-process daemon is only
//! needed to set up live workspace records, never for a handoff command.

mod support;

use std::fs;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::Path;
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use strata_handoff::{HandoffFile, Layout, Manifest, RunState, Timestamp};
use strata_types::RunId;
use support::live::Live;
use support::{Home, RepoSpec, Run};

fn configured() -> Home {
    let home = Home::new();
    home.write_config(&[RepoSpec {
        name: "tool",
        push: false,
        confirm: false,
        deploy_on_push: false,
    }]);
    home
}

fn initialized() -> (Home, Layout) {
    let home = configured();
    let root = home.canon().join("root");
    drop(strata_store::Store::open(&root, &[]).unwrap());
    let data = home.run(&["handoff", "init"]).ok();
    let run = Layout::new(&root, run_id(&data));
    (home, run)
}

fn run_id(data: &Value) -> RunId {
    RunId::try_from(data["run_id"].as_str().unwrap().to_owned()).unwrap()
}

#[track_caller]
fn error(run: Run, code: &str, reason: &str) {
    assert_eq!(run.err_code(), code, "{run:?}");
    assert_eq!(run.reason(), reason, "{run:?}");
    assert_eq!(run.env()["data"], json!({}));
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

#[test]
fn init_requires_a_store_then_creates_a_private_tree() {
    let home = configured();
    let root = home.canon().join("root");
    error(
        home.run(&["handoff", "init"]),
        "NoSuchPath",
        "store_missing",
    );
    assert!(!root.join("handoff").exists());
    assert!(!root.join("store/store.db").exists());
    drop(strata_store::Store::open(&root, &[]).unwrap());
    error(
        home.run(&["handoff", "init", "--flow", "../bad"]),
        "InvalidInput",
        "handoff_schema",
    );
    assert!(!root.join("handoff").exists());

    let data = Run::from(
        home.cmd(&[
            "handoff",
            "init",
            "--json",
            "--flow",
            "release",
            "--ticket",
            "T-1",
            "--keep-days",
            "7",
        ])
        .env("STRATA_AGENT", "test-agent")
        .output()
        .unwrap(),
    )
    .ok();
    let id = run_id(&data);
    let dir = root.join("handoff").join(id.as_str());
    let path = dir.join("manifest.json");
    assert_eq!(
        data,
        json!({"run_id":id, "handoff_dir":dir, "manifest":path, "session":null, "pruned":[]})
    );
    for d in [
        root.join("handoff"),
        dir.clone(),
        dir.join("steps"),
        dir.join("reviews"),
        dir.join("flow"),
    ] {
        assert!(d.is_dir());
        assert_eq!(mode(&d), 0o700);
    }
    assert_eq!(mode(&path), 0o600);
    assert_eq!(mode(&dir.join(".lock")), 0o600);
    assert!(
        fs::read(&path)
            .unwrap()
            .starts_with(br#"{"schema_version":1,"#)
    );
    let m = Manifest::read(&path).unwrap();
    assert_eq!(m.run_id, id);
    assert_eq!(m.root, dir);
    assert_eq!(m.created_by.agent.unwrap().as_str(), "test-agent");
    assert!(m.created_by.pid > 0);
    assert_eq!(m.created, m.updated);
    assert_eq!(m.state, RunState::Open);
    assert_eq!(m.retention.keep_days, 7);
    assert_eq!(m.flow.as_deref(), Some("release"));
    assert_eq!(m.ticket.as_deref(), Some("T-1"));
    assert!(m.session.is_none() && m.repos.is_empty());
    assert!(m.steps.is_empty() && m.reviews.is_empty());
    assert!(m.closed_at.is_none() && m.session_gone_at.is_none());
}

#[test]
fn session_snapshot_and_unambiguous_open_run_without_daemon() {
    let live = Live::new(&["tool", "core"], &[]);
    let session = live.serve(|_| live.new_session("T-123", "tool,core"));
    let ws = live.ws(&session, "tool");
    error(
        live.run_in(&ws, &["handoff", "path"]),
        "NoSuchPath",
        "handoff_run",
    );
    let a = live.run(&["handoff", "init", "--session", "T-123"]).ok();
    let first = Layout::new(&live.root, run_id(&a));
    let manifest = first.read_manifest().unwrap();
    assert_eq!(a["session"], json!(session));
    assert_eq!(manifest.session.as_ref(), Some(&session));
    assert_eq!(manifest.ticket.as_deref(), Some("T-123"));
    assert_eq!(manifest.retention.keep_days, 14);
    assert!(manifest.created_by.agent.is_none());
    assert_eq!(
        json!(manifest.repos),
        json!({"tool":{"workspace":ws}, "core":{"workspace":live.ws(&session, "core")}})
    );
    let unbound = live.run(&["handoff", "init"]).ok();
    assert_eq!(unbound["session"], Value::Null);
    let from_cwd = live.run_in(&ws, &["handoff", "path"]).ok();
    assert_eq!(from_cwd["path"], a["handoff_dir"]);
    assert_eq!(
        live.run(&[
            "handoff",
            "path",
            "--session",
            session.as_str(),
            "--file",
            "manifest"
        ])
        .ok()["path"],
        a["manifest"]
    );
    let verdict = live
        .run_in(
            &ws,
            &["handoff", "verdict", "--step", "build", "--status", "ok"],
        )
        .ok();
    assert_eq!(verdict["verdict"]["run_id"], a["run_id"]);
    let b = live.run_in(&ws, &["handoff", "init"]).ok();
    assert_ne!(a["run_id"], b["run_id"]);
    assert_eq!(b["session"], a["session"]);
    assert_eq!(
        Layout::new(&live.root, run_id(&b))
            .read_manifest()
            .unwrap()
            .repos,
        manifest.repos
    );
    let ambiguous = live.run_in(&ws, &["handoff", "path", "--plain"]);
    assert_eq!(ambiguous.err_code(), "AmbiguousMatch");
    let detail = &ambiguous.env()["error"]["detail"];
    let candidates = detail["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2);
    assert!(candidates.contains(&a["run_id"]) && candidates.contains(&b["run_id"]));
    assert_eq!(
        live.run(&["handoff", "path", "--run", first.run_id().as_str()])
            .ok(),
        from_cwd
    );
    first
        .update_manifest(|m| {
            m.state = RunState::Closed;
            m.closed_at = Some(m.updated);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        live.run_in(&ws, &["handoff", "path"]).ok()["run_id"],
        b["run_id"]
    );
}

#[test]
fn path_allocates_once_and_plain_changes_only_success() {
    let (home, run) = initialized();
    let id = run.run_id().as_str();
    let path =
        |args: &[&str]| home.run(&[["handoff", "path", "--run", id].as_slice(), args].concat());
    let before = fs::read(run.manifest()).unwrap();
    error(
        path(&["--step", "plan", "--plain"]),
        "NoSuchPath",
        "handoff_step",
    );
    error(path(&["--plain", "--json"]), "InvalidInput", "output_mode");
    error(
        path(&["--step", "Plan", "--create"]),
        "InvalidInput",
        "handoff_step",
    );
    error(
        path(&["--step", "plan", "--create", "--file", "request"]),
        "InvalidInput",
        "handoff_file",
    );
    error(
        path(&["--review", "0:code", "--create"]),
        "InvalidInput",
        "handoff_review",
    );
    assert_eq!(fs::read(run.manifest()).unwrap(), before);
    let p = run.run_dir().join("steps/01-plan");
    assert!(!p.exists());
    assert_eq!(
        path(&["--step", "plan", "--create", "--json"]).ok()["path"],
        json!(p)
    );
    assert_eq!(mode(&p), 0o700);
    assert_eq!(path(&["--step", "plan", "--create"]).ok()["path"], json!(p));
    let out = home
        .cmd(&[
            "handoff",
            "path",
            "--run",
            id,
            "--step",
            "implement",
            "--file",
            "output",
            "--create",
            "--plain",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let expected = run.run_dir().join("steps/02-implement/output.md");
    assert_eq!(out.stdout, format!("{}\n", expected.display()).as_bytes());
    assert!(out.stderr.is_empty());
    assert!(!expected.exists());
    let m = run.read_manifest().unwrap();
    assert_eq!(m.steps.len(), 2);
    assert_eq!(m.steps[1].verdict, "steps/02-implement/verdict.json");
    assert_eq!(json!(m.steps[1].status), "pending");
    for (file, name) in [
        ("input", "input.json"),
        ("output", "output.md"),
        ("verdict", "verdict.json"),
        ("log", "run.log"),
    ] {
        assert_eq!(
            path(&["--step", "plan", "--file", file]).ok()["path"],
            json!(p.join(name))
        );
    }
    let r = run.run_dir().join("reviews/r2-code");
    error(
        path(&["--review", "2:code"]),
        "NoSuchPath",
        "handoff_review",
    );
    assert_eq!(
        path(&["--review", "2:code", "--file", "request", "--create"]).ok()["path"],
        json!(r.join("request.json"))
    );
    assert_eq!(
        path(&["--review", "2:code", "--file", "findings"]).ok()["path"],
        json!(r.join("findings.md"))
    );
    assert_eq!(mode(&r), 0o700);
}

#[test]
fn last_step_is_99_and_a_missing_directory_reuses_its_index() {
    let (home, run) = initialized();
    let path = |args: &[&str]| {
        home.run(
            &[
                ["handoff", "path", "--run", run.run_id().as_str()].as_slice(),
                args,
            ]
            .concat(),
        )
    };
    // Leave the next index at 99 without starting 98 subprocesses.
    run.update_manifest(|m| {
        m.steps.push(strata_handoff::StepEntry {
            dir: "98-previous".into(),
            index: 98,
            name: "previous".into(),
            status: strata_handoff::StepStatus::Pending,
            verdict: "steps/98-previous/verdict.json".into(),
            updated: m.updated,
        });
        Ok(())
    })
    .unwrap();
    let last = path(&["--step", "last", "--create"]).ok();
    assert_eq!(last["path"], json!(run.steps().join("99-last")));
    error(
        path(&["--step", "overflow", "--create"]),
        "InvalidInput",
        "handoff_step",
    );
    error(path(&["--step", "previous"]), "NoSuchPath", "handoff_step");
    assert_eq!(
        path(&["--step", "previous", "--create"]).ok()["path"],
        json!(run.steps().join("98-previous"))
    );
    assert_eq!(run.read_manifest().unwrap().steps.len(), 2);
}

#[test]
fn strict_verdicts_acknowledge_the_request_the_reviewer_saw() {
    let (home, run) = initialized();
    let id = run.run_id().as_str();
    let dir = run.review(1, "code").unwrap();
    fs::create_dir(dir.dir()).unwrap();
    let mut request = json!({
        "schema_version": 2, "run_id": id, "round":1, "scope":"code",
        "created":"2026-12-18T20:40:02Z", "previous":null, "criteria":null,
        "version":{"plan_id":"plan-abcdefgh","inputs":"a".repeat(64),
            "repos":{"tool":{"tree":"b".repeat(40), "base_tree":"c".repeat(40)}}},
        "target":{"session":"s-zdlxo47f","repos":{"tool":{"workspace":home.path()}},"diff_hint":"diff.json"},
        "expects":{"findings":"findings.md","verdict":"verdict.json"}
    });
    fs::write(dir.request(), request.to_string()).unwrap();
    let verdict = |args: &[&str]| {
        home.run(
            &[
                ["handoff", "verdict", "--run", id, "--review", "1:code"].as_slice(),
                args,
            ]
            .concat(),
        )
    };
    let token = format!("{id}:1:code:plan-abcdefgh:{}", "a".repeat(64));
    let approve = || verdict(&["--status", "approved", "--evidence", &token]);
    error(
        verdict(&["--status", "approved"]),
        "InvalidInput",
        "verdict_schema",
    );
    assert!(!dir.verdict().exists());
    let published = approve().ok();
    let v = &published["verdict"];
    assert_eq!(v["schema_version"], 2);
    assert_eq!(v["version"], request["version"]);
    assert_eq!(verdict(&[]).ok(), published);
    let draft = || verdict(&["--from-file", "draft"]);
    fs::write(home.path().join("draft"), v.to_string()).unwrap();
    assert_eq!(draft().ok(), published);
    request["version"]["plan_id"] = json!("plan-ijklmnop");
    fs::write(dir.request(), request.to_string()).unwrap();
    error(approve(), "InvalidInput", "verdict_schema");
    error(draft(), "InvalidInput", "verdict_schema");
    let mut old = v.clone();
    old["schema_version"] = json!(1);
    old.as_object_mut().unwrap().remove("version");
    fs::write(home.path().join("draft"), old.to_string()).unwrap();
    error(draft(), "InvalidInput", "verdict_schema");
    assert_eq!(verdict(&[]).ok(), published);
}

#[test]
fn verdicts_publish_then_read_without_rewriting() {
    let (home, run) = initialized();
    let verdict = |args: &[&str]| {
        home.run(
            &[
                ["handoff", "verdict", "--run", run.run_id().as_str()].as_slice(),
                args,
            ]
            .concat(),
        )
    };
    error(verdict(&["--step", "build"]), "NoSuchPath", "handoff_step");
    let step = verdict(&[
        "--step",
        "build",
        "--status",
        "ok",
        "--summary",
        "tests passed",
        "--artifact",
        "image=a=b",
        "--artifact",
        "log=build.log",
        "--json",
    ])
    .ok();
    let path = run.run_dir().join("steps/01-build/verdict.json");
    assert_eq!(mode(&path), 0o600);
    assert_eq!(mode(path.parent().unwrap()), 0o700);
    assert_eq!(step["path"], json!(path));
    let bytes = fs::read(&path).unwrap();
    assert!(bytes.starts_with(br#"{"schema_version":1,"#));
    assert_eq!(
        step["verdict"],
        serde_json::from_slice::<Value>(&bytes).unwrap()
    );
    assert_eq!(
        step["verdict"]["artifacts"],
        json!([{"name":"image","path":"a=b"},{"name":"log","path":"build.log"}])
    );
    let mut draft = step["verdict"].clone();
    draft["status"] = json!("blocked");
    draft["next"] = json!("Check test results");
    fs::write(
        home.path().join("draft"),
        serde_json::to_vec(&draft).unwrap(),
    )
    .unwrap();
    assert_eq!(
        verdict(&["--step", "build", "--from-file", "draft"]).ok()["verdict"],
        draft
    );
    let review = json!({"schema_version":1, "kind":"review", "run_id":run.run_id(), "round":2, "scope":"code",
        "status":"changes_requested", "blocking":3, "non_blocking":5, "summary":"retry path", "findings":"findings.md", "created":"2026-12-18T20:52:19Z"});
    fs::write(
        home.path().join("draft"),
        serde_json::to_vec(&review).unwrap(),
    )
    .unwrap();
    // Writers also restore a missing container without creating an unowned run.
    fs::remove_dir(run.reviews()).unwrap();
    let reply = verdict(&["--review", "2:code", "--from-file", "draft"]).ok();
    assert_eq!(mode(&run.reviews()), 0o700);
    assert_eq!(reply["verdict"], review);
    assert_eq!(
        mode(&run.run_dir().join("reviews/r2-code/verdict.json")),
        0o600
    );
    let m = run.read_manifest().unwrap();
    assert_eq!(m.steps.len(), 1);
    assert_eq!(json!(m.steps[0].status), "blocked");
    assert_eq!(m.reviews[0].verdict, "reviews/r2-code/verdict.json");
    assert_eq!(json!(m.reviews[0].status), "changes_requested");
    assert_eq!(m.reviews[0].updated, m.updated);
    let inode = fs::metadata(run.manifest()).unwrap().ino();
    assert_eq!(verdict(&["--step", "build"]).ok()["verdict"], draft);
    assert_eq!(verdict(&["--review", "2:code"]).ok(), reply);
    assert_eq!(fs::metadata(run.manifest()).unwrap().ino(), inode);
    let approved = verdict(&[
        "--review",
        "2:code",
        "--status",
        "approved",
        "--blocking",
        "0",
        "--non-blocking",
        "1",
    ])
    .ok();
    assert_eq!(approved["verdict"]["non_blocking"], 1);
    assert_eq!(
        json!(run.read_manifest().unwrap().reviews[0].status),
        "approved"
    );
}

#[test]
fn invalid_drafts_flags_and_sizes_do_not_allocate_or_publish() {
    let (home, run) = initialized();
    let verdict = |args: &[&str]| {
        home.run(
            &[
                ["handoff", "verdict", "--run", run.run_id().as_str()].as_slice(),
                args,
            ]
            .concat(),
        )
    };
    let before = fs::read(run.manifest()).unwrap();
    for (kind, target, status) in [
        ("--step", "build", "approved"),
        ("--review", "1:code", "ok"),
    ] {
        error(
            verdict(&[kind, target, "--status", status]),
            "InvalidInput",
            "verdict_status",
        );
    }
    for args in [
        vec!["--step", "build", "--summary", "no status"],
        vec!["--step", "build", "--status", "ok", "--artifact", "bad"],
        vec!["--step", "build", "--status", "ok", "--blocking", "0"],
        vec![
            "--review",
            "1:code",
            "--status",
            "blocked",
            "--blocking",
            "-1",
        ],
        vec!["--step", "build", "--from-file", "draft", "--status", "ok"],
    ] {
        error(verdict(&args), "InvalidInput", "verdict_schema");
    }
    error(
        verdict(&[
            "--step",
            "build",
            "--status",
            "ok",
            "--summary",
            &"é".repeat(257),
        ]),
        "TooLarge",
        "verdict_size",
    );
    let draft = home.path().join("draft");
    let publish = || verdict(&["--step", "build", "--from-file", "draft"]);
    fs::write(&draft, vec![b' '; 2049]).unwrap();
    error(publish(), "TooLarge", "verdict_size");
    fs::write(&draft, br#"{"schema_version":2}"#).unwrap();
    error(publish(), "Unsupported", "handoff_schema");
    fs::write(&draft, b"not json").unwrap();
    error(publish(), "InvalidInput", "verdict_schema");
    assert_eq!(fs::read(run.manifest()).unwrap(), before);
    assert_eq!(fs::read_dir(run.steps()).unwrap().count(), 0);
    assert_eq!(fs::read_dir(run.reviews()).unwrap().count(), 0);
    let original = verdict(&["--step", "build", "--status", "failed"]).ok();
    let other = if run.run_id().as_str() == "r-abcdefghij" {
        "r-abcdefghik"
    } else {
        "r-abcdefghij"
    };
    for (field, bad) in [
        ("run_id", json!(other)),
        ("step", json!({"index":2,"name":"build"})),
        ("unknown", json!(true)),
    ] {
        let mut value = original["verdict"].clone();
        value[field] = bad;
        fs::write(&draft, serde_json::to_vec(&value).unwrap()).unwrap();
        error(publish(), "InvalidInput", "verdict_schema");
    }
    assert_eq!(verdict(&["--step", "build"]).ok(), original);
}

fn close_days_ago(run: &Layout, days: u64) {
    run.update_manifest(|m| {
        m.state = RunState::Closed;
        m.closed_at = Some(Timestamp(
            SystemTime::now() - Duration::from_secs(days * 86_400),
        ));
        Ok(())
    })
    .unwrap();
}

#[test]
fn prune_previews_age_or_count_overrides_without_changing_retention() {
    let home = configured();
    error(
        home.run(&["handoff", "prune"]),
        "NoSuchPath",
        "store_missing",
    );
    let root = home.canon().join("root");
    drop(strata_store::Store::open(&root, &[]).unwrap());
    let prune = |flags: &[&str]| home.run(&[["handoff", "prune"].as_slice(), flags].concat());
    assert_eq!(
        prune(&[]).ok(),
        json!({"pruned":[], "would_prune":[], "skipped":[]})
    );
    assert!(!root.join("handoff").exists());
    error(prune(&["--run", "../other"]), "InvalidInput", "handoff_run");
    error(prune(&["--plain"]), "InvalidInput", "args");
    let create = || {
        Layout::new(
            &root,
            run_id(&home.run(&["handoff", "init", "--keep-days", "30"]).ok()),
        )
    };
    let old = create();
    let recent = create();
    close_days_ago(&old, 20);
    close_days_ago(&recent, 1);
    let before = fs::read(old.manifest()).unwrap();
    let preview = prune(&["--older-than", "14", "--dry-run", "--json"]).ok();
    assert_eq!(
        preview,
        json!({"pruned":[], "would_prune":[old.run_id()],
        "skipped":[{"path":recent.run_dir(),"reason":"retained"}]})
    );
    assert_eq!(fs::read(old.manifest()).unwrap(), before);
    assert_eq!(prune(&[]).ok()["pruned"], json!([]));
    assert_eq!(
        prune(&["--keep", "1"]).ok()["pruned"],
        json!([old.run_id()])
    );
    assert!(!old.run_dir().exists());
    assert_eq!(
        prune(&["--older-than", "0"]).ok()["pruned"],
        json!([recent.run_id()])
    );
    assert!(!recent.run_dir().exists());
}

#[test]
fn single_run_bypasses_only_retention_and_observes_session_removal() {
    let live = Live::new(&["tool"], &[]);
    let (run, session) = live.serve(|_| {
        let session = live.new_session("T-prune", "tool");
        let data = live
            .run(&["handoff", "init", "--session", session.as_str()])
            .ok();
        let run = Layout::new(&live.root, run_id(&data));
        close_days_ago(&run, 20);
        let keep = live
            .run(&["handoff", "prune", "--run", run.run_id().as_str()])
            .ok();
        assert_eq!(keep["skipped"][0]["reason"], "session_exists");
        assert!(run.read_manifest().unwrap().session_gone_at.is_none());
        live.run(&["rm", "--session", session.as_str()]).ok();
        (run, session)
    });
    let id = run.run_id().as_str();
    let prune = |args: &[&str]| {
        live.run(&[["handoff", "prune", "--run", id].as_slice(), args].concat())
            .ok()
    };
    let before = fs::read(run.manifest()).unwrap();
    assert_eq!(prune(&["--dry-run"])["would_prune"], json!([id]));
    assert_eq!(fs::read(run.manifest()).unwrap(), before);
    let observed = live.run(&["handoff", "prune"]).ok();
    assert_eq!(observed["skipped"][0]["reason"], "retained");
    let m = run.read_manifest().unwrap();
    assert_eq!(m.session, Some(session));
    assert!(m.session_gone_at.unwrap().0 > m.closed_at.unwrap().0);
    let other = live.run(&["handoff", "init"]).ok();
    assert_eq!(run.read_manifest().unwrap(), m);
    let second = Layout::new(&live.root, run_id(&other));
    close_days_ago(&second, 20);
    for state in ["running", "parked", "waiting_human"] {
        fs::write(
            run.run_json(),
            json!({"schema_version":1,"run_id":id,"state":state}).to_string(),
        )
        .unwrap();
        assert_eq!(prune(&[])["skipped"][0]["reason"], "flow_active");
    }
    fs::remove_file(run.run_json()).unwrap();
    let reply = prune(&["--older-than", "365", "--keep", "100", "--json"]);
    assert_eq!(
        reply,
        json!({"pruned":[id], "would_prune":[], "skipped":[]})
    );
    assert!(!run.run_dir().exists());
    assert!(second.run_dir().is_dir());
}

#[test]
fn single_run_still_checks_idle_time_and_runner_lock() {
    let (home, run) = initialized();
    let prune = || {
        home.run(&["handoff", "prune", "--run", run.run_id().as_str()])
            .ok()
    };
    assert_eq!(prune()["skipped"][0]["reason"], "open");
    run.update_manifest(|m| {
        m.updated.0 -= Duration::from_secs(31 * 86_400);
        m.retention.keep_days = 60;
        Ok(())
    })
    .unwrap();
    let runner = fs::File::create(run.run_lock()).unwrap();
    runner.try_lock().unwrap();
    assert_eq!(prune()["skipped"][0]["reason"], "runner_locked");
    drop(runner);
    assert_eq!(prune()["pruned"], json!([run.run_id()]));
    assert!(!run.run_dir().exists());
}

#[test]
fn prune_reports_unsafe_paths_links_and_mismatched_manifests() {
    let (home, run) = initialized();
    let parent = run.run_dir().parent().unwrap();
    let root = parent.parent().unwrap();
    let other = Layout::new(root, run_id(&home.run(&["handoff", "init"]).ok()));
    close_days_ago(&run, 20);
    close_days_ago(&other, 20);
    // An invalid direct child, even if it contains a valid-looking run.
    let bad = parent.join("nested");
    fs::create_dir(&bad).unwrap();
    let nested = bad.join(run.run_id().as_str());
    fs::rename(run.run_dir(), &nested).unwrap();
    symlink(&nested, run.run_dir()).unwrap();
    // Otherwise valid manifest from the wrong run.
    fs::copy(nested.join("manifest.json"), other.manifest()).unwrap();
    let data = home.run(&["handoff", "prune", "--keep", "0"]).ok();
    assert_eq!(data["pruned"], json!([]));
    let skipped = data["skipped"].as_array().unwrap();
    assert_eq!(skipped.len(), 3);
    for (path, reason) in [
        (bad.as_path(), "invalid_path"),
        (run.run_dir(), "not_directory"),
        (other.run_dir(), "invalid_manifest"),
    ] {
        assert!(
            skipped.contains(&json!({"path":path,"reason":reason})),
            "{data}"
        );
    }
    assert!(nested.join("manifest.json").is_file());
    assert!(run.run_dir().is_symlink());
    assert!(other.manifest().exists());
    let moved = root.join("other");
    fs::rename(parent, &moved).unwrap();
    symlink(&moved, parent).unwrap();
    error(
        home.run(&["handoff", "prune"]),
        "InvalidInput",
        "handoff_run",
    );
}

#[test]
fn init_prunes_first_and_notes_partial_failures_only_once() {
    let (home, run) = initialized();
    let parent = run.run_dir().parent().unwrap();
    let root = parent.parent().unwrap();
    let missing = Layout::new(root, run_id(&home.run(&["handoff", "init"]).ok()));
    close_days_ago(&run, 15);
    close_days_ago(&missing, 15);
    missing
        .update_manifest(|m| {
            m.session = Some("s-aaaaaaaa".to_owned().try_into().unwrap());
            Ok(())
        })
        .unwrap();
    let before = missing.read_manifest().unwrap();
    for name in ["r-aaaaaaaaaa", "r-bbbbbbbbbb"] {
        let path = parent.join(name);
        fs::create_dir(&path).unwrap();
        fs::write(path.join("manifest.json"), "invalid").unwrap();
    }
    let result = home.run(&["handoff", "init", "--keep-days", "0"]);
    let data = result.ok();
    assert_eq!(result.stderr.lines().count(), 1);
    assert!(result.stderr.starts_with("note:"));
    assert_eq!(data["pruned"], json!([run.run_id()]));
    assert!(!run.run_dir().exists());
    let new = Layout::new(root, run_id(&data));
    assert_eq!(new.read_manifest().unwrap().state, RunState::Open);
    let after = missing.read_manifest().unwrap();
    assert!(after.session_gone_at.is_some());
    assert_eq!(after.updated, before.updated);
    assert_eq!(mode(&missing.manifest()), 0o600);
}

#[test]
fn concurrent_creates_share_the_locked_manifest_and_refuse_links() {
    let (home, run) = initialized();
    let create = |name: &str| {
        home.run(&[
            "handoff",
            "path",
            "--run",
            run.run_id().as_str(),
            "--create",
            "--step",
            name,
        ])
    };
    std::thread::scope(|scope| {
        for name in ["plan", "build", "verify", "build"] {
            scope.spawn(move || create(name).ok());
        }
    });
    let m = run.read_manifest().unwrap();
    assert_eq!(
        m.steps.iter().map(|s| s.index).collect::<Vec<_>>(),
        [1, 2, 3]
    );
    let dir = run.steps().join(&m.steps[0].dir);
    fs::remove_dir(&dir).unwrap();
    symlink(home.path(), &dir).unwrap();
    error(create(&m.steps[0].name), "InvalidInput", "handoff_step");
    error(
        home.run(&[
            "handoff",
            "verdict",
            "--run",
            run.run_id().as_str(),
            "--step",
            &m.steps[0].name,
            "--status",
            "ok",
        ]),
        "InvalidInput",
        "handoff_step",
    );
    assert!(!home.path().join("verdict.json").exists());
}
