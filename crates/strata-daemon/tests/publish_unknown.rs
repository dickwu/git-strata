//! How the daemon settles an `Unknown` publish row and what it reports about
//! one (publish.md §6, D19; daemon.md §5.4). The proofs themselves are
//! strata-publish's `tests/reconcile.rs`.

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use strata_daemon::handlers::{Server, Trackers};
use strata_daemon::startup::{Core, Daemon};
use strata_publish::seams::{self, FailPoint};
use strata_store::{PublishPhase, PublishRecord};
use strata_types::SessionId;
use support::close::{self, call, ok};
use support::*;

const CHAIN: &str = "refs/strata/publish/main";

/// One repo whose sessions share the main checkout's deps: no install runs,
/// and nothing moves or fetches in the background.
fn fixture() -> Dfx {
    let mut fx = Dfx::new();
    fx.catch_up_every = Duration::from_secs(86400);
    let cfg = fx.config.repos.get_mut(&repo_name("tool")).unwrap();
    cfg.deps_dirs.clear();
    cfg.seed_caches.clear();
    cfg.install_inputs.clear();
    cfg.install = None;
    fx.write_config();
    fx
}

fn with_server<R>(core: &Core, f: impl FnOnce(&Server<'_, '_>) -> R) -> R {
    let d = Daemon::start(core).unwrap();
    let trackers = Trackers::new(core);
    let server = Server::new(&d, &trackers);
    f(&server)
}

