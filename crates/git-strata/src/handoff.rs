//! Local handoff commands. Only session selection and retention read the store.
//! The manifest indexes a run; never derive a write destination from a draft path.

use std::fs::{self, DirBuilder, Permissions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::Serialize;
use serde_json::json;
use strata_handoff::layout::{self, DIR_MODE, FINDINGS, OUTPUT, VERDICT};
use strata_handoff::{
    Artifact, CreatedBy, HANDOFF_KEEP_DAYS, HandoffFile, Layout, Manifest, PruneOptions,
    PruneReport, Retention, ReviewEntry, ReviewStatus, ReviewVerdict, ReviewVerdictStatus,
    RunState, SCHEMA_VERSION, Step, StepEntry, StepStatus, StepVerdict, StepVerdictStatus,
    Timestamp, VerdictKind, Workspace, io_error,
};
use strata_store::{Lifecycle, Store};
use strata_types::{Code, Config, RunId, SessionId, StrataError};

use crate::args::{HandoffCmd, HandoffFileName as FileName, HandoffTarget, VerdictArgs};
use crate::cmds::invalid;
use crate::ctx::Ctx;
use crate::envelope::Envelope;
use crate::{Result, ro};

pub(crate) fn run(ctx: &Ctx, cmd: HandoffCmd) -> Result<Envelope> {
    let config = ctx.config()?;
    match cmd {
        HandoffCmd::Init {
            session,
            flow,
            ticket,
            keep_days,
            ..
        } => init(&config, session.as_deref(), flow, ticket, keep_days),
        HandoffCmd::Prune {
            run,
            older_than,
            keep,
            dry_run,
            ..
        } => {
            let options = PruneOptions {
                run: run.as_deref().map(parse_run_id).transpose()?,
                older_than,
                keep,
                dry_run,
            };
            let report = prune(&config.paths.root, &open_store(&config)?, &options)?;
            Ok(Envelope::ok(json!(report)))
        }
        HandoffCmd::Path {
            target,
            session,
            file,
            create,
            ..
        } => {
            if create && target.step.is_none() && target.review.is_none() {
                return Err(invalid(
                    "handoff_file",
                    "--create requires --step or --review",
                ));
            }
            let run = resolve(&config, target.run.as_deref(), session.as_deref())?;
            access(&run, target, file, create, None)
        }
        HandoffCmd::Verdict { target, flags } => {
            if target.step.is_none() && target.review.is_none() {
                return Err(invalid("verdict_schema", "choose --step or --review"));
            }
            let write = flags.is_write()?;
            let run = resolve(&config, target.run.as_deref(), None)?;
            access(&run, target, Some(FileName::Verdict), write, Some(flags))
        }
    }
}

pub(crate) fn emit_plain(env: &Envelope) -> i32 {
    let path = env.data["path"].as_str().expect("successful handoff path");
    let mut out = io::stdout().lock();
    let result = writeln!(out, "{path}").and_then(|()| out.flush());
    if let Err(e) = &result {
        let _ = writeln!(io::stderr(), "git-strata: stdout_write_failed: {e}");
    }
    env.exit_code(&result)
}

pub(crate) fn open_store(config: &Config) -> Result<Store> {
    ro::open_store(config).map_err(|mut e| {
        if e.code == Code::NoSuchPath {
            e.detail = Some(
                json!({"reason":"store_missing", "path":config.paths.store().join("store.db")}),
            );
        }
        e
    })
}

fn parse_run_id(id: &str) -> Result<RunId> {
    RunId::try_from(id.to_owned()).map_err(|e| invalid("handoff_run", e.message))
}

fn prune(root: &Path, store: &Store, options: &PruneOptions) -> Result<PruneReport> {
    strata_handoff::prune(root, options, SystemTime::now(), |id| {
        Ok(store
            .session(id)?
            .is_some_and(|r| r.lifecycle != Lifecycle::Removed))
    })
}

fn opportunistic_prune(root: &Path, store: &Store) -> Vec<RunId> {
    let result = prune(root, store, &PruneOptions::default());
    if result.as_ref().map_or(true, PruneReport::has_warnings) {
        let _ = writeln!(
            io::stderr(),
            "note: handoff cleanup incomplete; inspect git-strata handoff prune --dry-run"
        );
    }
    result.unwrap_or_default().pruned
}

fn new_run_id() -> RunId {
    const BASE32: &[u8] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut bytes = [0u8; 10];
    // SAFETY: arc4random_buf writes exactly the length of this buffer.
    unsafe { libc::arc4random_buf(bytes.as_mut_ptr().cast(), bytes.len()) };
    let mut id = String::from("r-");
    id.extend(bytes.map(|b| BASE32[usize::from(b & 31)] as char));
    RunId::try_from(id).expect("lowercase base32 run id")
}

fn mkdir(path: &Path) -> io::Result<()> {
    DirBuilder::new().mode(DIR_MODE).create(path)?;
    // A restrictive umask may clear even owner bits.
    fs::set_permissions(path, Permissions::from_mode(DIR_MODE))
}

fn missing(reason: &str) -> StrataError {
    StrataError::new(Code::NoSuchPath, "no matching handoff directory")
        .with_detail(json!({"reason":reason}))
}

// Check each handoff component separately; never follow an existing symlink
// into another run or workspace, including on a repeated --create.
fn directory(path: &Path, reason: &str, create: bool) -> Result<()> {
    if create {
        match mkdir(path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => (),
            Err(e) => return Err(io_error(e)),
        }
    }
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => Ok(()),
        Ok(_) => Err(invalid(
            reason,
            "expected a handoff directory, not a link or file",
        )),
        Err(e) if e.kind() == ErrorKind::NotFound => Err(missing(reason)),
        Err(e) => Err(io_error(e)),
    }
}

