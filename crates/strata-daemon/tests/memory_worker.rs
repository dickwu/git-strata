//! Restart and scheduling with temporary daemon stores. The only offers are
//! synthetic. For a positive result the real handoff and delivery checks run.

#[path = "support/plans.rs"]
mod plans;
mod support;

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use strata_daemon::memory::worker::{Event, Worker};
use strata_daemon::startup::Core;
use strata_types::{PlanId, RunId, SessionId};
use support::{Dfx, repo_name, wait_for_flock_release};

const AT: &str = "2026-12-29T12:00:00Z";
const DAYS_14: u64 = 14 * 86400;

struct Clock {
    wall: SystemTime,
    start: Instant,
    pending: PathBuf,
}

impl Clock {
    fn new(core: &Core) -> Self {
        Self {
            wall: SystemTime::now(),
            start: Instant::now(),
            pending: pending(core),
        }
    }

    fn step(
        &self,
        worker: &mut Worker<'_>,
        seconds: u64,
        hook: impl FnMut(Event<'_>) -> io::Result<()>,
    ) {
        // Simulated time can advance before a sibling's exec releases the
        // last copy of the previous pass's lock. Never follow a replaced link.
        if fs::symlink_metadata(&self.pending).is_ok_and(|m| m.is_dir()) {
            wait_for_flock_release(&self.pending);
        }
        let delta = Duration::from_secs(seconds);
        worker.pass(self.wall + delta, self.start + delta, &|| false, hook);
    }

    fn polls(&self, worker: &mut Worker<'_>, seconds: u64) -> Vec<PlanId> {
        let mut polled = Vec::new();
        self.step(worker, seconds, |event| {
            if let Event::Poll(plan) = event {
                polled.push(plan.clone());
            }
            Ok(())
        });
        polled
    }
}

fn plan(n: u16) -> PlanId {
    let letter = |index: u16| char::from(b'a' + (index % 26) as u8);
    format!("plan-aaaaaa{}{}", letter(n / 26), letter(n))
        .try_into()
        .unwrap()
}

fn run() -> RunId {
    "r-abcdefgh23".to_owned().try_into().unwrap()
}

fn session() -> SessionId {
    "s-abcdefgh".to_owned().try_into().unwrap()
}

fn offer(core: &Core, n: u16, at: SystemTime) -> bool {
    core.offer_memory_for_test(run(), plan(n), session(), &[repo_name("tool")], at)
}

fn pending(core: &Core) -> PathBuf {
    core.store.root().join("memory/v1/pending")
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    names.sort();
    names
}

fn one(core: &Core) -> PathBuf {
    let entries = files(&pending(core));
    assert_eq!(entries.len(), 1);
    entries.into_iter().next().unwrap()
}

fn put(path: &Path, bytes: &[u8]) {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path.parent().unwrap())
        .unwrap();
    File::options()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

fn source(core: &Core, state: &str) -> PathBuf {
    let path = core
        .store
        .root()
        .join("handoff")
        .join(run().as_str())
        .join("flow/run.json");
    let doc = json!({
        "schema_version":2,"run_id":run(),"state":state,"flow":"ship","session":session(),
        "seq":1,"created":AT,"updated":AT,"day_anchor":"2026-12-29",
        "cursor":{"step":1,"name":"unit","attempt":1,"phase":"done","review_round":1},
        "steps":[],"vars":{"private":"synthetic-private-input"},"skip":[],"locks":[],
        "transitions":[{"seq":1,"to":state,"at":AT}]
    });
    put(&path, &serde_json::to_vec(&doc).unwrap());
    path
}

#[test]
fn pressure_coalesces_without_io_and_rotates_sixteen_due_records_at_a_time() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let clock = Clock::new(&core);
    let path = source(&core, "running");
    let before = fs::read(&path).unwrap();
    assert!(!offer(&core, 0, clock.wall));
    let mut worker = Worker::attach(&core).unwrap();
    assert!(Worker::attach(&core).is_none());
    assert!(clock.polls(&mut worker, 0).is_empty());
    for n in 0..256 {
        assert!(offer(&core, n, clock.wall));
    }
    assert!(offer(&core, 0, clock.wall + Duration::from_secs(1)));
    assert!(!offer(&core, 256, clock.wall));
    assert_eq!(
        core.memory_failure_for_test(&repo_name("tool")),
        Some("memory_queue_full")
    );
    assert_eq!(core.memory_queue_for_test(), 256);
    assert!(!core.store.root().join("memory").exists());
    let mut seen = BTreeSet::new();
    for turn in 1..=16 {
        let batch = clock.polls(&mut worker, 0);
        assert_eq!(batch.len(), 16);
        seen.extend(batch);
        assert_eq!(files(&pending(&core)).len(), turn * 16);
    }
    assert_eq!(seen, (0..256).map(plan).collect());
    assert_eq!(core.memory_queue_for_test(), 0);
    assert!(offer(&core, 0, clock.wall));
    assert_eq!(core.memory_queue_for_test(), 0);
    // During the first restart scan the pending set is not yet in RAM.
    // A full directory must still coalesce a duplicate offered in this gap.
    drop(worker);
    let mut worker = Worker::attach(&core).unwrap();
    assert!(offer(&core, 0, clock.wall + Duration::from_secs(1)));
    assert!(offer(&core, 256, clock.wall));
    let mut next = BTreeSet::new();
    for _ in 0..16 {
        next.extend(clock.polls(&mut worker, 1));
    }
    assert_eq!(next, seen);
    assert_eq!(files(&pending(&core)).len(), 256);
    assert_eq!(core.memory_queue_for_test(), 1);
    assert_eq!(before, fs::read(&path).unwrap());
    assert_eq!(files(path.parent().unwrap()), [path]);
    source(&core, "failed");
    assert_eq!(clock.polls(&mut worker, 3).len(), 16);
    assert!(clock.polls(&mut worker, 3).len() <= 16);
    assert_eq!(core.memory_queue_for_test(), 0);
    assert!(!core.store.root().join("memory/v1/repos").exists());
}