fn edit(core: &Core, s: &SessionId, file: &str, text: &str) {
    let p = ws(core, s, "tool").join(file);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

/// A new session publishes `file`: the whole reply.
fn publish(server: &Server<'_, '_>, core: &Core, file: &str) -> (SessionId, Value) {
    let s = close::new(server);
    edit(core, &s, file, "export const a = 1\n");
    let r = close::publish(server, core, &s, "tool", &[file]);
    (s, r)
}

/// A publish that stops at `at`: its session, row id and commit.
fn stuck(server: &Server<'_, '_>, core: &Core, at: FailPoint) -> (SessionId, u64, String) {
    seams::fail_once(&core.gits[&repo_name("tool")], at);
    let (s, r) = publish(server, core, "src/index.ts");
    assert_eq!(r["error"]["code"], "Unknown", "{r:#}");
    let row = core.store.publishes().unwrap().pop().unwrap();
    assert_eq!(row.phase, PublishPhase::Unknown);
    let commit = r["error"]["detail"]["commit"].as_str().unwrap().to_owned();
    (s, row.group.id, commit)
}

fn row(core: &Core, id: u64) -> PublishRecord {
    core.store.publish_record(id).unwrap().unwrap()
}

fn settled(core: &Core, id: u64) -> Value {
    let r = row(core, id);
    assert_eq!(r.phase, PublishPhase::Done, "{:?}", r.outcome);
    r.outcome.unwrap()
}

fn warnings(server: &Server<'_, '_>) -> Vec<Value> {
    let v = ok(call(server, "daemon_status", json!({})));
    v["warnings"].as_array().unwrap().clone()
}

/// The payloads of the `kind` warnings `daemon_status` lists.
fn listed(server: &Server<'_, '_>, kind: &str) -> Vec<Value> {
    warnings(server)
        .iter()
        .filter_map(|w| w.get(kind).cloned())
        .collect()
}

/// Someone else's commit lands on origin; strata has not fetched it.
fn land(fx: &Dfx, file: &str) {
    let scratch = fx.sb.root.join(format!("land-{file}"));
    let origin = fx.sb.root.join("tool-origin.git");
    let (origin, to) = (origin.to_str().unwrap(), scratch.to_str().unwrap());
    fx.sb.git(&fx.sb.root, &["clone", "-q", origin, to]);
    fx.sb.commit(&scratch, &[(file, b"other\n")], "other");
    fx.sb.git(&scratch, &["push", "-q", "origin", "HEAD:main"]);
}

fn origin_head(fx: &Dfx) -> String {
    fx.sb.git(
        &fx.sb.root.join("tool-origin.git"),
        &["rev-parse", "refs/heads/main"],
    )
}

fn fetch_in_background(core: &Core) {
    use strata_daemon::periodic_fetch::{FetchStep, fetch_due};
    let at = SystemTime::now() + Duration::from_secs(3600);
    assert_eq!(
        fetch_due(core, &repo_name("tool"), at).unwrap(),
        FetchStep::Fetched
    );
}

// ---- settling ------------------------------------------------------------

/// A daemon killed during a publish leaves a `Running` row. The restart
/// reports it, and the next publish finds that nothing was ever sent.
#[test]
fn a_publish_cut_off_by_a_restart_does_not_block_the_repo() {
    let fx = fixture();
    let cut = {
        let core = fx.prepare().unwrap();
        let id = with_server(&core, |server| {
            let s = close::new(server);
            edit(&core, &s, "src/index.ts", "export const a = 1\n");
            let cp = checkpoint(&core, &s, "tool");
            let g = group(vec![batch(&s, "tool", cp.id, &["src/index.ts"])]);
            core.store.record_publish(&g, SystemTime::now()).unwrap()
        });
        core.close().unwrap();
        id
    };
    let core = fx.prepare().unwrap();
    with_server(&core, |server| {
        assert_eq!(row(&core, cut).phase, PublishPhase::Unknown);
        assert_eq!(listed(server, "UnknownPublish"), [json!({ "id": cut })]);
        ok(publish(server, &core, "src/other.ts").1);
        assert_eq!(settled(&core, cut)["stopped"], "Interrupted");
        assert_eq!(listed(server, "UnknownPublish"), Vec::<Value>::new());
    });
    core.close().unwrap();
}

/// Origin gained a commit meanwhile, so `push` lands a replayed copy of the
/// row's commit.
#[test]
fn a_push_that_replays_the_chain_settles_the_row() {
    let fx = fixture();
    let core = fx.prepare().unwrap();
    with_server(&core, |server| {
        let (_s, id, commit) = stuck(server, &core, FailPoint::BeforePush);
        land(&fx, "other.txt");
        let pushed = ok(call(server, "push", json!({ "repo": "tool" })));
        assert_eq!(pushed["push"]["kind"], "Pushed", "{pushed:#}");
        assert_eq!(pushed["replayed"]["commits"], 1, "{pushed:#}");
        let o = settled(&core, id);
        assert_eq!(o["commit"], commit, "{o:#}");
        assert_eq!(o["reconciled"]["copy"], origin_head(&fx), "{o:#}");
        assert_eq!(listed(server, "UnknownPublish"), Vec::<Value>::new());
        ok(publish(server, &core, "src/next.ts").1);
    });
    core.close().unwrap();
}

/// `chain --accept-origin` decides the row in the same call: dropped commits
/// close it, replayed ones wait for the push that lands them.
#[test]
fn accepting_origin_settles_the_rows_it_drops() {
    for choice in ["AcceptOriginDrop", "AcceptOriginReplay"] {
        let fx = fixture();
        let core = fx.prepare().unwrap();
        with_server(&core, |server| {
            let (_s, id, commit) = stuck(server, &core, FailPoint::BeforePush);
            land(&fx, "other.txt");
            let git = &core.gits[&repo_name("tool")];
            git.fetch("origin", "main").unwrap();
            ok(call(
                server,
                "chain_resolve",
                json!({ "repo": "tool", "choice": choice }),
            ));
            if choice == "AcceptOriginDrop" {
                let o = settled(&core, id);
                assert_eq!(o["stopped"], "Dropped", "{o:#}");
                assert_eq!(o["reconciled"]["commit"], commit, "{o:#}");
            } else {
                assert_eq!(row(&core, id).phase, PublishPhase::Unknown);
                assert_eq!(listed(server, "UnknownPublish"), [json!({ "id": id })]);
                let pushed = ok(call(server, "push", json!({ "repo": "tool" })));
                assert_eq!(pushed["push"]["kind"], "Pushed", "{pushed:#}");
                assert_eq!(settled(&core, id)["commit"], commit);
            }
            assert_eq!(listed(server, "UnknownPublish"), Vec::<Value>::new());
            ok(publish(server, &core, "src/next.ts").1);
        });
        core.close().unwrap();
    }
}

/// `chain --restore` pushes the chain, so the row's commit is on origin when
/// the call returns.
#[test]
fn a_restore_push_settles_the_row() {
    let fx = fixture();
    let main = fx.main("tool");
    let kept = fx.sb.head(&main);
    fx.sb.commit(&main, &[("lost.txt", b"l\n")], "lost");
    fx.sb.git(&main, &["push", "-q", "origin", "main"]);
    let core = fx.prepare().unwrap();
    with_server(&core, |server| {
        let (_s, id, commit) = stuck(server, &core, FailPoint::BeforePush);
        // Origin loses the commit the chain stands on: `Rewound`.
        fx.sb.git(
            &main,
            &["push", "-q", "-f", "origin", &format!("{kept}:main")],
        );
        let git = &core.gits[&repo_name("tool")];
        git.fetch("origin", "main").unwrap();
        let restored = ok(call(
            server,
            "chain_resolve",
            json!({ "repo": "tool", "choice": "Restore", "shown": git.read_ref(CHAIN).unwrap() }),
        ));
        assert_eq!(restored["pushed"], true, "{restored:#}");
        assert_eq!(origin_head(&fx), commit);
        assert_eq!(settled(&core, id)["commit"], commit);
        assert_eq!(listed(server, "UnknownPublish"), Vec::<Value>::new());
    });
    core.close().unwrap();
}

// ---- a re-run after a push that landed unseen ----------------------------

/// The push timed out and landed. The re-run reconciles the row, finds nothing
/// left to publish and says so, first by the row alone, then, once the session
/// stands on the new main, by the files the reconciled row names.
#[test]
fn a_rerun_after_a_push_that_landed_answers_already_published() {
    let fx = fixture();
    let core = fx.prepare().unwrap();
    with_server(&core, |server| {
        let (s, id, commit) = stuck(server, &core, FailPoint::BeforePush);
        // What the timed-out push left behind: origin has the commit and
        // strata's tracking ref does not say so.
        fx.sb.git(
            &fx.main("tool"),
            &["push", "-q", "origin", &format!("{commit}:main")],
        );
        let again = ok(close::publish(server, &core, &s, "tool", &["src/index.ts"]));
        assert_eq!(again["published"], json!([]), "{again:#}");
        let entry = &again["already_published"][0];
        assert_eq!(
            (&entry["publish"], &entry["commit"]),
            (&json!(id), &json!(commit)),
            "{again:#}"
        );
        assert_eq!(entry["push"]["kind"], "Pushed", "{again:#}");

        ok(call(
            server,
            "sync",
            json!({ "session": s, "repos": ["tool"], "fetch": false }),
        ));
        let rec = core.store.session(&s).unwrap().unwrap();
        let head = &rec.manifest.repos[&repo_name("tool")].head;
        assert_eq!(
            head.as_str(),
            commit,
            "the session moved onto its own commit"
        );
        let moved = ok(close::publish(server, &core, &s, "tool", &["src/index.ts"]));
        assert_eq!(moved["published"], json!([]), "{moved:#}");
        assert_eq!(
            moved["already_published"][0]["publish"],
            json!(id),
            "{moved:#}"
        );
    });
    core.close().unwrap();
}

// ---- what daemon_status reports ------------------------------------------

/// `UnknownPublish` is what the store says when `daemon_status` answers: no
/// copy in memory can miss a row or outlive it.
#[test]
fn unknown_publish_warnings_follow_the_store() {
    let fx = fixture();
    let core = fx.prepare().unwrap();
    with_server(&core, |server| {
        let s = close::new(server);
        edit(&core, &s, "src/index.ts", "export const a = 1\n");
        let cp = checkpoint(&core, &s, "tool");
        let g = group(vec![batch(&s, "tool", cp.id, &["src/index.ts"])]);
        let id = core.store.record_publish(&g, SystemTime::now()).unwrap();
        assert_eq!(
            listed(server, "UnknownPublish"),
            Vec::<Value>::new(),
            "it is running"
        );

        let at = SystemTime::now() - Duration::from_secs(3600);
        let to = |from, to| {
            core.store
                .set_publish_phase(id, from, to, None, at)
                .unwrap()
        };
        assert!(to(PublishPhase::Running, PublishPhase::Unknown));
        assert_eq!(listed(server, "UnknownPublish"), [json!({ "id": id })]);
        let v = ok(call(server, "daemon_status", json!({})));
        let time = v["warning_times"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["warning"]["UnknownPublish"]["id"] == json!(id))
            .unwrap();
        let want = strata_types::serde_rfc3339::format(&at).unwrap();
        assert_eq!(time["raised_at"], json!(want), "when the publish stopped");

        assert!(to(PublishPhase::Unknown, PublishPhase::Done));
        assert_eq!(listed(server, "UnknownPublish"), Vec::<Value>::new());
    });
    core.close().unwrap();
}

/// A clean Desktop preflight can age before the gc request arrives. Even
/// the first write (sweeping orphan directories) must wait for an outcome.
#[test]
fn guarded_gc_rechecks_outcomes_before_sweeping_orphans() {
    let fx = fixture();
    let core = fx.prepare().unwrap();
    with_server(&core, |server| {
        let s = close::new(server);
        edit(&core, &s, "src/index.ts", "export const a = 1\n");
        let cp = checkpoint(&core, &s, "tool");
        let g = group(vec![batch(&s, "tool", cp.id, &["src/index.ts"])]);
        let orphan = fx.config.paths.root.join("sessions/s-m4n5p6q7");
        fs::create_dir(&orphan).unwrap();
        let status = ok(call(server, "daemon_status", json!({})));
        assert_eq!(status["inflight"], json!([]));
        assert!(
            status["features"]
                .as_array()
                .unwrap()
                .contains(&json!("gc.guarded"))
        );
        let collect = || call(server, "gc", json!({ "repo": null, "guarded": true }));
        let refused = |why: &str| {
            let r = collect();
            assert_eq!(r["error"]["code"], "Busy", "{r}");
            assert_eq!(r["error"]["detail"]["reason"], why, "{r}");
            assert!(orphan.is_dir(), "even the first sweep must not run");
            r["error"]["detail"].clone()
        };

        let id = core.store.record_publish(&g, SystemTime::now()).unwrap();
        refused("publishing");
        let phase = |from, to| {
            assert!(
                core.store
                    .set_publish_phase(id, from, to, None, SystemTime::now())
                    .unwrap()
            );
        };
        phase(PublishPhase::Running, PublishPhase::Unknown);
        let detail = refused("unknown_outcome");
        assert_eq!(detail["publishes"], json!([id]));
        assert_eq!(detail["pushes"], json!([]));
        phase(PublishPhase::Unknown, PublishPhase::Done);
        let push = strata_daemon::DaemonWarning::UnknownPush {
            repo: repo_name("tool"),
            commit: core.store.session(&s).unwrap().unwrap().manifest.repos[&repo_name("tool")]
                .head
                .clone(),
            scene: fx.config.paths.root.join("push-scene"),
        };
        core.warnings.add(push.clone());
        let detail = refused("unknown_outcome");
        assert_eq!(detail["publishes"], json!([]));
        assert_eq!(detail["pushes"], json!(["tool"]));
        core.warnings.remove(|w| *w == push);
        let done = ok(collect());
        assert_eq!(done["orphans"][0]["path"], json!(orphan));
        assert!(!orphan.exists());
    });
    core.close().unwrap();
}

/// The staging directory of publish `id` in `s`'s session root.
fn staging(core: &Core, s: &SessionId, id: u64) -> PathBuf {
    let root = core.store.session(s).unwrap().unwrap().manifest.root;
    root.join(format!(".strata-publish-tool-{id}"))
}

fn left(id: u64, path: &Path) -> Value {
    json!({ "id": id, "repo": "tool", "path": path.to_str().unwrap() })
}

/// The push landed and the staging directory could not be removed. The next
/// fetch settles the row; the directory, whose gitfile leads into the main
/// repository, stays reported until it is gone, across a restart too.
#[test]
fn a_leftover_staging_directory_stays_reported_after_the_row_settled() {
    let mut fx = fixture();
    // The check leaves a directory that is swapped for a symlink while it is
    // being removed, so the removal cannot finish.
    let pwd = fx.sb.state.join("leaves.pwd");
    let body = format!("#!/bin/sh\nmkdir -p inner/x\npwd > '{}'\n", pwd.display());
    fx.sb.write_program("leaves", &body);
    let check = fx.sb.bin.join("leaves").display().to_string();
    fx.config.repos.get_mut(&repo_name("tool")).unwrap().checks = vec![check];
    fx.write_config();
    let core = fx.prepare().unwrap();
    let (id, dir) = with_server(&core, |server| {
        strata_apfs::seams::set_before_open(Some(Box::new(move |_, name| {
            let Ok(dir) = fs::read_to_string(&pwd) else {
                return;
            };
            let p = Path::new(dir.trim()).join("inner");
            if name == "inner" && p.is_dir() && !p.is_symlink() {
                fs::rename(&p, p.with_file_name("inner.gone")).unwrap();
                std::os::unix::fs::symlink("/nonexistent", &p).unwrap();
            }
        })));
        let (s, r) = publish(server, &core, "src/index.ts");
        strata_apfs::seams::set_before_open(None);
        assert_eq!(r["error"]["detail"]["reason"], "cleanup", "{r:#}");
        assert_eq!(r["error"]["detail"]["push"]["kind"], "Pushed", "{r:#}");
        let id = core.store.publishes().unwrap().pop().unwrap().group.id;
        let dir = staging(&core, &s, id);
        assert!(dir.is_dir());
        assert_eq!(row(&core, id).phase, PublishPhase::Unknown);
        assert_eq!(listed(server, "PublishStagingLeft"), [left(id, &dir)]);

        fetch_in_background(&core);
        settled(&core, id);
        assert_eq!(listed(server, "UnknownPublish"), Vec::<Value>::new());
        assert_eq!(listed(server, "PublishStagingLeft"), [left(id, &dir)]);
        (id, dir)
    });
    core.close().unwrap();

    let core = fx.prepare().unwrap();
    with_server(&core, |server| {
        assert_eq!(
            listed(server, "PublishStagingLeft"),
            [left(id, &dir)],
            "after a restart"
        );
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            listed(server, "PublishStagingLeft"),
            Vec::<Value>::new(),
            "removed by hand"
        );
    });
    core.close().unwrap();
}

/// A refused push has a known outcome, so like every other refusal it leaves
/// no staging directory behind, and nothing to report.
#[test]
fn a_refused_push_leaves_no_staging_directory() {
    use std::os::unix::fs::PermissionsExt;
    let fx = fixture();
    let hook = fx.sb.root.join("tool-origin.git/hooks/pre-receive");
    fs::write(&hook, "#!/bin/sh\necho denied >&2\nexit 1\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let core = fx.prepare().unwrap();
    with_server(&core, |server| {
        let (s, r) = publish(server, &core, "src/index.ts");
        assert_eq!(r["error"]["detail"]["kind"], "PushRefused", "{r:#}");
        let id = core.store.publishes().unwrap().pop().unwrap().group.id;
        assert!(!staging(&core, &s, id).exists());
        assert_eq!(listed(server, "PublishStagingLeft"), Vec::<Value>::new());
    });
    core.close().unwrap();
}