fn init(
    config: &Config,
    selector: Option<&str>,
    flow: Option<String>,
    ticket: Option<String>,
    keep_days: Option<u32>,
) -> Result<Envelope> {
    // Never bootstrap a data root. A missing store must leave it untouched.
    let store = open_store(config)?;
    let session = match selector {
        Some(s) => Some(ro::select(&store, s)?),
        None => ro::cwd_session(&store)?.map(|(id, _)| id),
    };
    if let Some(id) = &session {
        crate::hint(id.clone());
    }
    let (run, manifest, pruned) = create_run(config, &store, session, flow, ticket, keep_days)?;
    Ok(Envelope::ok(json!({
        "run_id": run.run_id(), "handoff_dir": run.run_dir(), "manifest": run.manifest(),
        "session": manifest.session, "pruned": pruned
    })))
}

/// Allocate a new private run directory with `steps/`, `reviews/`, `flow/`
/// and its manifest (`handoff init`, `flow run`). The session's ticket is
/// the default ticket. Returns the run IDs the opportunistic prune removed.
pub(crate) fn create_run(
    config: &Config,
    store: &Store,
    session: Option<SessionId>,
    flow: Option<String>,
    ticket: Option<String>,
    keep_days: Option<u32>,
) -> Result<(Layout, Manifest, Vec<RunId>)> {
    let mut ticket = ticket;
    let repos = if let Some(id) = &session {
        let source = ro::record(store, id)?.manifest;
        ticket = ticket.or(source.ticket);
        source
            .repos
            .into_iter()
            .map(|(name, ws)| (name, Workspace { workspace: ws.path }))
            .collect()
    } else {
        Default::default()
    };
    let created_by = CreatedBy {
        agent: crate::agent::detect(None, |k| std::env::var_os(k))?,
        pid: std::process::id(),
    };
    let root = &config.paths.root;
    let now = Timestamp(SystemTime::now());
    let mut run = Layout::new(root, new_run_id());
    let mut manifest = Manifest {
        schema_version: SCHEMA_VERSION,
        run_id: run.run_id().clone(),
        created: now,
        updated: now,
        created_by,
        flow,
        session,
        ticket,
        repos,
        root: run.run_dir().to_owned(),
        state: RunState::Open,
        closed_at: None,
        session_gone_at: None,
        retention: Retention {
            keep_days: keep_days.unwrap_or(HANDOFF_KEEP_DAYS),
        },
        steps: vec![],
        reviews: vec![],
    };
    manifest.encode()?;
    // Validate first, then sweep before allocating the new directory.
    let pruned = opportunistic_prune(root, store);
    directory(&layout::handoff_dir(root), "handoff_run", true)?;
    loop {
        match mkdir(run.run_dir()) {
            Ok(()) => break,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                run = Layout::new(root, new_run_id());
                manifest.run_id = run.run_id().clone();
                manifest.root = run.run_dir().to_owned();
            }
            Err(e) => return Err(io_error(e)),
        }
    }
    for dir in [run.steps(), run.reviews(), run.flow()] {
        mkdir(&dir).map_err(io_error)?;
    }
    run.create_manifest(&manifest)?;
    Ok((run, manifest, pruned))
}