#[test]
fn live_work_backs_off_to_sixty_seconds_and_expires_from_the_original_offer() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let clock = Clock::new(&core);
    let mut worker = Worker::attach(&core).unwrap();
    source(&core, "queued");
    assert!(offer(&core, 0, clock.wall));
    assert_eq!(clock.polls(&mut worker, 0), [plan(0)]);
    let bytes = fs::read(one(&core)).unwrap();
    let mut time = 0;
    for (i, delay) in [1, 2, 4, 8, 16, 32, 60, 60].into_iter().enumerate() {
        source(&core, ["running", "waiting_human", "parked"][i % 3]);
        time += delay;
        assert!(clock.polls(&mut worker, time - 1).is_empty());
        assert_eq!(clock.polls(&mut worker, time), [plan(0)]);
    }
    assert!(offer(&core, 0, clock.wall + Duration::from_secs(time)));
    assert_eq!(fs::read(one(&core)).unwrap(), bytes);
    drop(worker);
    core.close().unwrap();
    let core = fx.prepare().unwrap();
    let mut restarted = Worker::attach(&core).unwrap();
    assert_eq!(clock.polls(&mut restarted, DAYS_14 - 4), [plan(0)]);
    assert_eq!(clock.polls(&mut restarted, DAYS_14 - 3), [plan(0)]);
    assert_eq!(clock.polls(&mut restarted, DAYS_14 - 1), [plan(0)]);
    assert!(clock.polls(&mut restarted, DAYS_14).is_empty());
    assert!(files(&pending(&core)).is_empty());
}

#[test]
fn pruning_failure_and_cancellation_retire_without_creating_a_vault_or_a_source() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let clock = Clock::new(&core);
    let mut worker = Worker::attach(&core).unwrap();
    for state in ["failed", "canceled", "pruned"] {
        let file = source(&core, "running");
        assert!(offer(&core, 0, clock.wall));
        assert_eq!(clock.polls(&mut worker, 0), [plan(0)]);
        if state == "pruned" {
            fs::remove_dir_all(file.parent().unwrap()).unwrap();
        } else {
            source(&core, state);
        }
        assert_eq!(clock.polls(&mut worker, 1), [plan(0)]);
        assert!(files(&pending(&core)).is_empty());
        assert_eq!(file.exists(), state != "pruned");
        assert!(!core.store.root().join("memory/v1/repos").exists());
    }
    assert_eq!(
        core.memory_failure_for_test(&repo_name("tool")),
        Some("memory_evidence_missing")
    );
}

