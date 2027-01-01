//! `git-strata flow` (DESIGN §4.13): `run`, `status`, `resume` and
//! `run --dry-run`. The engine (`strata_flow::runner`) drives the state
//! machine; this file supplies what it must not decide itself: the layered
//! documents, the run directory (`strata-handoff`), the daemon's named locks
//! with their heartbeat, `webhook_emit`, repo paths, the clock and the
//! SIGINT/SIGTERM flag. Children get stdin `/dev/null` and never a terminal:
//! a gated command inside a flow meets `NotTty` and the run waits for a human.
//!
//! `run.json` may hold sensitive variable values. Nothing here prints them:
//! progress on stderr names events and steps only, and `flow status` leaves
//! `vars` out.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use strata_flow::cutoff::SystemClock;
use strata_flow::run::{
    self as flow_run, LockState, NoNotifier, Notice, Notifier, Queue, RunFile, RunLock,
};
use strata_flow::runner::{
    self, Context, Engine, Host, LockRequest, Locks, NewRun, NoLocks, Plan, Proposal,
    ProposalState, QueueStatus, RepoPaths, Resume,
};
use strata_flow::{
    AssembledFlow, Flow, Layers, RunState, Step, StrictPublish, ValidationContext, WebhookOverride,
    render_raw, render_shell, scan_template,
};
use strata_handoff::layout::{self, valid_step_name};
use strata_handoff::{CandidateVersion, HandoffFile, Layout, io_error};
use strata_types::{BlobId, Code, Config, PlanId, RepoName, RunId, SessionId, StrataError};

use crate::args::{FlowCmd, FlowRunArgs};
use crate::ctx::Ctx;
use crate::envelope::Envelope;
use crate::rpc::{self, CallError, Kind};
use crate::{Result, handoff, interrupt, publish_plan, ro};

mod candidate;
mod detach;

/// A layer file larger than this is refused rather than read.
const LAYER_MAX_BYTES: u64 = 256 * 1024;
/// While the daemon is down or draining, a renewal is retried this often (§4.9).
const RENEW_RETRY: Duration = Duration::from_secs(10);
/// How long one renewal may wait for the daemon.
const RENEW_BUDGET: Duration = Duration::from_secs(5);
/// How long one request of the lock queue may take. A daemon that hangs must
/// not keep a queued run from stopping.
const QUEUE_BUDGET: Duration = Duration::from_secs(5);
/// How long `flow cancel` waits for the runner: its step has `TERM_GRACE` to
/// end before it is killed, and then the runner gives up its locks.
const CANCEL_WAIT: Duration = strata_flow::exec::TERM_GRACE.saturating_add(Duration::from_secs(10));
/// How often the heartbeat thread looks at its leases.
const HEARTBEAT_SLICE: Duration = Duration::from_millis(100);
/// The daemon's default lease, when a reply does not say.
const DEFAULT_TTL_S: u64 = 120;
/// The daemon's ceiling for a suspended lock's hold.
const MAX_HOLD_S: u64 = 86400;

pub(crate) fn run(ctx: &Ctx, cmd: FlowCmd) -> Result<Envelope> {
    match cmd {
        FlowCmd::Run(args) => run_flow(ctx, *args),
        FlowCmd::Status { run, session, all } => {
            status(ctx, run.as_deref(), session.as_deref(), all)
        }
        FlowCmd::Resume {
            run,
            rerun,
            skip,
            abort,
        } => resume(ctx, &run, None, Resume { rerun, skip, abort }),
        FlowCmd::Cancel { run } => cancel(ctx, &run),
        FlowCmd::DetachedRun { run } => detached_run(ctx, &run),
    }
}

// ----- errors ---------------------------------------------------------------

/// `InvalidInput` / `flow_invalid` in the shape of the static checks.
/// Never quotes a value from the command line or a layer file.
fn flow_invalid(rule: &str, field: &str, message: &str) -> StrataError {
    StrataError::new(Code::InvalidInput, message).with_detail(json!({
        "reason": "flow_invalid", "rule": rule, "step": null, "field": field, "message": message
    }))
}

fn parse_run_id(id: &str) -> Result<RunId> {
    RunId::try_from(id.to_owned()).map_err(|e| crate::cmds::invalid("flow_run", e.message))
}

fn reason_of(e: &StrataError) -> Option<&str> {
    e.detail
        .as_ref()
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str)
}

// ----- flow run -------------------------------------------------------------

fn run_flow(ctx: &Ctx, args: FlowRunArgs) -> Result<Envelope> {
    if let Some(id) = &args.resume {
        if args.skip.len() > 1 {
            return Err(crate::cmds::invalid(
                "flow_resume_choice",
                "with --resume, --skip names only the step the run stopped at",
            ));
        }
        let options = Resume {
            rerun: None,
            skip: args.skip.into_iter().next(),
            abort: false,
        };
        return resume(ctx, id, Some(&args.name), options);
    }
    let config = ctx.config()?;
    let loaded = load(ctx, &config, &args)?;
    if args.dry_run {
        return Ok(Envelope::ok(dry_run(ctx, &config, &loaded)));
    }
    // With --wait-pid, --settle-secs is the post-exit settle delay and does
    // not by itself put the run in the lock queue.
    let queue = args.queue || (args.settle_secs.is_some() && args.wait_pid.is_none());
    let settle_secs = args.settle_secs.unwrap_or(0);
    let wait_pid = match args.wait_pid {
        Some(0) => {
            return Err(
                StrataError::new(Code::InvalidInput, "--wait-pid must be a positive PID")
                    .with_detail(json!({"reason": "flow_wait_pid", "pid": 0})),
            );
        }
        Some(pid) if pid > i32::MAX as u32 => {
            return Err(
                StrataError::new(Code::InvalidInput, "--wait-pid is not a valid PID")
                    .with_detail(json!({"reason": "flow_wait_pid", "pid": pid})),
            );
        }
        // Captured now, before a detached child starts, so PID reuse later
        // cannot be mistaken for the original process.
        Some(pid) => Some(strata_flow::run::WaitPid {
            pid,
            start: strata_flow::prewait::process_start(pid),
            identity: strata_flow::prewait::process_identity(pid),
            settle_secs: u64::from(settle_secs),
            gone_at_start: strata_flow::prewait::process_gone(pid),
        }),
        None => None,
    };
    if settle_secs > 600 {
        return Err(
            StrataError::new(Code::InvalidInput, "settle_secs must be 0 to 600")
                .with_detail(json!({"reason": "flow_lock_settle_secs", "max": 600})),
        );
    }
    let flow = &loaded.assembled.flow;
    if queue && flow.lock.is_none() {
        return Err(crate::cmds::invalid(
            "flow_queue_needs_lock",
            "--queue and --settle-secs wait for the flow's lock, but this flow has no `lock`",
        ));
    }
    // The delay passes once. With --wait-pid it follows the exit of the
    // process, unless that is over already.
    let after_exit = wait_pid.as_ref().is_some_and(|w| !w.gone_at_start);
    let queue_settle = if after_exit { 0 } else { settle_secs };
    require_features(ctx, &config, flow, queue)?;
    let store = loaded.store?;
    let (layout, manifest, _pruned) = handoff::create_run(
        &config,
        &store,
        loaded.session.clone(),
        Some(flow.name.clone()),
        None,
        flow.handoff.as_ref().map(|r| r.keep_days),
    )?;
    drop(store);
    flow_run::freeze(&layout, flow)?;
    let new = NewRun {
        skip: loaded.assembled.skip.clone(),
        session: loaded.session.clone(),
        ticket: manifest.ticket,
        queue,
        settle_secs: queue_settle,
        wait_pid,
    };
    if args.detach {
        runner::prepare_detached(&SystemClock, &layout, flow, new)?;
        return Ok(detach::launch(&layout, &flow.name));
    }
    interrupt::install();
    eprintln!(
        "flow {}: run {} started in {}",
        flow.name,
        layout.run_id(),
        layout.run_dir().display()
    );
    let context = context(
        ctx,
        &config,
        layout,
        loaded.session.as_ref(),
        loaded.assembled.branch.clone(),
    )?;
    let run_id = context.layout.run_id().clone();
    let result = drive(
        ctx,
        &config,
        flow,
        &run_id,
        loaded.session.clone(),
        |engine| runner::start(engine, &context, flow, new),
    );
    finish(&context.layout, result, 0)
}