/// Resolve an explicit ID without selecting a session or creating anything.
pub(crate) fn existing_run(root: &Path, id: RunId) -> Result<Layout> {
    let run = Layout::new(root, id);
    directory(&layout::handoff_dir(root), "handoff_run", false)?;
    directory(run.run_dir(), "handoff_run", false)?;
    Ok(run)
}

fn resolve(config: &Config, id: Option<&str>, selector: Option<&str>) -> Result<Layout> {
    let root = &config.paths.root;
    if let Some(id) = id {
        let run = existing_run(root, parse_run_id(id)?)?;
        if let Some(s) = selector {
            let session = ro::select(&open_store(config)?, s)?;
            if run.read_manifest()?.session.as_ref() != Some(&session) {
                return Err(invalid(
                    "handoff_run",
                    "run does not belong to the selected session",
                ));
            }
        }
        return Ok(run);
    }
    let (session, _) = ro::session_or_cwd(&open_store(config)?, selector)?;
    let parent = layout::handoff_dir(root);
    directory(&parent, "handoff_run", false)?;
    let mut candidates = Vec::new();
    for entry in fs::read_dir(&parent).map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        let Ok(id) = RunId::try_from(entry.file_name().to_string_lossy().into_owned()) else {
            continue;
        };
        if !entry.file_type().map_err(io_error)?.is_dir() {
            continue;
        }
        let run = Layout::new(root, id);
        let m = match run.read_manifest() {
            Ok(m) => m,
            // A concurrent init has not published its manifest yet.
            Err(e) if e.code == Code::NoSuchPath => continue,
            Err(e) => return Err(e),
        };
        if m.state == RunState::Open && m.session.as_ref() == Some(&session) {
            candidates.push((std::cmp::Reverse(m.created.0), m.run_id));
        }
    }
    candidates.sort();
    match candidates.len() {
        0 => Err(missing("handoff_run")),
        1 => Ok(Layout::new(root, candidates.remove(0).1)),
        _ => {
            let ids: Vec<_> = candidates.into_iter().map(|(_, id)| id).collect();
            Err(
                StrataError::new(Code::AmbiguousMatch, "several open runs; pass --run")
                    .with_detail(
                        json!({"reason":"handoff_run", "session":session, "candidates":ids}),
                    ),
            )
        }
    }
}

/// An entry borrowed from the current snapshot, never an index cached across
/// lock acquisition. New names are allocated only under update_manifest.
enum Entry<'a> {
    Run,
    Step(&'a mut StepEntry),
    Review(&'a mut ReviewEntry),
}

fn entry<'a>(
    m: &'a mut Manifest,
    target: &HandoffTarget,
    create: bool,
    now: Timestamp,
) -> Result<Entry<'a>> {
    if let Some(name) = &target.step {
        if !layout::valid_step_name(name) {
            return Err(invalid("handoff_step", "invalid step name"));
        }
        if let Some(pos) = m.steps.iter().position(|s| s.name == *name) {
            return Ok(Entry::Step(&mut m.steps[pos]));
        }
        if !create {
            return Err(missing("handoff_step"));
        }
        let index = m.steps.iter().map(|s| s.index).max().unwrap_or(0) + 1;
        let dir = layout::step_dir_name(index, name)?;
        return Ok(Entry::Step(m.steps.push_mut(StepEntry {
            verdict: format!("steps/{dir}/{VERDICT}"),
            dir,
            index,
            name: name.clone(),
            status: StepStatus::Pending,
            updated: now,
        })));
    }
    if let Some(review) = &target.review {
        let bad = || invalid("handoff_review", "expected review ROUND:SCOPE");
        let (round, scope) = review.split_once(':').ok_or_else(bad)?;
        let round = round.parse::<u8>().map_err(|_| bad())?;
        let dir = layout::review_dir_name(round, scope)?;
        if let Some(pos) = m.reviews.iter().position(|r| r.dir == dir) {
            return Ok(Entry::Review(&mut m.reviews[pos]));
        }
        if !create {
            return Err(missing("handoff_review"));
        }
        return Ok(Entry::Review(m.reviews.push_mut(ReviewEntry {
            verdict: format!("reviews/{dir}/{VERDICT}"),
            dir,
            round,
            scope: scope.to_owned(),
            status: ReviewStatus::Pending,
            updated: now,
        })));
    }
    Ok(Entry::Run)
}