#[test]
fn pending_is_durable_before_poll_and_a_replaced_locator_is_never_unlinked() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let clock = Clock::new(&core);
    let mut worker = Worker::attach(&core).unwrap();
    source(&core, "failed");
    assert!(offer(&core, 0, clock.wall));
    let mut saved = None;
    clock.step(&mut worker, 0, |event| {
        if let Event::Poll(_) = event {
            let path = one(&core);
            saved = Some((path.clone(), fs::read(&path)?, fs::metadata(&path)?.ino()));
            fs::rename(&path, fx.sb.path("previous"))?;
            put(&path, b"unrelated");
        }
        Ok(())
    });
    let (path, bytes, original) = saved.unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"unrelated");
    assert_eq!(
        fs::metadata(fx.sb.path("previous")).unwrap().ino(),
        original
    );
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    for dir in ["memory", "memory/v1", "memory/v1/pending"] {
        assert_eq!(
            fs::metadata(core.store.root().join(dir)).unwrap().mode() & 0o777,
            0o700
        );
    }
    assert_eq!(path.extension().unwrap(), "json");
    let name = path.file_stem().unwrap().to_str().unwrap();
    assert_eq!(name.len(), 64);
    assert!(
        name.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    );
    let doc: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(doc.as_object().unwrap().len(), 7);
    assert_eq!(doc["version"], 1);
    assert_eq!(doc["run"], run().as_str());
    assert_eq!(doc["session"], session().as_str());
    assert_eq!(doc["plan"], plan(0).as_str());
    assert_eq!(doc["root"].as_str().unwrap().len(), 64);
    assert_eq!(doc["repos"]["tool"].as_str().unwrap().len(), 64);
    assert!(bytes.len() <= 65536);
    assert!(!bytes.contains(&b'/'));
    assert!(
        !String::from_utf8(bytes)
            .unwrap()
            .contains("synthetic-private")
    );
}

#[test]
fn bad_locators_are_isolated_and_left_for_inspection_across_restart() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let clock = Clock::new(&core);
    let mut worker = Worker::attach(&core).unwrap();
    source(&core, "running");
    for n in 0..10 {
        assert!(offer(&core, n, clock.wall));
    }
    assert_eq!(clock.polls(&mut worker, 0).len(), 10);
    drop(worker);
    let dirs = files(&pending(&core));
    let text = |n: usize| fs::read_to_string(&dirs[n]).unwrap();
    let id = |n: usize| serde_json::from_str::<Value>(&text(n)).unwrap();
    let valid: PlanId = serde_json::from_value(id(9)["plan"].clone()).unwrap();
    put(
        &dirs[0],
        text(0).replace("\"version\":1", "\"version\":2").as_bytes(),
    );
    put(
        &dirs[1],
        text(1)
            .replace(id(1)["root"].as_str().unwrap(), &"1".repeat(64))
            .as_bytes(),
    );
    put(
        &dirs[2],
        text(2)
            .replace(id(2)["repos"]["tool"].as_str().unwrap(), &"2".repeat(64))
            .as_bytes(),
    );
    put(&dirs[3], &vec![b' '; 65537]);
    put(
        &dirs[4],
        text(4)
            .replacen('{', "{\"note\":\"synthetic-private\",", 1)
            .as_bytes(),
    );
    fs::set_permissions(&dirs[5], fs::Permissions::from_mode(0o644)).unwrap();
    fs::hard_link(&dirs[6], fx.sb.path("outside")).unwrap();
    fs::rename(&dirs[7], fx.sb.path("linked")).unwrap();
    symlink(fx.sb.path("linked"), &dirs[7]).unwrap();
    fs::rename(
        &dirs[8],
        pending(&core).join(format!("{}.json", "f".repeat(64))),
    )
    .unwrap();
    let snapshots = |core: &Core| {
        files(&pending(core))
            .into_iter()
            .map(|path| {
                (
                    path.clone(),
                    fs::symlink_metadata(&path).unwrap().ino(),
                    fs::read(path).unwrap(),
                )
            })
            .collect::<Vec<_>>()
    };
    let mut before = snapshots(&core);
    core.close().unwrap();
    let core = fx.prepare().unwrap();
    let mut worker = Worker::attach(&core).unwrap();
    assert_eq!(clock.polls(&mut worker, 1), [valid]);
    assert!(snapshots(&core) == before);
    // Expiry authorizes retirement only for the single bound locator.
    assert!(clock.polls(&mut worker, DAYS_14).is_empty());
    before.retain(|(path, _, _)| path != &dirs[9]);
    assert!(snapshots(&core) == before);
}

#[test]
fn a_failed_stage_never_polls_and_does_not_poison_the_queue() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let clock = Clock::new(&core);
    let mut worker = Worker::attach(&core).unwrap();
    source(&core, "running");
    assert!(offer(&core, 0, clock.wall));
    let mut polled = false;
    clock.step(&mut worker, 0, |event| match event {
        Event::Staged => Err(io::Error::other("synthetic-private-disk-failure")),
        Event::Poll(_) => {
            polled = true;
            Ok(())
        }
        _ => Ok(()),
    });
    assert!(!polled);
    assert_eq!(
        core.memory_failure_for_test(&repo_name("tool")),
        Some("memory_io")
    );
    assert!(offer(&core, 1, clock.wall));
    for at in [1, 2] {
        let mut polls = clock.polls(&mut worker, at);
        polls.sort();
        assert_eq!(polls, [plan(0), plan(1)]);
    }
    assert!(
        files(&pending(&core))
            .iter()
            .all(|p| p.extension().unwrap() == "json")
    );
    assert!(
        fx.alerts()
            .iter()
            .all(|line| !line.contains("synthetic-private"))
    );
}