/// The documents of every layer, merged and checked.
struct Loaded {
    store: Result<strata_store::Store>,
    session: Option<SessionId>,
    /// Layer 1 and layer 2, each with whether it exists.
    layers: Vec<(u8, Option<PathBuf>, bool)>,
    assembled: AssembledFlow,
}

fn load(ctx: &Ctx, config: &Config, args: &FlowRunArgs) -> Result<Loaded> {
    let name = args.name.as_str();
    if !valid_step_name(name) {
        return Err(flow_invalid(
            "F1",
            "name",
            "a flow name matches [a-z0-9][a-z0-9_-]{0,47}",
        ));
    }
    let mut vars = BTreeMap::new();
    for assignment in &args.vars {
        match assignment.split_once('=') {
            Some((key, value)) if !key.is_empty() => {
                vars.insert(key.to_owned(), value.to_owned());
            }
            _ => return Err(flow_invalid("F2", "vars", "--var expects K=V")),
        }
    }
    let repo = args
        .repo
        .clone()
        .map(RepoName::try_from)
        .transpose()
        .map_err(|_| flow_invalid("F12", "repo", "--repo is not a repo name"))?;
    let store = handoff::open_store(config);
    let session = match (&args.session, &store) {
        (Some(selector), Ok(store)) => Some(ro::select(store, selector)?),
        (Some(_), Err(e)) => return Err(e.clone()),
        (None, Ok(store)) => ro::cwd_session(store)?.map(|(id, _)| id),
        (None, Err(_)) => None,
    };
    let file = format!("{name}.json");
    let global_path = ctx.paths.config_dir.join("flows").join(&file);
    let global = read_layer(&global_path)?;
    let mut layers = Layers {
        global,
        repo,
        branch: args.branch.clone(),
        vars,
        skip: args.skip.iter().cloned().collect(),
        ..Layers::default()
    };
    let checkout_path = match layers.checkout_repo()? {
        Some(repo) => config.repos.get(&repo).map(|rc| {
            layers.publish_branch = Some(rc.publish.branch.clone());
            rc.path.join(".git-strata").join("flows").join(&file)
        }),
        None => None,
    };
    layers.checkout = match &checkout_path {
        Some(path) => read_layer(path)?,
        None => None,
    };
    let found = (layers.global.is_some(), layers.checkout.is_some());
    if found == (false, false) {
        return Err(
            StrataError::new(Code::InvalidInput, "no flow file defines this flow").with_detail(
                json!({
                    "reason": "flow_invalid", "rule": "F1", "step": null, "field": "name",
                    "message": "no flow file defines this flow",
                    "paths": [&global_path, &checkout_path],
                }),
            ),
        );
    }
    let assembled = strata_flow::assemble(name, layers)?;
    let context = ValidationContext::new(config, session.is_some());
    strata_flow::validate(&assembled, &context)?;
    Ok(Loaded {
        store,
        session,
        layers: vec![(1, Some(global_path), found.0), (2, checkout_path, found.1)],
        assembled,
    })
}