impl Entry<'_> {
    fn paths(&self, run: &Layout, file: Option<FileName>) -> Result<(PathBuf, PathBuf)> {
        use FileName::*;
        let bad = || invalid("handoff_file", "file does not match the handoff target");
        let (dir, path) = match self {
            Self::Run => (
                run.run_dir().to_owned(),
                match file {
                    None => run.run_dir().to_owned(),
                    Some(Manifest) => run.manifest(),
                    _ => return Err(bad()),
                },
            ),
            Self::Step(s) => {
                let p = run.step(s.index, &s.name)?;
                (
                    p.dir().to_owned(),
                    match file {
                        None => p.dir().to_owned(),
                        Some(Input) => p.input(),
                        Some(Output) => p.output(),
                        Some(Verdict) => p.verdict(),
                        Some(Log) => p.log(),
                        _ => return Err(bad()),
                    },
                )
            }
            Self::Review(r) => {
                let p = run.review(r.round, &r.scope)?;
                (
                    p.dir().to_owned(),
                    match file {
                        None => p.dir().to_owned(),
                        Some(Request) => p.request(),
                        Some(Findings) => p.findings(),
                        Some(Verdict) => p.verdict(),
                        _ => return Err(bad()),
                    },
                )
            }
        };
        Ok((dir, path))
    }
}