mod delivery {
    use super::*;
    use std::collections::BTreeMap;
    use strata_daemon::memory::{
        self, Binding,
        format::{self, Evidence, Outcome},
        vault::{self, Step},
    };
    use strata_types::RepoName;
    use support::{
        close::new_only,
        snap::{ok, with_server, write},
    };

    struct Delivery {
        plan: PlanId,
        session: SessionId,
        bindings: BTreeMap<RepoName, Binding>,
        dir: PathBuf,
    }

    impl Delivery {
        fn new(core: &Core, names: &[&str]) -> Self {
            let mut delivered = None;
            with_server(core, |_, _, server| {
                let session = new_only(server, names);
                for name in names {
                    write(core, &session, name, "synthetic-private-code\n");
                }
                let doc = plans::prepare(server, core, &session, names);
                let plan: PlanId = serde_json::from_value(doc["plan_id"].clone()).unwrap();
                assert_eq!(ok(plans::execute(server, &doc))["state"], "done");
                let bindings = memory::read(core, &session, None, None, |_, b| b.clone())
                    .unwrap()
                    .into_iter()
                    .map(|(name, b)| (name, b.unwrap()))
                    .collect();
                let dir = core.store.root().join("handoff").join(run().as_str());
                let this = Self {
                    plan,
                    session,
                    bindings,
                    dir,
                };
                this.proof(&doc);
                delivered = Some(this);
            });
            delivered.unwrap()
        }

        // A completed v2 round against the real stored plan and commits.
        // Deliberately unusable commands and private strings must stay inert.
        fn proof(&self, doc: &Value) {
            let run = run();
            let session = &self.session;
            let inputs = self
                .dir
                .join("flow")
                .join(self.plan.as_str())
                .join("inputs");
            let mut paths = json!({});
            let mut trees = json!({});
            let mut targets = json!({});
            for repo in doc["repos"].as_array().unwrap() {
                let name = repo["repo"].as_str().unwrap();
                paths[name] = json!([plans::FILE]);
                trees[name] = json!({"base_tree":repo["target"]["base_tree"],"tree":repo["tree"]});
                targets[name] = json!({"workspace":inputs.join("src").join(name)});
            }
            let evidence: strata_flow::run::Evidence = serde_json::from_value(json!({
                "run_id":run,"round":1,"scope":"code",
                "version":{"plan_id":self.plan,"repos":trees,"inputs":"b".repeat(64)}
            }))
            .unwrap();
            let version = serde_json::to_string(&evidence.version).unwrap();
            let verdict = format!(
                r#"{{"schema_version":2,"run_id":"{run}","kind":"review","round":1,"scope":"code","version":{version},"status":"approved","blocking":0,"non_blocking":0,"summary":"synthetic-private-review","findings":"findings.md","created":"{AT}"}}"#
            );
            let save = |name: &str, doc: Value| {
                put(&self.dir.join(name), &serde_json::to_vec(&doc).unwrap())
            };
            put(&self.dir.join(".lock"), b"");
            put(&self.dir.join("flow/run.lock"), b"123\n");
            put(
                &self.dir.join("reviews/r1-code/verdict.json"),
                verdict.as_bytes(),
            );
            save(
                "manifest.json",
                json!({
                    "schema_version":1,"run_id":run,"created":AT,"updated":AT,"created_by":{"pid":123},
                    "flow":"ship","session":session,"ticket":null,"repos":{},"root":self.dir,"state":"open",
                    "closed_at":null,"session_gone_at":null,"retention":{"keep_days":14},"steps":[],"reviews":[]
                }),
            );
            save(
                "reviews/r1-code/request.json",
                json!({
                    "schema_version":2,"run_id":run,"round":1,"scope":"code","version":evidence.version,
                    "created":AT,"target":{"session":session,"repos":targets,"diff_hint":inputs.join("diff.json")},
                    "previous":null,"expects":{"findings":"findings.md","verdict":"verdict.json"}
                }),
            );
            save(
                "flow/resolved.json",
                json!({
                    "schema_version":1,"name":"ship","repo":doc["repos"][0]["repo"],
                    "strict_publish":{"paths":paths,"tests":["unit"]},
                    "steps":[{"name":"unit","run":"exit 1"},
                        {"name":"review","review_loop":{"scope":"code","review":{"run":"exit 1"},"fix":{"run":"exit 1"}}},
                        {"name":"publish","gate":"publish"}]
                }),
            );
            let step = |index, name, exit: Option<i32>, why: Option<&str>| {
                json!({
                    "index":index,"name":name,"status":"ok","attempts":1,"exit":exit,"reason":why,
                    "started":AT,"ended":AT,"evidence":evidence
                })
            };
            save(
                "flow/run.json",
                json!({
                    "schema_version":2,"run_id":run,"state":"completed","flow":"ship","session":session,
                    "seq":2,"created":AT,"updated":AT,"day_anchor":"2026-12-29",
                    "cursor":{"step":3,"name":"publish","attempt":1,"phase":"done","review_round":1},
                    "steps":[step(1,"unit",Some(0),None),step(2,"review",None,None),step(3,"publish",None,Some("plan_done"))],
                    "vars":{"private":"synthetic-private-input"},"verdict":verdict,"evidence":evidence,"skip":[],"locks":[],
                    "transitions":[{"seq":1,"to":"running","at":AT},{"seq":2,"from":"running","to":"completed","at":AT}]
                }),
            );
        }