/// One layer document: `None` when the file does not exist. Never quotes
/// the file's contents or a parser diagnostic.
fn read_layer(path: &Path) -> Result<Option<Value>> {
    let unreadable = |message: &str| {
        StrataError::new(Code::InvalidInput, message).with_detail(json!({
            "reason": "flow_invalid", "rule": "F1", "step": null, "field": "file",
            "message": message, "path": path,
        }))
    };
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(unreadable("cannot open the flow file")),
    };
    let meta = file
        .metadata()
        .map_err(|_| unreadable("cannot open the flow file"))?;
    if !meta.is_file() {
        return Err(unreadable("the flow file is not a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(LAYER_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| unreadable("cannot read the flow file"))?;
    if bytes.len() as u64 > LAYER_MAX_BYTES {
        return Err(unreadable("the flow file exceeds 256 KiB"));
    }
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(value @ Value::Object(_)) => Ok(Some(value)),
        _ => Err(unreadable("the flow file is not a JSON object")),
    }
}

/// `flow.lock` when the flow declares any lock, `webhook.emit` when the
/// config has any hook (§4.13). A lock cannot be done without, so it is
/// refused up front rather than degraded.
fn require_features(ctx: &Ctx, config: &Config, flow: &Flow, queue: bool) -> Result<()> {
    if flow.strict_publish.is_some() {
        crate::agent::require_feature(&ctx.paths.socket, publish_plan::FEATURE)?;
    }
    if needs_locks(flow) {
        crate::agent::require_feature(&ctx.paths.socket, "flow.lock")?;
    }
    if queue && flow.lock.is_some() {
        crate::agent::require_feature(&ctx.paths.socket, "flow.queue")?;
    }
    if !config.webhooks.is_empty() {
        crate::agent::require_feature(&ctx.paths.socket, "webhook.emit")?;
    }
    Ok(())
}

fn needs_locks(flow: &Flow) -> bool {
    flow.lock.is_some() || flow.steps.iter().any(|s| s.lock.is_some())
}

fn context(
    ctx: &Ctx,
    config: &Config,
    layout: Layout,
    session: Option<&SessionId>,
    branch: Option<String>,
) -> Result<Context> {
    Ok(Context {
        layout,
        session_dir: session.map(|s| config.paths.sessions().join(s.as_str())),
        branch,
        home: ctx.paths.home.clone(),
        strata_bin: std::env::current_exe().map_err(io_error)?,
    })
}

/// Build the engine around a run and drive it with `go`.
fn drive(
    ctx: &Ctx,
    config: &Config,
    flow: &Flow,
    run_id: &RunId,
    session: Option<SessionId>,
    go: impl FnOnce(&mut Engine<'_>) -> Result<RunFile>,
) -> Result<RunFile> {
    let clock = SystemClock;
    let mut hooks: Box<dyn Notifier> = if config.webhooks.is_empty() {
        Box::new(NoNotifier)
    } else {
        Box::new(DaemonNotifier {
            ctx,
            root: config.paths.root.clone(),
            hooks: config
                .webhooks
                .keys()
                .map(|n| n.as_str().to_owned())
                .collect(),
            subscribed: config
                .webhooks
                .iter()
                .filter(|(_, hook)| hook.enabled)
                .map(|(n, hook)| (n.as_str().to_owned(), hook.events.clone()))
                .collect(),
            overrides: flow
                .webhooks
                .iter()
                .map(|(n, o)| (n.as_str().to_owned(), o.clone()))
                .collect(),
        })
    };
    let mut notifier = Progress {
        inner: hooks.as_mut(),
    };
    let mut locks: Box<dyn Locks> = if needs_locks(flow) {
        Box::new(DaemonLocks::new(ctx, run_id))
    } else {
        Box::new(NoLocks)
    };
    let mut host = CliHost {
        ctx,
        run_id,
        baseline: candidate::Baseline::default(),
        config: config.clone(),
        session,
        main_repo: flow.repo.clone(),
    };
    let mut engine = Engine::new(
        &clock,
        &mut notifier,
        locks.as_mut(),
        &mut host,
        &interrupt::STOP,
    );
    go(&mut engine)
}

// ----- outcomes -------------------------------------------------------------

/// The envelope of a stopped runner (§4.13), and 130/143 after a signal.
fn finish(layout: &Layout, result: Result<RunFile>, before: u64) -> Result<Envelope> {
    let signalled = interrupt::STOP.load(Ordering::SeqCst);
    let envelope = match result {
        Ok(file) => {
            eprintln!("flow {}: {}", file.run_id, file.state.as_str());
            outcome(layout, &file, before)
        }
        Err(e) => {
            // The run could not go on (run.json unwritable, an engine error
            // before the state machine took over): report what is on disk.
            let data = match RunFile::read(&layout.run_json()) {
                Ok(file) => data_of(layout, &file, before),
                Err(_) => json!({
                    "run_id": layout.run_id(), "state": null,
                    "handoff_dir": layout.run_dir(), "step": null, "events": [],
                }),
            };
            Envelope::err_with(e, data)
        }
    };
    if signalled {
        interrupt::exit_with_signal();
    }
    Ok(envelope)
}

fn data_of(layout: &Layout, file: &RunFile, before: u64) -> Value {
    let mut data = json!({
        "run_id": file.run_id,
        "state": file.state.as_str(),
        "handoff_dir": layout.run_dir(),
        "step": file.cursor.name,
        "events": events(file, before),
    });
    if let Some(evidence) = &file.evidence {
        data["plan_id"] = json!(evidence.version.plan_id);
    }
    data
}

/// The events this invocation recorded (seq after `before`), in order.
fn events(file: &RunFile, before: u64) -> Vec<Value> {
    let mut out: Vec<(u64, Value)> = file
        .transitions
        .iter()
        .filter(|t| t.seq > before)
        .filter_map(|t| {
            let event = t.event.as_ref()?;
            Some((
                t.seq,
                json!({
                    "seq": t.seq, "event": event, "event_id": t.event_id,
                    "notify": t.notify, "step": t.step,
                }),
            ))
        })
        .collect();
    for record in &file.steps {
        if let Some(e) = record.event.as_ref().filter(|e| e.seq > before) {
            out.push((
                e.seq,
                json!({
                    "seq": e.seq, "event": strata_flow::EVENT_STEP_COMPLETED,
                    "event_id": e.event_id, "notify": e.notify, "step": record.name,
                }),
            ));
        }
    }
    out.sort_by_key(|(seq, _)| *seq);
    out.into_iter().map(|(_, v)| v).collect()
}

fn outcome(layout: &Layout, file: &RunFile, before: u64) -> Envelope {
    let data = data_of(layout, file, before);
    let run_id = &file.run_id;
    let resume = format!("git-strata flow resume {run_id}");
    let stopped = file.transitions.last();
    let cause = stopped.and_then(|t| t.reason).map(|r| r.as_str());
    // A discarded candidate rewinds to test one. The transition identifies
    // the command that actually failed, even when it was the reviewer.
    let record = match stopped.and_then(|t| t.step.as_deref()) {
        Some(step) => file.step_by_label(step),
        None => file.steps.iter().find(|r| r.index == file.cursor.step),
    }
    // These stops do not record a child result. The cursor can still
    // point at the check that parked the run before a manual abort.
    .filter(|_| !matches!(cause, Some("aborted" | "engine_error")));
    let failed_step = record.map_or(&file.cursor.name, |r| &r.name);
    let diagnostics = stopped.and_then(|t| t.diagnostics.as_ref());
    let mut step_error = record.and_then(|r| r.error.clone());
    // Keep the machine-readable flow reason and expose the same fields as
    // a direct CheckFailed, once. Never attribute an older attempt's output
    // to a subsequent stop for a lock, a cutoff or cancellation.
    let check = step_error.as_mut().and_then(|e| e.detail.take());
    let with_diagnostics = |mut detail: Value| {
        if let Some(d) = diagnostics
            && let Value::Object(mut fields) = json!(d)
        {
            // The local step_error and check detail remain authoritative.
            fields.remove("error");
            detail.as_object_mut().unwrap().extend(fields);
        }
        if cause == Some("step_failed")
            && let Some(check) = check
        {
            detail["step_error"] = json!(step_error);
            detail["step_reason"] = json!(record.and_then(|r| r.reason.as_ref()));
            if let Value::Object(fields) = json!(check) {
                detail.as_object_mut().unwrap().extend(fields);
            }
        }
        detail
    };
    match file.state {
        RunState::Completed => Envelope::ok(data),
        RunState::WaitingHuman => {
            let wait = file.wait.as_ref();
            let commands = wait.map(|w| w.commands.clone()).unwrap_or_default();
            let strict = file.evidence.is_some() && file.cursor.review_round.is_some();
            let inspect = strict && wait.is_some_and(|w| w.reason.needs_choice());
            let resume = if inspect {
                format!("{resume} --rerun {}", file.cursor.name)
            } else {
                resume
            };
            let message = if inspect {
                "inspect the unknown outcome before rerunning the required step"
            } else if strict && wait.and_then(|w| w.gate.as_deref()) == Some("publish") {
                "resume the flow in a terminal to recheck and confirm the reviewed plan"
            } else {
                "the flow is waiting for a human; give them the command, then resume"
            };
            let error = StrataError::new(Code::NotTty, message).with_detail(json!({
                "reason": "flow_waiting_human",
                "run_id": run_id,
                "gate": wait.and_then(|w| w.gate.clone()),
                "command": commands.first(),
                "commands": commands,
                "resume": resume,
                "cause": wait.map(|w| w.reason.as_str()).or(cause),
                "step": file.cursor.name,
            }));
            Envelope::err_with(error, data)
        }
        RunState::Parked => {
            let message = stopped
                .filter(|_| {
                    diagnostics
                        .is_some_and(|d| d.step_reason.as_deref() == Some("candidate_changed"))
                })
                .and_then(|t| t.summary.as_deref())
                .unwrap_or("the flow is parked; resume it explicitly once the cause is gone");
            let error =
                StrataError::new(Code::Busy, message).with_detail(with_diagnostics(json!({
                    "reason": "flow_parked",
                    "run_id": run_id,
                    "cause": cause,
                    "step": failed_step,
                    "fix": resume,
                    "retry_safe": false,
                })));
            Envelope::err_with(error, data)
        }
        RunState::Failed => {
            let log = layout
                .step(file.cursor.step, &file.cursor.name)
                .ok()
                .map(|p| p.log());
            let (code, reason, message) = match cause {
                Some("step_failed") | None => (
                    step_error
                        .as_ref()
                        .and_then(|e| Code::ALL.iter().copied().find(|c| c.as_str() == e.code))
                        .unwrap_or(Code::CheckFailed),
                    "flow_step_failed",
                    "a flow step failed; see the step log",
                ),
                Some("corrupt_state") => (
                    Code::Corrupt,
                    "flow_failed",
                    "the flow state is corrupt; tell the human",
                ),
                Some("engine_error") => (
                    Code::Unknown,
                    "flow_failed",
                    "the runner hit an error it cannot judge; inspect before anything else",
                ),
                Some(_) => (Code::CheckFailed, "flow_failed", "the flow run failed"),
            };
            let error = StrataError::new(code, message).with_detail(with_diagnostics(json!({
                "reason": reason,
                "run_id": run_id,
                "step": file.cursor.name,
                "exit": record.and_then(|r| r.exit),
                "log": log,
                "cause": cause,
                "step_error": step_error,
                "step_reason": record.and_then(|r| r.reason.clone()),
            })));
            Envelope::err_with(error, data)
        }
        RunState::Canceled => {
            let error =
                StrataError::new(Code::Busy, "the flow run was canceled").with_detail(json!({
                    "reason": "flow_canceled",
                    "run_id": run_id,
                    "cause": cause,
                    "retry_safe": false,
                }));
            Envelope::err_with(error, data)
        }
        RunState::Running | RunState::Queued => {
            // The runner returns only once the run stopped; a run still
            // marked running/queued was left by an error it already reported.
            let error =
                StrataError::new(Code::Unknown, "the runner stopped while the run is active")
                    .with_detail(
                        json!({"reason": "flow_running", "run_id": run_id, "fix": resume}),
                    );
            Envelope::err_with(error, data)
        }
    }
}

// ----- flow resume ----------------------------------------------------------

fn resume(ctx: &Ctx, id: &str, name: Option<&str>, options: Resume) -> Result<Envelope> {
    let config = ctx.config()?;
    let layout = handoff::existing_run(&config.paths.root, parse_run_id(id)?)?;
    let flow = flow_run::frozen(&layout)?;
    if let Some(name) = name
        && name != flow.name
    {
        return Err(crate::cmds::invalid(
            "flow_mismatch",
            "the flow name does not match the run",
        ));
    }
    // A lock-free snapshot: the runner reads it again under run.lock.
    let snapshot = RunFile::read(&layout.run_json())?;
    if snapshot.state.is_terminal() {
        return Err(
            StrataError::new(Code::InvalidInput, "the flow run has already finished").with_detail(
                json!({"reason": "flow_finished", "run_id": snapshot.run_id, "state": snapshot.state}),
            ),
        );
    }
    require_features(ctx, &config, &flow, snapshot.queue.is_some())?;
    interrupt::install();
    // Built-ins are supplied again, not persisted: `branch` is the main
    // repo's configured publish branch.
    let branch = flow
        .repo
        .as_ref()
        .and_then(|r| config.repos.get(r))
        .map(|rc| rc.publish.branch.clone());
    let context = context(ctx, &config, layout, snapshot.session.as_ref(), branch)?;
    eprintln!("flow {}: resuming run {}", flow.name, snapshot.run_id);
    let session = snapshot.session.clone();
    let result = drive(ctx, &config, &flow, &snapshot.run_id, session, |engine| {
        runner::resume(engine, &context, &flow, options)
    });
    match result {
        // Refusals before anything changed (flow_running, flow_finished,
        // flow_step_still_running, a bad --rerun/--skip) stay plain errors.
        Err(e) if is_refusal(&e) => Err(e),
        result => finish(&context.layout, result, snapshot.seq),
    }
}

fn is_refusal(e: &StrataError) -> bool {
    matches!(
        reason_of(e),
        Some(
            "flow_running"
                | "flow_finished"
                | "flow_step_still_running"
                | "flow_resume_choice"
                | "flow_resume_step"
                | "flow_mismatch"
        )
    )
}

// ----- flow _run (detached child) -------------------------------------------

fn detached_run(ctx: &Ctx, id: &str) -> Result<Envelope> {
    let config = ctx.config()?;
    let layout = handoff::existing_run(&config.paths.root, parse_run_id(id)?)?;
    let flow = flow_run::frozen(&layout)?;
    let snapshot = RunFile::read(&layout.run_json())?;
    if snapshot.state.is_terminal() {
        return Ok(Envelope::ok(json!({
            "run_id": snapshot.run_id,
            "flow": flow.name,
            "state": snapshot.state.as_str(),
        })));
    }
    require_features(ctx, &config, &flow, snapshot.queue.is_some())?;
    interrupt::install();
    let branch = flow
        .repo
        .as_ref()
        .and_then(|r| config.repos.get(r))
        .map(|rc| rc.publish.branch.clone());
    let context = context(ctx, &config, layout, snapshot.session.as_ref(), branch)?;
    eprintln!(
        "flow {}: detached run {} started in {}",
        flow.name,
        snapshot.run_id,
        context.layout.run_dir().display()
    );
    let session = snapshot.session.clone();
    let result = drive(ctx, &config, &flow, &snapshot.run_id, session, |engine| {
        runner::run_detached(engine, &context, &flow)
    });
    finish(&context.layout, result, snapshot.seq)
}

// ----- flow cancel ----------------------------------------------------------

fn cancel(ctx: &Ctx, id: &str) -> Result<Envelope> {
    let config = ctx.config()?;
    let layout = handoff::existing_run(&config.paths.root, parse_run_id(id)?)?;
    let flow = flow_run::frozen(&layout)?;
    let file = RunFile::read(&layout.run_json())?;
    let mut data = json!({
        "run_id": file.run_id,
        "flow": flow.name,
        "state": RunState::Canceled.as_str(),
        "dequeued": false,
        "signaled_pid": null,
        "handoff_dir": layout.run_dir(),
    });
    if file.state == RunState::Canceled {
        return Ok(Envelope::ok(data));
    }
    if file.state.is_terminal() {
        return Err(
            StrataError::new(Code::InvalidInput, "the flow run has already finished").with_detail(
                json!({"reason": "flow_finished", "run_id": file.run_id, "state": file.state}),
            ),
        );
    }
    let runner = RunLock::live_pid(&layout);
    if runner.is_none() {
        // What `cancel_offline` would refuse is refused before the marker is
        // written, or the next resume would act on it.
        if let Some(pgid) = RunLock::live_step(&layout, &file) {
            return Err(runner::step_still_running(&file, pgid));
        }
        if file.locks.iter().any(|l| l.state == LockState::Suspended) {
            crate::agent::require_feature(&ctx.paths.socket, "flow.lock")?;
        }
    }
    flow_run::write_cancel_marker(&layout)?;
    if let Some(name) = &flow.lock {
        let left = queue_call(
            ctx,
            json!({"op": "dequeue", "name": name, "run_id": file.run_id}),
        );
        data["dequeued"] = json!(left.is_ok_and(|reply| reply["dequeued"] == true));
    }
    if let Some(pid) = runner {
        data["signaled_pid"] = json!(pid);
        // SAFETY: the process holds run.lock and is the one that named itself
        // in it.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
        let deadline = Instant::now() + CANCEL_WAIT;
        while RunLock::live_pid(&layout).is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let file = RunFile::read(&layout.run_json())?;
    if file.state == RunState::Canceled {
        return Ok(Envelope::ok(data));
    }
    if RunLock::live_pid(&layout).is_some() {
        if let Some(pgid) = RunLock::live_step(&layout, &file) {
            return Err(runner::step_still_running(&file, pgid));
        }
        return Err(StrataError::new(
            Code::Busy,
            "cancel requested, but the runner has not exited yet",
        )
        .with_detail(json!({
            "reason": "flow_cancel_pending",
            "run_id": file.run_id,
            "pid": runner,
            "retry_safe": true,
        })));
    }
    let branch = flow
        .repo
        .as_ref()
        .and_then(|r| config.repos.get(r))
        .map(|rc| rc.publish.branch.clone());
    let context = context(ctx, &config, layout, file.session.as_ref(), branch)?;
    let session = file.session.clone();
    drive(ctx, &config, &flow, &file.run_id, session, |engine| {
        runner::cancel_offline(engine, &context, &flow)
    })?;
    Ok(Envelope::ok(data))
}

// ----- flow status ----------------------------------------------------------

fn status(ctx: &Ctx, id: Option<&str>, selector: Option<&str>, all: bool) -> Result<Envelope> {
    let config = ctx.config()?;
    let root = &config.paths.root;
    let mut runs = Vec::new();
    let mut session = None;
    if let Some(id) = id {
        runs.push(handoff::existing_run(root, parse_run_id(id)?)?);
    } else {
        if !all {
            session = match (selector, handoff::open_store(&config)) {
                (Some(s), Ok(store)) => Some(ro::select(&store, s)?),
                (Some(_), Err(e)) => return Err(e),
                (None, Ok(store)) => ro::cwd_session(&store)?.map(|(id, _)| id),
                (None, Err(_)) => None,
            };
        }
        let parent = layout::handoff_dir(root);
        match std::fs::read_dir(&parent) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    let Ok(id) = RunId::try_from(entry.file_name().to_string_lossy().into_owned())
                    else {
                        continue;
                    };
                    if entry.file_type().is_ok_and(|t| t.is_dir()) {
                        let run = Layout::new(root, id);
                        if std::fs::symlink_metadata(run.run_json()).is_ok() {
                            runs.push(run);
                        }
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(io_error(e)),
        }
    }
    let mut entries: Vec<(Option<std::time::SystemTime>, Value)> = Vec::new();
    for run in &runs {
        match RunFile::read(&run.run_json()) {
            Ok(file) => {
                if session.is_some() && file.session != session {
                    continue;
                }
                entries.push((Some(file.created.0), run_entry(run, &file)));
            }
            Err(e) if id.is_some() => return Err(e),
            Err(e) => entries.push((
                None,
                json!({
                    "run_id": run.run_id(), "handoff_dir": run.run_dir(),
                    "error": {"code": e.code.as_str(), "reason": reason_of(&e)},
                }),
            )),
        }
    }
    entries.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut run_values: Vec<Value> = entries.into_iter().map(|(_, v)| v).collect();
    let mut data = json!({
        "session": session,
    });
    match lock_table(ctx) {
        Ok((locks, queues)) => {
            enrich_runs_with_queues(&mut run_values, &locks, &queues);
            data["locks"] = locks;
            data["queues"] = queues;
        }
        Err(e) => {
            data["locks"] = json!(null);
            data["queues"] = json!(null);
            data["locks_error"] = json!(reason_of(&e).unwrap_or(e.code.as_str()));
        }
    }
    data["runs"] = json!(run_values);
    Ok(Envelope::ok(data))
}

/// The daemon's lock table and FIFO waiter queues, without lease IDs.
fn lock_table(ctx: &Ctx) -> Result<(Value, Value)> {
    crate::agent::require_feature(&ctx.paths.socket, "flow.lock")?;
    let mut reply = ctx.call("flow_locks", json!({}), Kind::Read)?;
    let mut locks = reply["locks"].take();
    if let Some(list) = locks.as_array_mut() {
        for lock in list {
            if let Some(m) = lock.as_object_mut() {
                m.remove("lease_id");
            }
        }
    }
    let queues = match reply.get_mut("queues") {
        Some(q) if !q.is_null() => q.take(),
        _ => json!([]),
    };
    Ok((locks, queues))
}

fn enrich_runs_with_queues(runs: &mut [Value], locks: &Value, queues: &Value) {
    let Some(queue_list) = queues.as_array() else {
        return;
    };
    let holders: BTreeMap<&str, Value> = locks
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| {
            let name = l["name"].as_str()?;
            Some((
                name,
                json!({
                    "run_id": l["run_id"],
                    "flow": l["flow"],
                    "step": l["step"],
                    "state": l["state"],
                    "pid": l["holder"]["pid"],
                }),
            ))
        })
        .collect();
    let mut by_run: BTreeMap<&str, Value> = BTreeMap::new();
    for q in queue_list {
        let Some(lock_name) = q["name"].as_str() else {
            continue;
        };
        let holder = holders.get(lock_name).cloned().unwrap_or(Value::Null);
        let Some(waiters) = q["waiters"].as_array() else {
            continue;
        };
        for w in waiters {
            if let Some(rid) = w["run_id"].as_str() {
                by_run.insert(
                    rid,
                    json!({
                        "lock": lock_name,
                        "position": w["position"],
                        "queue_len": waiters.len(),
                        "promoted": w["promoted"],
                        "can_claim": w["can_claim"],
                        "ready_at": w["ready_at"],
                        "holder": holder,
                    }),
                );
            }
        }
    }
    for run in runs {
        if let Some(rid) = run["run_id"].as_str()
            && let Some(info) = by_run.get(rid)
        {
            run["queue"] = info.clone();
        }
    }
}

fn run_entry(run: &Layout, file: &RunFile) -> Value {
    let last_transition = file
        .transitions
        .iter()
        .rev()
        .find(|t| t.event.is_some())
        .map(|t| {
            (
                t.seq,
                json!({
                    "seq": t.seq, "event": t.event, "event_id": t.event_id,
                    "notify": t.notify, "at": t.at, "step": t.step,
                }),
            )
        });
    let last_step = file
        .steps
        .iter()
        .filter_map(|r| r.event.as_ref().map(|e| (r, e)))
        .max_by_key(|(_, e)| e.seq)
        .map(|(r, e)| {
            (
                e.seq,
                json!({
                    "seq": e.seq, "event": strata_flow::EVENT_STEP_COMPLETED,
                    "event_id": e.event_id, "notify": e.notify, "at": e.at, "step": r.name,
                }),
            )
        });
    let last_event = match (last_transition, last_step) {
        (Some(a), Some(b)) => Some(if a.0 >= b.0 { a.1 } else { b.1 }),
        (a, b) => a.or(b).map(|(_, v)| v),
    };
    let wait = file.wait.as_ref().map(|w| {
        json!({
            "reason": w.reason.as_str(), "gate": w.gate, "commands": w.commands,
            "proposals": w.proposals, "since": w.since,
        })
    });
    let steps: Vec<Value> = file
        .steps
        .iter()
        .map(|r| {
            let mut step = json!({
                "index": r.index, "name": r.name, "status": r.status, "reason": r.reason,
                "attempts": r.attempts, "exit": r.exit, "error": r.error,
            });
            if let Some(e) = &r.evidence {
                step["plan_id"] = json!(e.version.plan_id);
            }
            if let Some(signal) = r.signal {
                step["signal"] = json!(signal);
            }
            step
        })
        .collect();
    let mut entry = json!({
        "run_id": file.run_id,
        "flow": file.flow,
        "state": file.state.as_str(),
        "stale": matches!(file.state, RunState::Running | RunState::Queued) && !runner_alive(run),
        "session": file.session,
        "ticket": file.ticket,
        "created": file.created,
        "updated": file.updated,
        "handoff_dir": run.run_dir(),
        "step": {
            "index": file.cursor.step, "name": file.cursor.name,
            "attempt": file.cursor.attempt, "phase": file.cursor.phase,
            "pgid": file.cursor.pgid,
        },
        "reason": file.transitions.last().and_then(|t| t.reason).map(|r| r.as_str()),
        "wait": wait,
        "prewait": file.prewait.as_ref().map(|p| {
            json!({
                "phase": p.phase.as_str(), "detail": p.detail, "since": p.since,
                "wait_pid": p.wait_pid.as_ref().map(|w| json!({
                    "pid": w.pid, "start": w.start, "settle_secs": w.settle_secs,
                })),
                "wait_until": p.wait_until, "probes": p.probes, "last_exit": p.last_exit,
            })
        }),
        "last_event": last_event,
        "pending_events": file.transitions.iter().filter(|t| t.notify == Some(flow_run::Notify::Pending)).count(),
        "steps": steps,
        "locks": file.locks.iter().map(|l| json!({"name": l.name, "scope": l.scope, "state": l.state})).collect::<Vec<_>>(),
    });
    if file.schema_version == strata_handoff::EVIDENCE_SCHEMA {
        entry["evidence"] = json!(file.evidence);
        entry["step"]["review_round"] = json!(file.cursor.review_round);
    }
    if let Some(d) = file.transitions.last().and_then(|t| t.diagnostics.as_ref()) {
        entry["diagnostics"] = json!(d);
    }
    entry
}

/// Whether a runner holds `flow/run.lock` (§4.12). Probes with a shared,
/// non-blocking lock on the existing file and never creates it.
fn runner_alive(run: &Layout) -> bool {
    let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(run.run_lock())
    else {
        return false;
    };
    match File::try_lock_shared(&file) {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(std::fs::TryLockError::Error(_)) => false,
    }
}

// ----- dry run --------------------------------------------------------------

fn dry_run(ctx: &Ctx, config: &Config, loaded: &Loaded) -> Value {
    let assembled = &loaded.assembled;
    let flow = &assembled.flow;
    let mut known = flow.vars.clone();
    let session = loaded.session.as_ref();
    known.insert("flow".into(), flow.name.clone());
    known.insert("home".into(), ctx.paths.home.to_string_lossy().into_owned());
    if let Ok(bin) = std::env::current_exe() {
        known.insert("strata_bin".into(), bin.to_string_lossy().into_owned());
    }
    known.insert(
        "session_id".into(),
        session.map(|s| s.as_str().to_owned()).unwrap_or_default(),
    );
    known.insert(
        "session_dir".into(),
        session
            .map(|s| {
                config
                    .paths
                    .sessions()
                    .join(s.as_str())
                    .to_string_lossy()
                    .into_owned()
            })
            .unwrap_or_default(),
    );
    if let Some(branch) = &assembled.branch {
        known.insert("branch".into(), branch.clone());
    }
    let mut skipped = Vec::new();
    let mut steps = Vec::new();
    for (i, step) in flow.steps.iter().enumerate() {
        let preset = step
            .capture
            .as_ref()
            .is_some_and(|c| assembled.preset_vars.contains(c));
        let skip = if assembled.skip.contains(&step.name) {
            Some("skip")
        } else if preset {
            Some("var_preset")
        } else {
            None
        };
        if skip.is_some() {
            skipped.push(step.name.clone());
        }
        let mut vars = known.clone();
        let protected = flow
            .strict_publish
            .as_ref()
            .is_some_and(|s| i <= s.tests.len());
        let repo = step
            .repo
            .as_ref()
            .or_else(|| flow.repo.as_ref().filter(|_| protected));
        if protected {
            // No isolated checkout exists during a dry run.
            vars.remove("session_dir");
        }
        if let Some(repo) = repo {
            vars.insert("repo".into(), repo.as_str().to_owned());
            if !protected && let Some(rc) = config.repos.get(repo) {
                vars.insert("repo_main".into(), rc.path.to_string_lossy().into_owned());
            }
        }
        vars.insert("step_name".into(), step.name.clone());
        vars.insert("step_index".into(), (i + 1).to_string());
        steps.push(json!({
            "index": i + 1,
            "name": step.name,
            "skipped": skip.is_some(),
            "skip_reason": skip,
            "when": step.when,
            "lock": step.lock,
            "repo": repo,
            "preview": preview(step, &vars),
            "cwd": step.cwd.as_deref().map(|c| preview_raw(c, &vars)),
        }));
    }
    json!({
        "dry_run": true,
        "flow": flow.name,
        "session": session,
        "branch": assembled.branch,
        "layers": loaded.layers.iter().map(|(layer, path, found)| {
            json!({"layer": layer, "path": path, "found": found})
        }).collect::<Vec<_>>(),
        "resolved": flow,
        "steps": steps,
        "skipped": skipped,
    })
}

fn preview(step: &Step, vars: &BTreeMap<String, String>) -> Value {
    if let Some(run) = &step.run {
        return json!({"run": preview_shell(run, vars)});
    }
    if let Some(command) = &step.command {
        let args: Vec<String> = step
            .args
            .iter()
            .flatten()
            .map(|a| preview_raw(a, vars))
            .collect();
        return json!({"command": command, "args": args});
    }
    Value::Null
}

/// Every reference whose root is already known is rendered; the others
/// (captures, per-run built-ins) stay as written.
fn roots_known(source: &str, vars: &BTreeMap<String, String>) -> Option<bool> {
    let expressions = scan_template(source).ok()?;
    Some(
        expressions
            .iter()
            .all(|e| vars.contains_key(e.reference.root())),
    )
}

fn preview_shell(source: &str, vars: &BTreeMap<String, String>) -> String {
    match roots_known(source, vars) {
        Some(true) => render_shell(source, vars).unwrap_or_else(|_| source.to_owned()),
        _ => preview_raw(source, vars),
    }
}

fn preview_raw(source: &str, vars: &BTreeMap<String, String>) -> String {
    let Ok(expressions) = scan_template(source) else {
        return source.to_owned();
    };
    let mut out = String::new();
    let mut at = 0;
    for e in &expressions {
        out.push_str(&source[at..e.span.start]);
        let text = &source[e.span.clone()];
        if vars.contains_key(e.reference.root()) {
            out.push_str(&render_raw(text, vars).unwrap_or_else(|_| text.to_owned()));
        } else {
            out.push_str(text);
        }
        at = e.span.end;
    }
    out.push_str(&source[at..]);
    out
}

// ----- host -----------------------------------------------------------------

struct CliHost<'a> {
    ctx: &'a Ctx,
    run_id: &'a RunId,
    baseline: candidate::Baseline,
    config: Config,
    session: Option<SessionId>,
    main_repo: Option<RepoName>,
}

impl Host for CliHost<'_> {
    fn prepare_plan(&mut self, session: &SessionId, request: &StrictPublish) -> Result<Plan> {
        let messages = strata_publish::message::Messages {
            message: request.message.clone(),
            message_for: request.message_for.clone(),
        };
        for message in messages.message.iter().chain(messages.message_for.values()) {
            strata_publish::message::validate(message)?;
        }
        let batch = request
            .paths
            .iter()
            .map(|(repo, paths)| ((session.clone(), repo.clone()), paths.clone()))
            .collect();
        let data = publish_plan::capture(
            self.ctx,
            &batch,
            messages,
            false,
            Some((self.run_id, &self.config)),
        )?;
        candidate::plan(&data, session, request)
    }

    fn fetch_plan(
        &mut self,
        id: &PlanId,
        session: &SessionId,
        request: &StrictPublish,
    ) -> Result<Plan> {
        candidate::plan(&publish_plan::read(self.ctx, id)?, session, request)
    }

    fn materialize(&mut self, plan: &Plan, root: &Path) -> Result<BlobId> {
        candidate::materialize(&self.config, plan, root)
    }

    fn verify_candidate(&mut self, root: &Path, version: &CandidateVersion) -> Result<()> {
        self.baseline.verify(root, version)
    }

    fn execute_plan(&mut self, id: &PlanId, after_human: bool) -> Result<()> {
        let reply = publish_plan::deliver(self.ctx, id, after_human)?;
        if let Some(error) = reply.error {
            return Err(error);
        }
        if !reply.ok || reply.data["plan_id"] != id.as_str() || reply.data["state"] != "done" {
            return Err(StrataError::new(
                Code::Unknown,
                "strict publication did not report completion",
            ));
        }
        Ok(())
    }

    fn env_var(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }

    /// Read again for every attempt: a session sync can move the workspace.
    fn repo_paths(&mut self, repo: &RepoName) -> Result<RepoPaths> {
        let Some(session) = &self.session else {
            return Err(
                StrataError::new(Code::InvalidInput, "a step with repo needs a session")
                    .with_detail(json!({"reason": "flow_needs_session", "repo": repo})),
            );
        };
        let main = self
            .config
            .repos
            .get(repo)
            .map(|rc| rc.path.clone())
            .ok_or_else(|| {
                StrataError::new(Code::NoSuchRepo, "the repo is not configured")
                    .with_detail(json!({"reason": "flow_repo", "repo": repo}))
            })?;
        let store = ro::open_store(&self.config)?;
        let record = ro::record(&store, session)?;
        let workspace = record
            .manifest
            .repos
            .get(repo)
            .map(|w| w.path.clone())
            .ok_or_else(|| {
                StrataError::new(
                    Code::NoSuchRepo,
                    "the session has no workspace for the repo",
                )
                .with_detail(json!({"reason": "flow_repo", "repo": repo, "session": session}))
            })?;
        Ok(RepoPaths { workspace, main })
    }

    fn origin_head(&mut self) -> Result<String> {
        let rc = self
            .main_repo
            .as_ref()
            .and_then(|r| self.config.repos.get(r))
            .ok_or_else(|| {
                StrataError::new(Code::InvalidInput, "origin_head needs the flow's repo")
                    .with_detail(json!({"reason": "flow_repo"}))
            })?;
        let git = strata_gitio::Git::open(&rc.path)?;
        let name = format!("refs/remotes/origin/{}", rc.default_branch);
        match git.read_ref(&name)? {
            Some(oid) => Ok(oid.as_str().to_owned()),
            None => Err(StrataError::new(
                Code::NoSuchBranch,
                "origin's default branch is not fetched",
            )
            .with_detail(json!({"reason": "flow_origin_head"}))),
        }
    }

    /// `deps_list` per repo, as `git-strata deps list` reads it: the daemon,
    /// or the read-only store when it is down.
    fn proposals(&mut self, repos: &[RepoName]) -> Result<Vec<Proposal>> {
        let mut out = Vec::new();
        for repo in repos {
            match self
                .ctx
                .try_call("deps_list", json!({"repo": repo}), Kind::Read)
            {
                Ok(v) => {
                    let listed = v["proposals"].as_array().cloned().unwrap_or_default();
                    for p in listed {
                        let p: Listed = serde_json::from_value(p).map_err(|e| {
                            StrataError::new(Code::Unknown, "unreadable deps_list reply")
                                .with_detail(json!({"reason": "flow_deps", "error": e.to_string()}))
                        })?;
                        let state = if self.applies_itself(&p)? {
                            strata_deps::ProposalState::Applied
                        } else {
                            p.state
                        };
                        out.push(proposal_of(p.id, p.repo, p.origin, state));
                    }
                }
                Err(CallError::Down(_)) => {
                    let store = ro::open_store(&self.config)?;
                    let open = strata_deps::open_proposals(&store, Some(repo))?;
                    out.extend(
                        open.into_iter()
                            .map(|p| proposal_of(p.id, p.repo, p.origin, p.state)),
                    );
                }
                Err(e) => return Err(e.into_error()),
            }
        }
        // `deps_list` has only open proposals. A replaced proposal of this
        // session is in the gate's scope too, and is judged by its
        // replacement (§4.11), which may come from main.
        if let Some(session) = &self.session {
            let store = ro::open_store(&self.config)?;
            for repo in repos {
                for r in store.proposals(Some(repo), false)? {
                    if let (strata_store::ProposalStatus::Superseded, Some(by), Some(origin)) =
                        (r.status, r.superseded_by, &r.origin)
                        && origin == session
                    {
                        out.push(Proposal {
                            id: r.id.get(),
                            repo: r.repo.clone(),
                            session: Some(origin.clone()),
                            state: ProposalState::Superseded { by: by.get() },
                        });
                    }
                }
            }
        }
        Ok(out)
    }

    /// A proposal in any state, from the read-only store.
    fn proposal(&mut self, id: u64) -> Result<Option<Proposal>> {
        let Ok(id) = strata_types::ProposalId::try_from(id) else {
            return Ok(None);
        };
        let store = ro::open_store(&self.config)?;
        match strata_deps::get_proposal(&store, id) {
            Ok(p) => Ok(Some(proposal_of(p.id, p.repo, p.origin, p.state))),
            Err(e) if e.code == Code::NoSuchProposal => Ok(None),
            Err(e) => Err(e),
        }
    }
}

