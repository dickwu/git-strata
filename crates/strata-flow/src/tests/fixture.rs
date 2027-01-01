//! Fakes for the engine's caller-supplied parts, and a harness that runs a
//! flow in a temporary handoff root.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use strata_handoff::{CandidateVersion, Layout, RepoVersion};
use strata_types::{BlobId, Code, PlanId, RepoName, RunId, SessionId, StrataError, TreeOid};

use crate::cutoff::{Clock, LocalTime};
use crate::exec::Limits;
use crate::run::{Notice, Notifier, Queue, RunFile};
use crate::runner::{
    self, Context, Engine, Host, LockRequest, Locks, NewRun, Plan, PlanState, Proposal,
    ProposalState, RepoPaths, Resume,
};
use crate::{Flow, Result, StrictPublish};

pub(super) const RUN_ID: &str = "r-abcdefgh23";

pub(super) struct TempDir(pub(super) PathBuf);

impl TempDir {
    pub(super) fn new(tag: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let path =
            std::env::temp_dir().join(format!("strata-flow-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o700)).unwrap();
        Self(path.canonicalize().unwrap())
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(super) fn run_id() -> RunId {
    RunId::try_from(RUN_ID.to_owned()).unwrap()
}

/// A handoff run directory under `dir`, as the caller creates it.
pub(super) fn layout(dir: &Path) -> Layout {
    let layout = Layout::new(dir, run_id());
    fs::create_dir_all(layout.run_dir()).unwrap();
    fs::set_permissions(layout.run_dir(), Permissions::from_mode(0o700)).unwrap();
    layout
}

/// `f`, again while it fails with `Busy` / `flow_running`, for up to 5 s.
///
/// Tests run in parallel threads, and a child spawned by any of them holds a
/// copy of every descriptor in the process, other tests' `run.lock`
/// included, until its exec closes them. A run lock dropped and taken again
/// at once can therefore look held for a moment. A lock that is really
/// leaked still fails after the wait.
pub(super) fn retry_busy<T>(mut f: impl FnMut() -> Result<T>) -> Result<T> {
    for _ in 0..500 {
        match f() {
            Err(e)
                if e.code == Code::Busy
                    && e.detail
                        .as_ref()
                        .is_some_and(|d| d["reason"] == "flow_running") =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            other => return other,
        }
    }
    f()
}

// ----- clock ---------------------------------------------------------------

/// Wall time that moves only when told to, or when the engine sleeps. Local
/// time is UTC, so tests do not depend on the machine's time zone.
pub(super) struct TestClock {
    now: Mutex<SystemTime>,
    slept: Mutex<Duration>,
}

impl TestClock {
    pub(super) fn at(year: i32, month: u8, day: u8, hour: u8, minute: u8) -> Self {
        Self {
            now: Mutex::new(utc(year, month, day, hour, minute)),
            slept: Mutex::new(Duration::ZERO),
        }
    }

    pub(super) fn set(&self, year: i32, month: u8, day: u8, hour: u8, minute: u8) {
        *self.now.lock().unwrap() = utc(year, month, day, hour, minute);
    }

    pub(super) fn slept(&self) -> Duration {
        *self.slept.lock().unwrap()
    }
}

impl Clock for TestClock {
    fn now(&self) -> SystemTime {
        *self.now.lock().unwrap()
    }

    fn local(&self, at: SystemTime) -> Result<LocalTime> {
        let secs = at.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs() as i64;
        let (year, month, day) = civil_from_days(secs.div_euclid(86_400));
        let of_day = secs.rem_euclid(86_400);
        Ok(LocalTime {
            year,
            month,
            day,
            hour: (of_day / 3600) as u8,
            minute: (of_day % 3600 / 60) as u8,
        })
    }

    fn sleep(&self, duration: Duration) {
        *self.now.lock().unwrap() += duration;
        *self.slept.lock().unwrap() += duration;
    }
}

fn utc(year: i32, month: u8, day: u8, hour: u8, minute: u8) -> SystemTime {
    let days = days_from_civil(year, month, day);
    let secs = days * 86_400 + i64::from(hour) * 3600 + i64::from(minute) * 60;
    SystemTime::UNIX_EPOCH + Duration::from_secs(secs as u64)
}

// Howard Hinnant's civil calendar algorithms.
fn days_from_civil(year: i32, month: u8, day: u8) -> i64 {
    let y = i64::from(year) - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (i64::from(month) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i32, u8, u8) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year as i32, month as u8, day as u8)
}

// ----- notifier ------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Sent {
    pub(super) event: String,
    pub(super) event_id: String,
    pub(super) status: String,
    pub(super) reason: Option<String>,
    pub(super) step: Option<String>,
    pub(super) gate: Option<String>,
    pub(super) command: Option<String>,
    pub(super) summary: Option<String>,
    pub(super) diagnostics: Option<strata_types::FlowDiagnostics>,
    pub(super) also: Option<String>,
}

/// Records every event. With `run_json` set it checks write-before-send:
/// the event must already be on disk, still `pending`, when it is emitted.
#[derive(Default)]
pub(super) struct Recorder {
    pub(super) sent: Vec<Sent>,
    pub(super) fail: bool,
    pub(super) attempts: usize,
    pub(super) run_json: Option<PathBuf>,
}

impl Recorder {
    pub(super) fn events(&self) -> Vec<(String, Option<String>)> {
        self.sent
            .iter()
            .map(|s| (s.event.clone(), s.reason.clone()))
            .collect()
    }
}

impl Notifier for Recorder {
    fn emit(&mut self, notice: &Notice<'_>) -> Result<()> {
        self.attempts += 1;
        if let Some(path) = &self.run_json {
            let disk: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            assert!(
                pending_on_disk(&disk, notice.seq, notice.event_id),
                "event {} was emitted before run.json recorded it as pending",
                notice.event_id
            );
        }
        if self.fail {
            return Err(StrataError::new(Code::Unknown, "webhook down"));
        }
        let action = notice.action_required;
        self.sent.push(Sent {
            event: notice.event.to_owned(),
            event_id: notice.event_id.to_owned(),
            status: notice.status.to_owned(),
            reason: notice.reason.map(str::to_owned),
            step: notice.step.clone(),
            gate: action.and_then(|a| a.gate.clone()),
            command: action.and_then(|a| a.command.clone()),
            summary: notice.summary.map(str::to_owned),
            diagnostics: notice.diagnostics.cloned(),
            also: notice.also.map(str::to_owned),
        });
        Ok(())
    }
}

pub(super) fn pending_on_disk(disk: &Value, seq: u64, event_id: &str) -> bool {
    let matches = |v: &Value| {
        v["seq"] == json!(seq) && v["event_id"] == json!(event_id) && v["notify"] == "pending"
    };
    disk["transitions"].as_array().unwrap().iter().any(matches)
        || disk["steps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| matches(&s["event"]))
}

// ----- locks and host ------------------------------------------------------

type ReleaseHook = Box<dyn FnMut(&str)>;

#[derive(Default)]
pub(super) struct FakeLocks {
    pub(super) busy: BTreeSet<String>,
    pub(super) lost: BTreeSet<String>,
    pub(super) calls: Vec<String>,
    /// Number of `enqueue` polls that report `can_claim: false` before promoting.
    pub(super) queue_waits: usize,
    /// What the next `enqueue` polls fail with, before any of them succeeds.
    pub(super) queue_errors: VecDeque<StrataError>,
    /// Called on every `enqueue`, before it answers.
    pub(super) on_enqueue: Option<Box<dyn FnMut()>>,
    /// What the next `release` calls fail with.
    pub(super) release_errors: VecDeque<StrataError>,
    /// The run whose lease of the lock expired without a release.
    pub(super) lapsed_run: Option<RunId>,
    /// Called with the name of every released lock.
    pub(super) on_release: Option<ReleaseHook>,
}

/// What the CLI's lock client returns while the daemon cannot answer.
pub(super) fn away(reason: &str) -> StrataError {
    StrataError::new(Code::Busy, "the daemon is away").with_detail(json!({"reason": reason}))
}

impl Locks for FakeLocks {
    fn acquire(&mut self, request: &LockRequest<'_>) -> Result<Option<String>> {
        self.calls.push(format!("acquire {}", request.name));
        if self.busy.contains(request.name) {
            return Err(StrataError::new(Code::Busy, "held")
                .with_detail(json!({"reason": "flow_lock_held"})));
        }
        Ok(Some(format!("lease-{}", request.name)))
    }

    fn suspend(&mut self, name: &str, lease_id: Option<&str>, hold_secs: u64) -> Result<()> {
        assert_eq!(lease_id, Some(format!("lease-{name}").as_str()));
        self.calls.push(format!("suspend {name} {hold_secs}"));
        Ok(())
    }

    fn release(&mut self, name: &str, lease_id: Option<&str>) -> Result<()> {
        assert_eq!(lease_id, Some(format!("lease-{name}").as_str()));
        self.calls.push(format!("release {name}"));
        if let Some(hook) = &mut self.on_release {
            hook(name);
        }
        self.release_errors.pop_front().map_or(Ok(()), Err)
    }

    fn enqueue(
        &mut self,
        request: &LockRequest<'_>,
        queue: Queue,
    ) -> Result<crate::runner::QueueStatus> {
        self.calls.push(format!(
            "enqueue {} settle={}",
            request.name, queue.settle_secs
        ));
        if let Some(hook) = &mut self.on_enqueue {
            hook();
        }
        if let Some(e) = self.queue_errors.pop_front() {
            return Err(e);
        }
        if self.queue_waits > 0 {
            self.queue_waits -= 1;
            return Ok(crate::runner::QueueStatus {
                position: 1,
                promoted: false,
                can_claim: false,
                ready_in_ms: None,
                lapsed_run: None,
            });
        }
        Ok(crate::runner::QueueStatus {
            position: 1,
            promoted: true,
            can_claim: !self.busy.contains(request.name),
            ready_in_ms: Some(0),
            lapsed_run: self.lapsed_run.clone(),
        })
    }

    fn dequeue(&mut self, name: &str, _run_id: &RunId) -> Result<()> {
        self.calls.push(format!("dequeue {name}"));
        Ok(())
    }

    fn lost(&self, name: &str) -> bool {
        self.lost.contains(name)
    }
}

pub(super) struct FakeHost {
    pub(super) env: BTreeMap<String, String>,
    pub(super) workspace: PathBuf,
    pub(super) origin_reads: usize,
    /// Every dependency proposal, in any state.
    pub(super) deps: Vec<Proposal>,
    /// `proposals` fails with this, if set.
    pub(super) deps_down: bool,
    /// How many `repo_paths` calls fail before one succeeds.
    pub(super) repo_failures: usize,
    pub(super) plans: Vec<Plan>,
    pub(super) published: Vec<PlanId>,
    pub(super) confirm: bool,
    pub(super) unknown_after_commit: bool,
}

fn tree(value: &str) -> TreeOid {
    TreeOid::try_from(value.repeat(40)).unwrap()
}

fn inputs(value: &str) -> BlobId {
    BlobId::try_from(value.repeat(64)).unwrap()
}

impl FakeHost {
    fn source(&self) -> String {
        fs::read_to_string(self.workspace.join("file"))
            .unwrap()
            .trim()
            .to_ascii_lowercase()
    }
}

impl Host for FakeHost {
    fn prepare_plan(&mut self, _: &SessionId, request: &StrictPublish) -> Result<Plan> {
        let number = char::from(b'a' + self.plans.len() as u8);
        let plan = Plan {
            id: PlanId::try_from(format!("plan-aaaaaaa{number}")).unwrap(),
            repos: request
                .paths
                .keys()
                .map(|repo| {
                    (
                        repo.clone(),
                        RepoVersion {
                            base_tree: tree("0"),
                            tree: tree(&self.source()),
                        },
                    )
                })
                .collect(),
            state: PlanState::Ready,
        };
        self.plans.push(plan.clone());
        Ok(plan)
    }

    fn fetch_plan(&mut self, id: &PlanId, _: &SessionId, _: &StrictPublish) -> Result<Plan> {
        let plan = self
            .plans
            .iter()
            .find(|p| p.id == *id)
            .ok_or_else(|| StrataError::new(Code::Drift, "plan not found"))?;
        if plan.repos.values().any(|r| r.tree != tree(&self.source())) {
            return Err(StrataError::new(Code::Drift, "source changed")
                .with_detail(json!({"reason":"plan_expired","why":"source_changed"})));
        }
        Ok(plan.clone())
    }

    fn materialize(&mut self, plan: &Plan, root: &Path) -> Result<BlobId> {
        for repo in plan.repos.keys() {
            let src = root.join("inputs/src").join(repo.as_str());
            let base = root.join("inputs/base").join(repo.as_str());
            fs::create_dir_all(&src).unwrap();
            fs::create_dir_all(&base).unwrap();
            fs::write(src.join("file"), self.source()).unwrap();
            fs::write(base.join("file"), "0").unwrap();
        }
        fs::write(root.join("inputs/diff.json"), self.source()).unwrap();
        fs::create_dir(root.join("out")).unwrap();
        Ok(inputs(&self.source()))
    }

    fn verify_candidate(&mut self, root: &Path, version: &CandidateVersion) -> Result<()> {
        for (repo, v) in &version.repos {
            let file = root.join("inputs/src").join(repo.as_str()).join("file");
            let value = fs::read_to_string(&file).unwrap_or_default();
            if value.len() != 1
                || !matches!(value.as_str(), "a" | "b" | "c")
                || tree(&value) != v.tree
                || inputs(&value) != version.inputs
            {
                // Filesystem errors can also name the path in their message.
                let message = format!("{}: candidate changed", file.display());
                return Err(StrataError::new(Code::Drift, message).with_detail(
                    json!({"reason":"candidate_changed", "path":format!("src/{repo}/file")}),
                ));
            }
        }
        Ok(())
    }

    fn execute_plan(&mut self, id: &PlanId, after_human: bool) -> Result<()> {
        if self.confirm && !after_human {
            return Err(StrataError::new(Code::NotTty, "terminal required"));
        }
        self.published.push(id.clone());
        self.plans.iter_mut().find(|p| p.id == *id).unwrap().state = PlanState::Done;
        if self.unknown_after_commit {
            return Err(StrataError::new(Code::Unknown, "lost reply"));
        }
        Ok(())
    }

    fn env_var(&self, name: &str) -> Option<String> {
        self.env.get(name).cloned()
    }

    fn repo_paths(&mut self, _repo: &RepoName) -> Result<RepoPaths> {
        if self.repo_failures > 0 {
            self.repo_failures -= 1;
            return Err(StrataError::new(Code::Busy, "store busy"));
        }
        Ok(RepoPaths {
            workspace: self.workspace.clone(),
            main: self.workspace.join("main"),
        })
    }

    fn origin_head(&mut self) -> Result<String> {
        self.origin_reads += 1;
        Ok("0123abcd".into())
    }

    fn proposals(&mut self, repos: &[RepoName]) -> Result<Vec<Proposal>> {
        if self.deps_down {
            return Err(StrataError::new(Code::Unknown, "store unreadable"));
        }
        Ok(self
            .deps
            .iter()
            .filter(|p| repos.contains(&p.repo))
            .filter(|p| {
                matches!(
                    p.state,
                    ProposalState::Pending | ProposalState::AwaitingPublish
                )
            })
            .cloned()
            .collect())
    }

    fn proposal(&mut self, id: u64) -> Result<Option<Proposal>> {
        Ok(self.deps.iter().find(|p| p.id == id).cloned())
    }
}

// ----- harness -------------------------------------------------------------

pub(super) fn fast() -> Limits {
    Limits {
        poll: Duration::from_millis(20),
        term_grace: Duration::from_millis(500),
        kill_wait: Duration::from_secs(3),
        reader_grace: Duration::from_millis(300),
    }
}

/// A step that outlived its runner: a process that leads its own group.
pub(super) fn leftover_step() -> Child {
    Command::new("/bin/sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap()
}

/// A flow named `demo` with these steps and top-level fields.
pub(super) fn flow(extra: Value, steps: Value) -> Flow {
    let mut document = json!({"schema_version": 1, "name": "demo", "steps": steps});
    for (key, value) in extra.as_object().unwrap() {
        document[key] = value.clone();
    }
    serde_json::from_value(document).unwrap()
}

pub(super) struct Harness {
    pub(super) dir: TempDir,
    pub(super) clock: TestClock,
    pub(super) notifier: Recorder,
    pub(super) locks: FakeLocks,
    pub(super) host: FakeHost,
    pub(super) interrupt: Arc<AtomicBool>,
    pub(super) context: Context,
}

impl Harness {
    /// Starts at 2026-12-18 10:00 local time.
    pub(super) fn new() -> Self {
        let dir = TempDir::new("runner");
        let layout = layout(&dir.0);
        let workspace = dir.0.join("workspace");
        fs::create_dir(&workspace).unwrap();
        let context = Context {
            layout,
            session_dir: None,
            branch: Some("main".into()),
            home: dir.0.clone(),
            strata_bin: PathBuf::from("/usr/bin/false"),
        };
        Self {
            notifier: Recorder {
                run_json: Some(context.layout.run_json()),
                ..Recorder::default()
            },
            clock: TestClock::at(2026, 12, 18, 10, 0),
            locks: FakeLocks::default(),
            host: FakeHost {
                env: BTreeMap::new(),
                workspace,
                origin_reads: 0,
                deps: Vec::new(),
                deps_down: false,
                repo_failures: 0,
                plans: Vec::new(),
                published: Vec::new(),
                confirm: false,
                unknown_after_commit: false,
            },
            interrupt: Arc::new(AtomicBool::new(false)),
            context,
            dir,
        }
    }

    pub(super) fn home(&self) -> &Path {
        &self.dir.0
    }

    /// Write the script a step runs as `sh {{ home }}/<name>.sh`.
    pub(super) fn script(&self, name: &str, body: &str) {
        fs::write(self.dir.0.join(format!("{name}.sh")), body).unwrap();
    }

    pub(super) fn start(&mut self, flow: &Flow) -> Result<RunFile> {
        self.start_with(flow, NewRun::default())
    }

    pub(super) fn start_with(&mut self, flow: &Flow, new: NewRun) -> Result<RunFile> {
        retry_busy(|| self.try_start(flow, new.clone()))
    }

    /// One attempt, without [`retry_busy`].
    pub(super) fn try_start(&mut self, flow: &Flow, new: NewRun) -> Result<RunFile> {
        let mut engine = Engine::new(
            &self.clock,
            &mut self.notifier,
            &mut self.locks,
            &mut self.host,
            &self.interrupt,
        )
        .with_limits(fast());
        runner::start(&mut engine, &self.context, flow, new)
    }

    pub(super) fn resume(&mut self, flow: &Flow, options: Resume) -> Result<RunFile> {
        retry_busy(|| self.try_resume(flow, options.clone()))
    }

    fn try_resume(&mut self, flow: &Flow, options: Resume) -> Result<RunFile> {
        let mut engine = Engine::new(
            &self.clock,
            &mut self.notifier,
            &mut self.locks,
            &mut self.host,
            &self.interrupt,
        )
        .with_limits(fast());
        runner::resume(&mut engine, &self.context, flow, options)
    }

    /// What `flow run --detach` does before it starts the child.
    pub(super) fn prepare_detached(&mut self, flow: &Flow, new: NewRun) -> Result<RunFile> {
        retry_busy(|| {
            runner::prepare_detached(&self.clock, &self.context.layout, flow, new.clone())
        })
    }

    /// The detached child's whole run.
    pub(super) fn run_detached(&mut self, flow: &Flow) -> Result<RunFile> {
        retry_busy(|| self.try_run_detached(flow))
    }

    /// One attempt, without [`retry_busy`].
    pub(super) fn try_run_detached(&mut self, flow: &Flow) -> Result<RunFile> {
        let mut engine = Engine::new(
            &self.clock,
            &mut self.notifier,
            &mut self.locks,
            &mut self.host,
            &self.interrupt,
        )
        .with_limits(fast());
        runner::run_detached(&mut engine, &self.context, flow)
    }

    /// `flow cancel` of a run without a live runner.
    pub(super) fn cancel_offline(&mut self, flow: &Flow) -> Result<RunFile> {
        retry_busy(|| {
            let mut engine = Engine::new(
                &self.clock,
                &mut self.notifier,
                &mut self.locks,
                &mut self.host,
                &self.interrupt,
            )
            .with_limits(fast());
            runner::cancel_offline(&mut engine, &self.context, flow)
        })
    }

    pub(super) fn disk(&self) -> Value {
        serde_json::from_slice(&fs::read(self.context.layout.run_json()).unwrap()).unwrap()
    }

    pub(super) fn step_dir(&self, index: u8, name: &str) -> PathBuf {
        self.context
            .layout
            .step(index, name)
            .unwrap()
            .dir()
            .to_path_buf()
    }
}

/// A step that runs `sh {{ home }}/<name>.sh`, plus `extra` fields.
pub(super) fn scripted(name: &str, extra: Value) -> Value {
    let mut step = json!({"name": name, "run": format!("sh {{{{ home }}}}/{name}.sh")});
    for (key, value) in extra.as_object().unwrap() {
        step[key] = value.clone();
    }
    step
}

pub(super) fn envelope(code: &str, reason: Option<&str>, command: Option<&str>) -> String {
    let mut detail = serde_json::Map::new();
    if let Some(reason) = reason {
        detail.insert("reason".into(), json!(reason));
    }
    if let Some(command) = command {
        detail.insert("command".into(), json!(command));
    }
    json!({"ok": false, "data": null, "error": {"code": code, "message": "refused", "detail": detail}})
        .to_string()
}