        fn offer(&self, core: &Core, plan: &PlanId, clock: &Clock) {
            let repos: Vec<_> = self.bindings.keys().cloned().collect();
            assert!(core.offer_memory_for_test(
                run(),
                plan.clone(),
                self.session.clone(),
                &repos,
                clock.wall
            ));
        }

        fn repo(&self, core: &Core, repo: &str) -> PathBuf {
            core.store
                .root()
                .join("memory/v1/repos")
                .join(self.bindings[&repo_name(repo)].key())
        }

        fn notes(&self, core: &Core, repo: &str) -> usize {
            let name = repo_name(repo);
            let edition = vault::read(core, &name, &self.bindings[&name]).unwrap();
            let Some(edition) = edition else { return 0 };
            for bytes in edition
                .bundle()
                .values()
                .map(Vec::as_slice)
                .chain([edition.manifest()])
            {
                let text = std::str::from_utf8(bytes).unwrap();
                for marker in [
                    "synthetic-private",
                    run().as_str(),
                    self.plan.as_str(),
                    self.session.as_str(),
                    plans::FILE,
                ] {
                    assert!(!text.contains(marker));
                }
            }
            edition.bundle().len() - 3
        }

        fn seed(&self, core: &Core, repo: &str) {
            let name = repo_name(repo);
            let pinned = core.store.publish_plan(&self.plan).unwrap().unwrap();
            let old = format::project(
                &self.bindings[&name],
                pinned.repo(&name).unwrap(),
                &Evidence {
                    run: &run(),
                    plan: &plan(520),
                    round: 1,
                    scope: "code",
                    inputs: &"a".repeat(64).try_into().unwrap(),
                    commit: &"a".repeat(40).try_into().unwrap(),
                    outcome: Outcome::Committed,
                    completed_at: SystemTime::UNIX_EPOCH + Duration::from_secs(1),
                },
            )
            .unwrap();
            assert!(vault::publish_for_test(core, &name, old, |_| Ok(())).unwrap());
            let dir = self.repo(core, repo);
            wait_for_flock_release(&dir);
            wait_for_flock_release(&dir.join(".lock"));
        }
    }

    #[test]
    fn only_the_explicitly_offered_final_plan_writes_and_nothing_redelivers() {
        let fx = Dfx::new();
        let (confirmer, prompts, _) = fx.confirmer(vec![]);
        let core = fx.prepare_with(confirmer).unwrap();
        let clock = Clock::new(&core);
        let mut worker = Worker::attach(&core).unwrap();
        let delivery = Delivery::new(&core, &["tool"]);
        let before = || {
            (
                core.store.publishes().unwrap(),
                core.store.sync_counts(),
                plans::origin(&fx, "tool"),
            )
        };
        let original = before();
        assert!(clock.polls(&mut worker, 0).is_empty());
        assert!(!core.store.root().join("memory").exists());
        delivery.offer(&core, &plan(0), &clock);
        assert_eq!(clock.polls(&mut worker, 1), [plan(0)]);
        assert!(files(&pending(&core)).is_empty());
        assert_eq!(delivery.notes(&core, "tool"), 0);
        let held = File::open(delivery.dir.join("flow/run.lock")).unwrap();
        held.try_lock().unwrap();
        delivery.offer(&core, &delivery.plan, &clock);
        assert_eq!(clock.polls(&mut worker, 2), [delivery.plan.clone()]);
        assert_eq!(delivery.notes(&core, "tool"), 0);
        let locator = fs::read_to_string(one(&core)).unwrap();
        assert!(!locator.contains("synthetic-private"));
        held.unlock().unwrap();
        assert_eq!(clock.polls(&mut worker, 3), [delivery.plan.clone()]);
        assert_eq!(delivery.notes(&core, "tool"), 1);
        assert!(files(&pending(&core)).is_empty());
        assert_eq!(before(), original);
        assert!(prompts.shown().is_empty());
    }