impl CliHost<'_> {
    /// Whether nobody has to decide about the pending proposal `p`: its repo
    /// takes new dependencies without asking (`sync.deps = "apply"`), and
    /// these are installed. It stays pending until the last session of the
    /// repo has them, and one that nobody uses does not get them.
    fn applies_itself(&self, p: &Listed) -> Result<bool> {
        let (strata_deps::ProposalState::Pending, "apply", Some(to)) =
            (&p.state, p.mode.as_str(), &p.to)
        else {
            return Ok(false);
        };
        let store = ro::open_store(&self.config)?;
        Ok(strata_deps::find_set(&store, &p.repo, to)?.is_some())
    }
}

/// The fields of a `deps_list` proposal a deps gate reads; the rest of the
/// reply is ignored.
#[derive(serde::Deserialize)]
struct Listed {
    id: strata_types::ProposalId,
    repo: RepoName,
    origin: strata_deps::ProposalOrigin,
    state: strata_deps::ProposalState,
    #[serde(default)]
    to: Option<strata_types::DepsSetId>,
    /// The repo's `sync.deps` in force. An old daemon does not name it.
    #[serde(default)]
    mode: String,
}

fn proposal_of(
    id: strata_types::ProposalId,
    repo: RepoName,
    origin: strata_deps::ProposalOrigin,
    state: strata_deps::ProposalState,
) -> Proposal {
    use strata_deps::{ProposalOrigin as O, ProposalState as S};
    Proposal {
        id: id.get(),
        repo,
        session: match origin {
            O::Main => None,
            O::Session { session } => Some(session),
        },
        state: match state {
            S::AwaitingPublish => ProposalState::AwaitingPublish,
            S::Pending => ProposalState::Pending,
            S::Applied => ProposalState::Applied,
            S::Superseded { by } => ProposalState::Superseded { by: by.get() },
        },
    }
}