fn access(
    run: &Layout,
    target: HandoffTarget,
    file: Option<FileName>,
    create: bool,
    flags: Option<VerdictArgs>,
) -> Result<Envelope> {
    let access = |m: &mut Manifest| {
        if let Some(session) = &m.session {
            crate::hint(session.clone());
        }
        let now = Timestamp(SystemTime::now());
        let entry = entry(m, &target, create, now)?;
        let (dir, path) = entry.paths(run, file)?;
        let reason = match entry {
            Entry::Step(_) => "handoff_step",
            Entry::Review(_) => "handoff_review",
            Entry::Run => "handoff_run",
        };
        if !create && !matches!(entry, Entry::Run) {
            directory(dir.parent().unwrap(), reason, false)?;
            directory(&dir, reason, false)?;
        }
        let mut data = json!({"run_id":run.run_id(), "path":path});
        let verdict = flags
            .map(|args| entry.verdict(run, &path, args, now, create))
            .transpose()?;
        if create {
            m.updated = now;
            // Check both documents before creating even a missing steps/ or reviews/.
            m.encode()?;
            directory(dir.parent().unwrap(), reason, true)?;
            directory(&dir, reason, true)?;
        }
        if file.is_some() {
            match fs::symlink_metadata(&path) {
                Ok(meta) if !meta.is_file() || meta.nlink() != 1 => {
                    return Err(invalid(
                        "handoff_file",
                        "expected a regular, singly linked handoff file",
                    ));
                }
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(io_error(e)),
                _ => (),
            }
        }
        if let Some(verdict) = verdict {
            if create {
                match &verdict {
                    Verdict::Step(v) => run.write_step_verdict(v)?,
                    Verdict::Review(v) => run.write_review_verdict(v)?,
                }
            }
            data["verdict"] = json!(verdict);
        }
        Ok(Envelope::ok(data))
    };
    if create {
        run.update_manifest(access)
    } else {
        access(&mut run.read_manifest()?)
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum Verdict {
    Step(StepVerdict),
    Review(ReviewVerdict),
}

fn schema_error() -> StrataError {
    invalid(
        "verdict_schema",
        "invalid verdict fields or mismatched target",
    )
}

impl VerdictArgs {
    fn is_write(&self) -> Result<bool> {
        if self.status.is_some() && self.from_file.is_some()
            || self.status.is_none()
                && (self.summary.is_some()
                    || self.evidence.is_some()
                    || self.blocking.is_some()
                    || self.non_blocking.is_some()
                    || !self.artifacts.is_empty())
        {
            return Err(schema_error());
        }
        Ok(self.status.is_some() || self.from_file.is_some())
    }
}

fn count(value: Option<String>) -> Result<u64> {
    value
        .as_deref()
        .unwrap_or("0")
        .parse()
        .map_err(|_| schema_error())
}

impl Entry<'_> {
    // Both the published document and an external draft must match the exact
    // selected run and slot. Never silently retarget a stale verdict.
    fn verdict(
        self,
        run: &Layout,
        path: &Path,
        args: VerdictArgs,
        now: Timestamp,
        write: bool,
    ) -> Result<Verdict> {
        let id = run.run_id();
        let source = args.from_file.as_deref().unwrap_or(path);
        let bad_status = || invalid("verdict_status", "invalid status for this verdict kind");
        match self {
            Self::Run => Err(schema_error()),
            Self::Step(s) => {
                let v = if let Some(status) = args.status {
                    if args.blocking.is_some()
                        || args.non_blocking.is_some()
                        || args.evidence.is_some()
                    {
                        return Err(schema_error());
                    }
                    StepVerdict {
                        schema_version: SCHEMA_VERSION,
                        run_id: id.clone(),
                        kind: VerdictKind::Step,
                        step: Step {
                            index: s.index,
                            name: s.name.clone(),
                        },
                        status: serde_json::from_value(json!(status)).map_err(|_| bad_status())?,
                        summary: args.summary.unwrap_or_default(),
                        output: OUTPUT.into(),
                        artifacts: args
                            .artifacts
                            .iter()
                            .map(|arg| {
                                let (name, path) = arg.split_once('=').ok_or_else(schema_error)?;
                                if name.is_empty() {
                                    return Err(schema_error());
                                }
                                Ok(Artifact {
                                    name: name.into(),
                                    path: path.into(),
                                })
                            })
                            .collect::<Result<_>>()?,
                        next: None,
                        created: now,
                    }
                } else {
                    StepVerdict::read(source)?
                };
                if v.run_id != *id || v.step.index != s.index || v.step.name != s.name {
                    return Err(schema_error());
                }
                if !write {
                    return Ok(Verdict::Step(v));
                }
                v.encode()?;
                s.status = match v.status {
                    StepVerdictStatus::Ok => StepStatus::Ok,
                    StepVerdictStatus::Failed => StepStatus::Failed,
                    StepVerdictStatus::Blocked => StepStatus::Blocked,
                };
                s.updated = now;
                Ok(Verdict::Step(v))
            }
            Self::Review(r) => {
                let v = if let Some(status) = args.status {
                    if !args.artifacts.is_empty() {
                        return Err(schema_error());
                    }
                    let version = if let Some(token) = args.evidence {
                        let paths = run.review(r.round, &r.scope)?;
                        directory(&run.reviews(), "handoff_review", false)?;
                        directory(paths.dir(), "handoff_review", false)?;
                        let v = run
                            .requested_version(r.round, &r.scope)?
                            .ok_or_else(schema_error)?;
                        if v.evidence(id, r.round, &r.scope) != token {
                            return Err(schema_error());
                        }
                        Some(v)
                    } else {
                        None
                    };
                    ReviewVerdict {
                        schema_version: if version.is_some() {
                            strata_handoff::EVIDENCE_SCHEMA
                        } else {
                            SCHEMA_VERSION
                        },
                        version,
                        run_id: id.clone(),
                        kind: VerdictKind::Review,
                        round: r.round,
                        scope: r.scope.clone(),
                        status: serde_json::from_value(json!(status)).map_err(|_| bad_status())?,
                        blocking: count(args.blocking)?,
                        non_blocking: count(args.non_blocking)?,
                        summary: args.summary.unwrap_or_default(),
                        findings: FINDINGS.into(),
                        created: now,
                    }
                } else {
                    ReviewVerdict::read(source)?
                };
                if v.run_id != *id || v.round != r.round || v.scope != r.scope {
                    return Err(schema_error());
                }
                if !write {
                    return Ok(Verdict::Review(v));
                }
                v.encode()?;
                r.status = match v.status {
                    ReviewVerdictStatus::Approved => ReviewStatus::Approved,
                    ReviewVerdictStatus::ChangesRequested => ReviewStatus::ChangesRequested,
                    ReviewVerdictStatus::Blocked => ReviewStatus::Blocked,
                };
                r.updated = now;
                Ok(Verdict::Review(v))
            }
        }
    }
}