    fn restart_at_switch(after: bool) {
        let fx = Dfx::new();
        let core = fx.prepare().unwrap();
        let clock = Clock::new(&core);
        let delivery = Delivery::new(&core, &["tool"]);
        delivery.seed(&core, "tool");
        let repo = delivery.repo(&core, "tool");
        let head = repo.join("CURRENT");
        let old = fs::read(&head).unwrap();
        let mut worker = Worker::attach(&core).unwrap();
        delivery.offer(&core, &delivery.plan, &clock);
        let mut switched = false;
        let mut fault = false;
        clock.step(&mut worker, 0, |event| {
            if let Event::Write(_, step) = event {
                switched |= step == Step::Switch;
                if switched && step == if after { Step::Sync } else { Step::Switch } {
                    fault = true;
                    return Err(io::ErrorKind::Interrupted.into());
                }
            }
            Ok(())
        });
        assert!(fault);
        assert_eq!(
            core.memory_failure_for_test(&repo_name("tool")),
            Some(if after {
                "memory_outcome_unknown"
            } else {
                "memory_io"
            })
        );
        let observed = fs::read(&head).unwrap();
        assert_eq!(observed != old, after);
        assert_eq!(delivery.notes(&core, "tool"), if after { 2 } else { 1 });
        assert_eq!(files(&pending(&core)).len(), 1);
        drop(worker);
        core.close().unwrap();

        let core = fx.prepare().unwrap();
        let mut restarted = Worker::attach(&core).unwrap();
        let mut switches = 0;
        clock.step(&mut restarted, 1, |event| {
            if matches!(event, Event::Write(_, Step::Switch)) {
                switches += 1;
            }
            Ok(())
        });
        assert_eq!(switches, usize::from(!after));
        assert_ne!(fs::read(&head).unwrap(), old);
        assert_eq!(delivery.notes(&core, "tool"), 2);
        assert!(files(&pending(&core)).is_empty());
        assert_eq!(files(&repo).len(), 3);
        assert_eq!(files(&repo.join("editions")).len(), 1);
    }

    #[test]
    fn restart_before_the_switch_rebuilds_the_missing_entry() {
        restart_at_switch(false);
    }

    #[test]
    fn restart_after_the_switch_settles_cleanup_without_a_second_switch() {
        restart_at_switch(true);
    }

    #[test]
    fn a_busy_first_repo_cannot_starve_another_or_rewrite_it_after_restart() {
        let fx = Dfx::with(&["api", "web"]);
        let core = fx.prepare().unwrap();
        let clock = Clock::new(&core);
        let delivery = Delivery::new(&core, &["api", "web"]);
        delivery.seed(&core, "api");
        let api = File::open(delivery.repo(&core, "api").join(".lock")).unwrap();
        api.try_lock().unwrap();
        let mut worker = Worker::attach(&core).unwrap();
        delivery.offer(&core, &delivery.plan, &clock);
        assert_eq!(clock.polls(&mut worker, 0), [delivery.plan.clone()]);
        assert_eq!(delivery.notes(&core, "api"), 1);
        assert_eq!(delivery.notes(&core, "web"), 1);
        assert_eq!(
            core.memory_failure_for_test(&repo_name("api")),
            Some("memory_locked")
        );
        assert_eq!(core.memory_failure_for_test(&repo_name("web")), None);
        let web = delivery.repo(&core, "web");
        let pointer = fs::metadata(web.join("CURRENT")).unwrap().ino();
        assert_eq!(files(&pending(&core)).len(), 1);
        drop(worker);
        api.unlock().unwrap();
        core.close().unwrap();

        let core = fx.prepare().unwrap();
        let mut restarted = Worker::attach(&core).unwrap();
        // The lock on the already complete member must not prevent
        // retirement once the missing member is accounted for.
        let settled = File::open(web.join(".lock")).unwrap();
        settled.try_lock().unwrap();
        let mut writes = BTreeSet::new();
        clock.step(&mut restarted, 1, |event| {
            if let Event::Write(repo, Step::Write) = event {
                writes.insert(repo.to_string());
            }
            Ok(())
        });
        assert_eq!(writes, BTreeSet::from(["api".to_owned()]));
        assert_eq!(delivery.notes(&core, "api"), 2);
        assert_eq!(delivery.notes(&core, "web"), 1);
        assert_eq!(fs::metadata(web.join("CURRENT")).unwrap().ino(), pointer);
        assert_eq!(core.memory_failure_for_test(&repo_name("web")), None);
        assert!(files(&pending(&core)).is_empty());
    }