// ----- notifier -------------------------------------------------------------

/// Progress on stderr: event and step names only, never summaries or
/// commands (they can carry variable values).
struct Progress<'a> {
    inner: &'a mut dyn Notifier,
}

impl Notifier for Progress<'_> {
    fn emit(&mut self, notice: &Notice<'_>) -> Result<()> {
        match &notice.step {
            Some(step) => eprintln!("flow {}: {} ({step})", notice.run_id, notice.event),
            None => eprintln!("flow {}: {}", notice.run_id, notice.event),
        }
        self.inner.emit(notice)
    }
}

/// `webhook_emit` through the daemon (§1.5: the runner sends no HTTP). The
/// flow's `webhooks` can only narrow the configured hooks.
struct DaemonNotifier<'a> {
    ctx: &'a Ctx,
    root: PathBuf,
    hooks: Vec<String>,
    overrides: BTreeMap<String, WebhookOverride>,
    /// Each enabled hook's configured `events`.
    subscribed: BTreeMap<String, Vec<String>>,
}

impl DaemonNotifier<'_> {
    /// `None`: every subscribed hook. `Some(empty)`: nothing to send.
    fn selected(&self, event: &str) -> Option<Vec<String>> {
        if self.overrides.is_empty() {
            return None;
        }
        Some(
            self.hooks
                .iter()
                .filter(|hook| match self.overrides.get(*hook) {
                    None => true,
                    Some(WebhookOverride::Disabled) => false,
                    Some(WebhookOverride::Events { events }) => events.iter().any(|e| e == event),
                })
                .cloned()
                .collect(),
        )
    }

    /// Whether `hook` gets `event`: configured for it, and not narrowed
    /// away by the flow.
    fn reaches(&self, hook: &str, event: &str) -> bool {
        let configured = self
            .subscribed
            .get(hook)
            .is_some_and(|events| events.iter().any(|e| e == event));
        configured
            && match self.overrides.get(hook) {
                None => true,
                Some(WebhookOverride::Disabled) => false,
                Some(WebhookOverride::Events { events }) => events.iter().any(|e| e == event),
            }
    }

    fn send(&self, notice: &Notice<'_>, event: &str, hooks: Vec<String>) -> Result<()> {
        let run_id = notice.run_id.as_str();
        // A verdict that cannot be projected is left out, not fatal.
        let verdict = notice
            .verdict
            .and_then(|p| crate::webhook::verdict(&p.to_string_lossy(), Some(run_id)).ok());
        let handoff_manifest = Layout::new(&self.root, notice.run_id.clone()).manifest();
        let mut params = json!({
            "event": event, "hooks": hooks, "event_id": notice.event_id,
            "run_id": run_id, "flow": notice.flow, "session": notice.session,
            "ticket": notice.ticket, "step": notice.step, "status": notice.status,
            "reason": notice.reason, "action_required": notice.action_required,
            "verdict": verdict, "handoff_manifest": handoff_manifest,
            "summary": notice.summary, "sync": false, "dry_run": false,
        });
        // An exhausted review can also send the same verdict to a
        // review.blocked subscriber. Mask both copies of that transition.
        crate::webhook::mask_stop_text(notice.event, &mut params);
        let mut call = self.ctx.begin_call("webhook_emit", Kind::Write, None)?;
        if matches!(event, strata_flow::EVENT_PARKED | strata_flow::EVENT_FAILED)
            && let Some(diagnostics) = notice.diagnostics
            && rpc::has_feature(&call.status, "webhook.flow_diagnostics")
        {
            params["diagnostics"] = json!(diagnostics);
        }
        match call.send(&params) {
            Err(CallError::UnknownFlowDiagnostics(_)) if params.get("diagnostics").is_some() => {
                // Only the old parser's refusal proves nothing ran. Keep
                // the event ID and the call's remaining retry budget.
                params.as_object_mut().unwrap().remove("diagnostics");
                call.send(&params)?;
            }
            reply => {
                reply?;
            }
        }
        Ok(())
    }
}

impl Notifier for DaemonNotifier<'_> {
    fn emit(&mut self, notice: &Notice<'_>) -> Result<()> {
        match self.selected(notice.event) {
            Some(hooks) if hooks.is_empty() => {}
            Some(hooks) => self.send(notice, notice.event, hooks)?,
            None => self.send(notice, notice.event, Vec::new())?,
        }
        // §1.4: `review.blocked` goes only to the hooks that subscribe to it
        // and got no `flow.*` event of this transition; one POST per hook.
        if let Some(also) = notice.also {
            let hooks: Vec<String> = self
                .hooks
                .iter()
                .filter(|h| self.reaches(h, also) && !self.reaches(h, notice.event))
                .cloned()
                .collect();
            if !hooks.is_empty() {
                self.send(notice, also, hooks)?;
            }
        }
        Ok(())
    }
}

// ----- locks ----------------------------------------------------------------

/// One lease the heartbeat renews.
struct Lease {
    lease_id: String,
    interval: Duration,
    next: Instant,
    lost: bool,
}

#[derive(Default)]
struct Heart {
    leases: Mutex<BTreeMap<String, Lease>>,
    stop: AtomicBool,
}

impl Heart {
    fn leases(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Lease>> {
        self.leases.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// `enqueue` or `dequeue`. Repeating one is harmless, so it goes without the
/// request ID of a write, which the daemon would have to remember for each
/// poll, and without a probe before it.
fn queue_call(ctx: &Ctx, params: Value) -> Result<Value> {
    rpc::call_within(
        &ctx.paths.socket,
        "flow_lock",
        params,
        Kind::Write,
        QUEUE_BUDGET,
    )
    .map_err(CallError::into_error)
}

/// The daemon's named locks (§4.9) and the heartbeat thread that renews
/// every active lease each `ttl_s / 3`.
struct DaemonLocks {
    ctx: Ctx,
    /// Every lock of a run is held under its run ID.
    run_id: String,
    heart: Arc<Heart>,
    thread: Option<JoinHandle<()>>,
}

impl DaemonLocks {
    fn new(ctx: &Ctx, run_id: &RunId) -> Self {
        Self {
            ctx: ctx.clone(),
            run_id: run_id.as_str().to_owned(),
            heart: Arc::default(),
            thread: None,
        }
    }

    fn start(&mut self) {
        if self.thread.is_none() {
            let ctx = self.ctx.clone();
            let heart = self.heart.clone();
            let run_id = self.run_id.clone();
            self.thread = Some(std::thread::spawn(move || heartbeat(&ctx, &run_id, &heart)));
        }
    }

    /// Stop renewing a lease (it is being suspended or released).
    fn forget(&self, name: &str) {
        self.heart.leases().remove(name);
    }

    /// Also for a lease recorded by an earlier runner of this run, e.g.
    /// `flow resume --abort` releasing a suspended flow lock.
    fn release_lease(&self, name: &str, lease_id: Option<&str>) -> Result<()> {
        self.ctx.call(
            "flow_lock",
            json!({"op": "release", "name": name, "run_id": self.run_id, "lease_id": lease_id}),
            Kind::Write,
        )?;
        Ok(())
    }
}

impl Drop for DaemonLocks {
    fn drop(&mut self) {
        self.heart.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Locks for DaemonLocks {
    fn acquire(&mut self, request: &LockRequest<'_>) -> Result<Option<String>> {
        let reply = self.ctx.call(
            "flow_lock",
            json!({
                "op": "acquire", "name": request.name, "run_id": request.run_id,
                "flow": request.flow, "step": request.step, "pid": std::process::id(),
            }),
            Kind::Write,
        )?;
        let lease_id = reply["lease_id"]
            .as_str()
            .filter(|id| id.len() == 32)
            .ok_or_else(|| {
                StrataError::new(Code::Corrupt, "the daemon's lock reply has no lease")
                    .with_detail(json!({"reason": "flow_lock_reply"}))
            })?
            .to_owned();
        let ttl = reply["ttl_s"].as_u64().unwrap_or(DEFAULT_TTL_S).max(3);
        let interval = Duration::from_secs(ttl / 3);
        self.heart.leases().insert(
            request.name.to_owned(),
            Lease {
                lease_id: lease_id.clone(),
                interval,
                next: Instant::now() + interval,
                lost: false,
            },
        );
        self.start();
        Ok(Some(lease_id))
    }

    fn suspend(&mut self, name: &str, lease_id: Option<&str>, hold_secs: u64) -> Result<()> {
        self.forget(name);
        if hold_secs == 0 {
            // `lock_hold_secs: 0`: the lock is not kept while the run waits.
            return self.release_lease(name, lease_id);
        }
        self.ctx.call(
            "flow_lock",
            json!({
                "op": "suspend", "name": name, "run_id": self.run_id, "lease_id": lease_id,
                "ttl_s": hold_secs.min(MAX_HOLD_S),
            }),
            Kind::Write,
        )?;
        Ok(())
    }

    fn release(&mut self, name: &str, lease_id: Option<&str>) -> Result<()> {
        self.forget(name);
        self.release_lease(name, lease_id)
    }

    fn enqueue(&mut self, request: &LockRequest<'_>, queue: Queue) -> Result<QueueStatus> {
        let reply = queue_call(
            &self.ctx,
            json!({
                "op": "enqueue",
                "name": request.name,
                "run_id": request.run_id,
                "flow": request.flow,
                "pid": std::process::id(),
                "settle_secs": queue.settle_secs,
                "queued_at_ms": queue.since_ms,
            }),
        )?;
        let lapsed_run = reply["lapsed_run"].as_str().map(str::to_owned);
        Ok(QueueStatus {
            position: reply["position"].as_u64().unwrap_or(1) as usize,
            promoted: reply["promoted"].as_bool().unwrap_or(false),
            can_claim: reply["can_claim"].as_bool().unwrap_or(false),
            ready_in_ms: reply["ready_in_ms"].as_u64(),
            lapsed_run: lapsed_run.and_then(|id| RunId::try_from(id).ok()),
        })
    }

    fn dequeue(&mut self, name: &str, run_id: &RunId) -> Result<()> {
        queue_call(
            &self.ctx,
            json!({"op": "dequeue", "name": name, "run_id": run_id}),
        )?;
        Ok(())
    }

    fn lost(&self, name: &str) -> bool {
        self.heart.leases().get(name).is_some_and(|l| l.lost)
    }
}

/// Renew each due lease. `flow_lock_lost` marks it lost (the runner lets
/// the current step finish, then parks); anything else, such as
/// `daemon_down`, `draining` or `upgrading`, is retried every 10 s without
/// touching the running step.
fn heartbeat(ctx: &Ctx, run_id: &str, heart: &Heart) {
    while !heart.stop.load(Ordering::SeqCst) {
        std::thread::sleep(HEARTBEAT_SLICE);
        let now = Instant::now();
        let due: Vec<(String, String)> = heart
            .leases()
            .iter()
            .filter(|(_, l)| !l.lost && l.next <= now)
            .map(|(name, l)| (name.clone(), l.lease_id.clone()))
            .collect();
        for (name, lease_id) in due {
            if heart.stop.load(Ordering::SeqCst) {
                return;
            }
            // A short budget: a down daemon is retried every RENEW_RETRY,
            // not waited on, and never holds up the runner's exit for long.
            let result = ctx
                .call_within(
                    "flow_lock",
                    json!({"op": "renew", "name": name, "run_id": run_id, "lease_id": lease_id}),
                    Kind::Write,
                    RENEW_BUDGET,
                )
                .map_err(|e| e.into_error());
            let mut leases = heart.leases();
            let Some(lease) = leases.get_mut(&name).filter(|l| l.lease_id == lease_id) else {
                continue;
            };
            match result {
                Ok(_) => lease.next = Instant::now() + lease.interval,
                Err(e) if reason_of(&e) == Some("flow_lock_lost") => {
                    eprintln!("flow {run_id}: lock {name} was lost");
                    lease.lost = true;
                }
                Err(_) => lease.next = Instant::now() + RENEW_RETRY,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_keeps_unknown_references() {
        let mut vars = BTreeMap::new();
        vars.insert("flow".to_owned(), "release".to_owned());
        assert_eq!(
            preview_raw("{{ flow }}-{{ ver }}", &vars),
            "release-{{ ver }}"
        );
        assert_eq!(preview_shell("echo {{ flow }}", &vars), "echo release");
    }

    #[test]
    fn overrides_only_narrow() {
        let ctx = Ctx {
            paths: crate::env::Paths {
                home: PathBuf::from("/nonexistent"),
                config_dir: PathBuf::from("/nonexistent"),
                config_file: PathBuf::from("/nonexistent/config.toml"),
                socket: PathBuf::from("/nonexistent/daemon.sock"),
                pins: PathBuf::from("/nonexistent/pins.json"),
            },
            wait: Default::default(),
        };
        let mut n = DaemonNotifier {
            ctx: &ctx,
            root: PathBuf::from("/nonexistent"),
            hooks: vec!["a".into(), "b".into(), "c".into()],
            overrides: BTreeMap::new(),
            subscribed: BTreeMap::new(),
        };
        assert_eq!(n.selected("flow.failed"), None);
        n.overrides.insert("a".into(), WebhookOverride::Disabled);
        n.overrides.insert(
            "b".into(),
            WebhookOverride::Events {
                events: vec!["flow.completed".into()],
            },
        );
        assert_eq!(n.selected("flow.failed"), Some(vec!["c".to_owned()]));
        assert_eq!(
            n.selected("flow.completed"),
            Some(vec!["b".to_owned(), "c".to_owned()])
        );
    }

    #[test]
    fn review_blocked_reaches_only_hooks_without_the_flow_event() {
        let ctx = Ctx {
            paths: crate::env::Paths {
                home: PathBuf::from("/nonexistent"),
                config_dir: PathBuf::from("/nonexistent"),
                config_file: PathBuf::from("/nonexistent/config.toml"),
                socket: PathBuf::from("/nonexistent/daemon.sock"),
                pins: PathBuf::from("/nonexistent/pins.json"),
            },
            wait: Default::default(),
        };
        let events = |list: &[&str]| list.iter().map(|&e| e.to_owned()).collect::<Vec<_>>();
        let mut n = DaemonNotifier {
            ctx: &ctx,
            root: PathBuf::from("/nonexistent"),
            hooks: vec!["both".into(), "flow".into(), "review".into(), "off".into()],
            overrides: BTreeMap::new(),
            subscribed: [
                ("both", events(&["flow.parked", "review.blocked"])),
                ("flow", events(&["flow.parked"])),
                ("review", events(&["review.blocked"])),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect(),
        };
        let gets = |n: &DaemonNotifier<'_>| -> Vec<&str> {
            ["both", "flow", "review", "off"]
                .into_iter()
                .filter(|h| n.reaches(h, "review.blocked") && !n.reaches(h, "flow.parked"))
                .collect()
        };
        assert_eq!(gets(&n), ["review"]);
        // A flow that narrows `both` away from flow.parked hands it review.blocked.
        n.overrides.insert(
            "both".into(),
            WebhookOverride::Events {
                events: events(&["review.blocked"]),
            },
        );
        assert_eq!(gets(&n), ["both", "review"]);
        n.overrides
            .insert("review".into(), WebhookOverride::Disabled);
        assert_eq!(gets(&n), ["both"]);
    }
}