    #[test]
    fn a_pruned_source_after_partial_fan_out_leaves_only_the_settled_entry() {
        let fx = Dfx::with(&["api", "web"]);
        let core = fx.prepare().unwrap();
        let clock = Clock::new(&core);
        let delivery = Delivery::new(&core, &["api", "web"]);
        let mut worker = Worker::attach(&core).unwrap();
        delivery.offer(&core, &delivery.plan, &clock);
        clock.step(&mut worker, 0, |event| match event {
            Event::Write(repo, Step::InstallRepo) if repo.as_str() == "web" => {
                Err(io::ErrorKind::Interrupted.into())
            }
            _ => Ok(()),
        });
        assert_eq!(delivery.notes(&core, "api"), 1);
        assert_eq!(delivery.notes(&core, "web"), 0);
        assert_eq!(files(&pending(&core)).len(), 1);
        fs::remove_dir_all(&delivery.dir).unwrap();
        assert_eq!(clock.polls(&mut worker, 1), [delivery.plan.clone()]);
        assert!(files(&pending(&core)).is_empty());
        assert_eq!(delivery.notes(&core, "api"), 1);
        assert_eq!(delivery.notes(&core, "web"), 0);
        assert!(!delivery.dir.exists());
    }
}

#[test]
fn unpublished_staging_is_discarded_after_a_crash_and_never_used_as_evidence() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let clock = Clock::new(&core);
    source(&core, "running");
    let mut worker = Worker::attach(&core).unwrap();
    assert!(offer(&core, 0, clock.wall));
    clock.step(&mut worker, 0, |event| {
        if let Event::Staged = event {
            panic!("injected interruption before the pending rename");
        }
        Ok(())
    });
    assert_eq!(one(&core).extension().unwrap(), "tmp");
    drop(worker);
    core.close().unwrap();
    let core = fx.prepare().unwrap();
    let mut restarted = Worker::attach(&core).unwrap();
    assert!(clock.polls(&mut restarted, 1).is_empty());
    assert!(files(&pending(&core)).is_empty());
    assert!(!core.store.root().join("memory/v1/repos").exists());
}

#[test]
fn a_panicking_poll_releases_admission_and_resumes_the_persisted_record() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let clock = Clock::new(&core);
    let mut worker = Worker::attach(&core).unwrap();
    source(&core, "running");
    assert!(offer(&core, 0, clock.wall));
    let mut injected = false;
    clock.step(&mut worker, 0, |event| {
        if let Event::Poll(_) = event {
            injected = true;
            panic!("injected failed observation");
        }
        Ok(())
    });
    assert!(injected);
    let file = one(&core);
    let before = fs::read(&file).unwrap();
    assert!(core.memory_running_for_test());
    assert!(clock.polls(&mut worker, 0).is_empty());
    assert_eq!(clock.polls(&mut worker, 1), [plan(0)]);
    assert_eq!(fs::read(&file).unwrap(), before);
    source(&core, "failed");
    assert_eq!(clock.polls(&mut worker, 2), [plan(0)]);
    assert!(!file.exists());
}

#[test]
fn stalled_storage_does_not_hold_the_offer_lock() {
    use std::sync::mpsc::channel;

    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let clock = Clock::new(&core);
    let mut worker = Worker::attach(&core).unwrap();
    source(&core, "running");
    assert!(offer(&core, 0, clock.wall));
    let (entered, stalled) = channel();
    let (release, wait) = channel();
    let (reply, result) = channel();
    let timeout = Duration::from_secs(5);
    std::thread::scope(|scope| {
        let clock = &clock;
        let core = &core;
        scope.spawn(move || {
            let mut once = true;
            clock.step(&mut worker, 0, |event| {
                if once && matches!(event, Event::Staged) {
                    once = false;
                    entered.send(()).unwrap();
                    wait.recv_timeout(timeout * 2).unwrap();
                }
                Ok(())
            });
        });
        stalled.recv_timeout(timeout).unwrap();
        scope.spawn(move || {
            let coalesced = offer(core, 0, clock.wall);
            let new = offer(core, 1, clock.wall);
            let _ = reply.send((coalesced, new, core.memory_queue_for_test()));
        });
        let offered = result.recv_timeout(timeout);
        release.send(()).unwrap();
        assert_eq!(offered.unwrap(), (true, true, 2));
    });
    assert_eq!(files(&pending(&core)).len(), 2);
}

#[test]
fn parent_replacement_during_staging_cannot_redirect_a_pending_write_or_cleanup() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let clock = Clock::new(&core);
    let mut worker = Worker::attach(&core).unwrap();
    source(&core, "running");
    assert!(offer(&core, 0, clock.wall));
    let moved = fx.sb.path("detached");
    let mut polls = 0;
    clock.step(&mut worker, 0, |event| {
        match event {
            Event::Staged => {
                fs::rename(pending(&core), &moved)?;
                symlink(&moved, pending(&core))?;
            }
            Event::Poll(_) => polls += 1,
            _ => (),
        }
        Ok(())
    });
    assert_eq!(polls, 0);
    let temp = files(&moved).pop().unwrap();
    assert_eq!(temp.extension().unwrap(), "tmp");
    let before = fs::read(&temp).unwrap();
    assert!(clock.polls(&mut worker, 1).is_empty());
    assert_eq!(fs::read(&temp).unwrap(), before);
    assert!(pending(&core).is_symlink());
    assert!(!core.store.root().join("memory/v1/repos").exists());
}

#[test]
fn an_unchanged_root_path_with_a_new_directory_never_adopts_old_pending_files() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let clock = Clock::new(&core);
    let mut worker = Worker::attach(&core).unwrap();
    source(&core, "running");
    assert!(offer(&core, 0, clock.wall));
    assert_eq!(clock.polls(&mut worker, 0), [plan(0)]);
    let file = one(&core);
    let original = fs::read(&file).unwrap();
    drop(worker);
    core.close().unwrap();

    let old = fx.sb.path("first-store");
    let root = &fx.config.paths.root;
    fs::rename(root, &old).unwrap();
    fs::create_dir(root).unwrap();
    // Keep every child, including the store and handoff, at its old path.
    // Only the root directory's identity changes.
    for child in files(&old) {
        fs::rename(&child, root.join(child.file_name().unwrap())).unwrap();
    }
    let core = fx.prepare().unwrap();
    let mut worker = Worker::attach(&core).unwrap();
    assert!(clock.polls(&mut worker, 1).is_empty());
    assert_eq!(fs::read(&file).unwrap(), original);
    assert!(!root.join("memory/v1/repos").exists());
}

#[test]
fn unbound_and_oversized_offers_are_refused_before_creating_memory() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let clock = Clock::new(&core);
    let _worker = Worker::attach(&core).unwrap();
    for repos in [
        vec![],
        vec![repo_name("missing")],
        vec![repo_name("tool"), repo_name("tool")],
        vec![repo_name(&"a".repeat(65536))],
    ] {
        assert!(!core.offer_memory_for_test(run(), plan(0), session(), &repos, clock.wall));
    }
    assert_eq!(core.memory_queue_for_test(), 0);
    assert!(!core.store.root().join("memory").exists());
}

#[test]
fn worker_warnings_are_rate_limited_fixed_labels_without_source_data() {
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Trace(Arc<Mutex<Vec<String>>>);

    impl tracing::Subscriber for Trace {
        fn enabled(&self, meta: &tracing::Metadata<'_>) -> bool {
            meta.target().ends_with("memory::worker")
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::Id {
            tracing::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::Id, _: &tracing::Id) {}
        fn enter(&self, _: &tracing::Id) {}
        fn exit(&self, _: &tracing::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            let mut text = String::new();
            event.record(
                &mut |_: &tracing::field::Field, value: &dyn std::fmt::Debug| {
                    text.push_str(&format!("{value:?}"));
                },
            );
            self.0.lock().unwrap().push(text);
        }
    }

    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let clock = Clock::new(&core);
    let mut worker = Worker::attach(&core).unwrap();
    let file = source(&core, "running");
    put(&file, b"{\"private\":\"synthetic-private-malformed\"");
    let trace = Trace::default();
    let _guard = tracing::subscriber::set_default(trace.clone());
    for t in [0, 1, 59, 60] {
        assert!(offer(&core, 0, clock.wall));
        assert_eq!(clock.polls(&mut worker, t), [plan(0)]);
    }
    let events = trace.0.lock().unwrap();
    assert_eq!(events.len(), 2);
    for line in &*events {
        assert!(line.contains("memory_evidence_missing"));
        for marker in [
            "synthetic-private",
            "tool",
            run().as_str(),
            session().as_str(),
            plan(0).as_str(),
            "/",
        ] {
            assert!(!line.contains(marker));
        }
    }
}
