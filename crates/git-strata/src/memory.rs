//! Discovery, local search and audit of verified, session-scoped editions.
//! No search text leaves this process.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use strata_daemon::memory::retention::{MAX_BYTES, MAX_ENTRIES};
use strata_daemon::{MEMORY_READ_BUDGET, memory};
use strata_types::{BlobId, Code, Config, RepoName, StrataError, serde_rfc3339};

use crate::Result;
use crate::args::MemoryCmd;
use crate::ctx::Ctx;
use crate::envelope::Envelope;
use crate::ro;
use crate::rpc::{CallError, Kind};
use crate::wait::{self, Deadline};

const FEATURE: &str = "memory.read.v1";

fn error(code: Code, reason: &str) -> StrataError {
    let message = match reason {
        "memory_query" => "use 1–512 UTF-8 bytes of nonblank text and a limit of 1–20",
        "memory_query_incomplete" => "project memory search is incomplete",
        "memory_lint" => "project memory audit failed",
        _ => "project memory discovery failed",
    };
    StrataError::new(code, message).with_detail(json!({"reason":reason}))
}

fn changed() -> StrataError {
    error(Code::Drift, "memory_changed")
}

fn io_error() -> StrataError {
    error(Code::Unknown, "memory_io")
}

fn limit() -> StrataError {
    error(Code::TooLarge, "memory_read_limit")
}

// Never pass through a socket path, a selector, or a peer's free text.
fn call_error(failure: CallError) -> StrataError {
    let e = failure.into_error();
    let reason = e
        .detail
        .as_ref()
        .and_then(|d| d["reason"].as_str())
        .unwrap_or_default();
    match reason {
        "daemon_too_old" | "unknown_method" => StrataError::new(
            Code::Unsupported,
            "the daemon does not support project memory",
        )
        .with_detail(json!({"reason":"daemon_too_old","feature":FEATURE})),
        "client_timeout" | "memory_read_limit" => limit(),
        "daemon_down"
        | "starting"
        | "store_unavailable"
        | "upgrading"
        | "too_many_open_files"
        | "client_too_old"
        | "memory_session"
        | "memory_scope"
        | "stale_cwd"
        | "memory_changed"
        | "memory_identity" => error(e.code, reason),
        _ => io_error(),
    }
}

fn running(ctx: &Ctx) -> Result<()> {
    let lock = strata_daemon::lock_path(&ctx.paths.config_dir);
    match strata_daemon::startup::instance_running(&lock) {
        Ok(true) => Ok(()),
        Ok(false) => Err(error(Code::Busy, "daemon_down")),
        Err(_) => Err(io_error()),
    }
}

// A pending config edit can replace the file. In particular, a FIFO must
// never leave discovery waiting for a writer outside its deadline.
fn config_source(ctx: &Ctx) -> Result<Vec<u8>> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&ctx.paths.config_file)
        .map_err(|_| io_error())?;
    let meta = file.metadata().map_err(|_| io_error())?;
    if !meta.is_file() {
        return Err(changed());
    }
    let mut bytes = Vec::new();
    file.take(meta.len().saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| io_error())?;
    if bytes.len() as u64 != meta.len() {
        return Err(changed());
    }
    Ok(bytes)
}

enum Operation {
    Path,
    Status,
    Query { terms: Vec<String>, limit: usize },
    Lint,
}

impl Operation {
    fn query(text: &std::ffi::OsStr, limit: &str) -> Result<Self> {
        let invalid = || error(Code::InvalidInput, "memory_query");
        let text = text
            .to_str()
            .filter(|s| s.len() <= 512 && !s.trim().is_empty())
            .ok_or_else(invalid)?;
        let limit = limit
            .parse::<usize>()
            .ok()
            .filter(|n| (1..=20).contains(n))
            .ok_or_else(invalid)?;
        Ok(Self::Query {
            terms: text.split_whitespace().map(str::to_lowercase).collect(),
            limit,
        })
    }
}

pub(crate) fn run(ctx: &Ctx, cmd: MemoryCmd) -> Result<Envelope> {
    let (args, read) = match cmd {
        MemoryCmd::Path(args) => (args, Operation::Path),
        MemoryCmd::Status(args) => (args, Operation::Status),
        MemoryCmd::Query { args, text, limit } => (args, Operation::query(&text, &limit)?),
        MemoryCmd::Lint(args) => (args, Operation::Lint),
    };
    let repo = args
        .repo
        .map(RepoName::try_from)
        .transpose()
        .map_err(|_| error(Code::InvalidInput, "memory_scope"))?;
    let budget = wait::budget(&ctx.wait, MEMORY_READ_BUDGET.as_secs())?
        .unwrap_or(MEMORY_READ_BUDGET)
        .min(MEMORY_READ_BUDGET);
    let deadline = Deadline::fixed(budget)?;
    // A stalled local read must not outlive the caller's budget. Only the
    // waiting thread can emit a reply. The reader never holds a writer lock.
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let ctx = ctx.clone();
    std::thread::Builder::new()
        .spawn(move || {
            let _ = tx.send(resolve(
                &ctx,
                args.session.as_deref(),
                repo,
                read,
                &deadline,
            ));
        })
        .map_err(|_| io_error())?;
    rx.recv_timeout(budget).map_err(|err| match err {
        std::sync::mpsc::RecvTimeoutError::Timeout => limit(),
        std::sync::mpsc::RecvTimeoutError::Disconnected => io_error(),
    })?
}

// Include all tracked generations even when the caller requests one row.
// Two successful RPCs can straddle a move or an add with unchanged editions.
#[derive(PartialEq)]
struct Scope {
    params: Value,
    created: SystemTime,
    tracked: BTreeMap<RepoName, (u64, strata_store::Health)>,
}

fn scope(
    store: &strata_store::Store,
    session: Option<&str>,
    repo: Option<&RepoName>,
) -> Result<Scope> {
    let cwd = std::env::current_dir().map_err(|_| error(Code::NoSuchSession, "stale_cwd"))?;
    let selected = memory::select(store, &cwd, session)?;
    let record = store
        .session(&selected.session)
        .map_err(|_| io_error())?
        .filter(|s| s.lifecycle == strata_store::Lifecycle::Active)
        .ok_or_else(changed)?;
    let mut tracked = BTreeMap::new();
    for (name, ws) in &record.manifest.repos {
        if ws.tracked {
            let row = record.workspaces.get(name).ok_or_else(changed)?;
            tracked.insert(name.clone(), (row.generation, row.health));
        }
    }
    if repo.is_some_and(|r| !tracked.contains_key(r)) {
        return Err(error(Code::InvalidInput, "memory_scope"));
    }
    let params = serde_json::to_value(strata_daemon::rpc::MemoryResolveParams {
        session: selected.session,
        cwd: selected.cwd,
        repo: repo.cloned(),
    })
    .map_err(|_| error(Code::InvalidInput, "memory_scope"))?;
    Ok(Scope {
        params,
        created: record.created,
        tracked,
    })
}

fn resolve(
    ctx: &Ctx,
    session: Option<&str>,
    repo: Option<RepoName>,
    read: Operation,
    deadline: &Deadline,
) -> Result<Envelope> {
    let begin = || {
        // launchd may own the socket even while the daemon is down.
        running(ctx)?;
        let call = ctx
            .begin_gated("memory_resolve", Kind::Read, Some(deadline))
            .map_err(call_error)?;
        strata_client::require_feature(&call.status, FEATURE)?;
        Ok::<_, StrataError>(call)
    };
    let call = begin()?;
    // Parse the very bytes that the daemon applied. Never open a store at a
    // root named only by a pending or rejected edit to config.toml.
    let applied = &call.status["config"];
    let generation = applied["generation"].as_u64().ok_or_else(changed)?;
    let source = config_source(ctx)?;
    let hash = strata_daemon::reload::source_hash(&source).map_err(|_| io_error())?;
    if applied["hash"] != hash {
        return Err(changed());
    }
    let config = Config::parse(std::str::from_utf8(&source).map_err(|_| changed())?)
        .map_err(|_| changed())?;
    let store = ro::open_store(&config).map_err(|e| {
        if e.code == Code::Unsupported {
            error(Code::Unsupported, "cli_too_old")
        } else {
            io_error()
        }
    })?;
    let capture = || scope(&store, session, repo.as_ref());
    let before = capture()?;
    let descriptors = |mut call: crate::ctx::NegotiatedCall<'_>| {
        if call.status["config"]["generation"] != generation
            || call.status["config"]["hash"] != hash
        {
            return Err(changed());
        }
        running(ctx)?;
        let data = call.send(&before.params).map_err(call_error)?;
        if data["generation"] != generation
            || data["source_hash"] != hash
            || config_source(ctx).map_err(|_| changed())? != source
            || capture().as_ref() != Ok(&before)
        {
            return Err(changed());
        }
        // A peer change must not add, omit or reorder a participant.
        let expected = before
            .tracked
            .keys()
            .filter(|name| repo.as_ref().is_none_or(|r| r == *name))
            .map(|name| Some(name.as_str()));
        let rows = data["repos"].as_array().ok_or_else(changed)?;
        if rows.is_empty() || !expected.eq(rows.iter().map(|r| r["repo"].as_str())) {
            return Err(changed());
        }
        rows.iter()
            .map(|row| project(row, &config.paths.root, &read))
            .collect::<Result<Vec<_>>>()
    };
    let rows = descriptors(call)?;
    let result = match read {
        Operation::Path | Operation::Status => Envelope::ok(json!({"repos":rows})),
        Operation::Query { .. } | Operation::Lint => {
            let result = local(&config, &rows, &read, deadline)?;
            if descriptors(begin()?)? != rows {
                return Err(changed());
            }
            result
        }
    };
    if result.line().len() > strata_daemon::MAX_FRAME + 1
        || deadline.remaining() == Some(Duration::ZERO)
    {
        return Err(limit());
    }
    Ok(result)
}

fn bundle_key<'a>(root: &Path, path: &'a str) -> Option<&'a str> {
    Path::new(path)
        .strip_prefix(root.join("memory/v1/repos"))
        .ok()?
        .iter()
        .next()?
        .to_str()
}

fn valid_bundle(root: &Path, path: &str, revision: &str) -> bool {
    let Some(key) = bundle_key(root, path) else {
        return false;
    };
    // Match the spelling too. Path equality alone normalizes extra separators
    // and dot components.
    root.is_absolute()
        && BlobId::try_from(key.to_owned()).is_ok()
        && BlobId::try_from(revision.to_owned()).is_ok()
        && root
            .join("memory/v1/repos")
            .join(key)
            .join("editions")
            .join(revision)
            .join("bundle")
            .to_str()
            == Some(path)
}

fn valid_time(value: &Value) -> bool {
    let Some(text) = value.as_str() else {
        return false;
    };
    text.get(..4)
        .and_then(|y| y.parse::<u16>().ok())
        .is_some_and(|y| y >= 1970)
        && serde_rfc3339::parse(text)
            .and_then(|t| serde_rfc3339::format(&t))
            .as_deref()
            == Ok(text)
}

fn project(row: &Value, root: &Path, read: &Operation) -> Result<Value> {
    let missing = row["revision"].is_null()
        && row["path"].is_null()
        && row["oldest_at"].is_null()
        && row["newest_at"].is_null();
    let valid = match row["state"].as_str() {
        Some("ready") => {
            let path = row["path"].as_str().ok_or_else(changed)?;
            let revision = row["revision"].as_str().ok_or_else(changed)?;
            if !valid_bundle(root, path, revision) {
                return Err(error(Code::InvalidInput, "memory_root"));
            }
            row["reason"].is_null()
                && row["entries"]
                    .as_u64()
                    .is_some_and(|n| (1..=MAX_ENTRIES as u64).contains(&n))
                && row["bytes"]
                    .as_u64()
                    .is_some_and(|n| (1..=MAX_BYTES).contains(&n))
                && valid_time(&row["oldest_at"])
                && valid_time(&row["newest_at"])
        }
        Some("empty") => {
            missing && row["entries"] == 0 && row["bytes"] == 0 && row["reason"].is_null()
        }
        Some("unavailable") => {
            missing
                && row["entries"].is_null()
                && row["bytes"].is_null()
                && row["reason"]
                    .as_str()
                    .is_some_and(|r| strata_daemon::rpc::MEMORY_ROW_REASONS.contains(&r))
        }
        _ => false,
    };
    if !valid || row["max_entries"] != MAX_ENTRIES || row["max_bytes"] != MAX_BYTES {
        return Err(changed());
    }
    let mut out = summary(row);
    if !matches!(read, Operation::Status) {
        out["path"] = row["path"].clone();
    }
    if matches!(read, Operation::Path) {
        if !row["reason"].is_null() {
            out["reason"] = row["reason"].clone();
        }
    } else {
        for key in [
            "entries",
            "bytes",
            "oldest_at",
            "newest_at",
            "max_entries",
            "max_bytes",
            "reason",
        ] {
            out[key] = row[key].clone();
        }
    }
    Ok(out)
}

fn summary(row: &Value) -> Value {
    json!({"repo":row["repo"], "state":row["state"], "revision":row["revision"]})
}

fn local(
    config: &Config,
    rows: &[Value],
    read: &Operation,
    deadline: &Deadline,
) -> Result<Envelope> {
    let mut repos = Vec::with_capacity(rows.len());
    // The rows are already in RepoName order. Retain at most the global
    // limit between repos, including when a single repo has many matches.
    let mut best = BTreeMap::new();
    let mut failed = false;
    for (index, row) in rows.iter().enumerate() {
        if deadline.remaining() == Some(Duration::ZERO) {
            return Err(limit());
        }
        let mut out = summary(row);
        let mut reason = row["reason"].as_str();
        if row["state"] == "ready" {
            match inspect(config, row, read) {
                Ok(hits) => {
                    if let Operation::Query { limit, .. } = read {
                        for hit in hits {
                            best.insert((Reverse(hit.at), index, hit.id), hit.value);
                            if best.len() > *limit {
                                best.pop_last();
                            }
                        }
                    }
                }
                Err(e) if e.code == Code::Drift => return Err(e),
                Err(e) => {
                    let why = e.detail.as_ref().and_then(|d| d["reason"].as_str());
                    reason = Some(
                        strata_daemon::rpc::MEMORY_ROW_REASONS
                            .iter()
                            .copied()
                            .find(|r| Some(*r) == why)
                            .unwrap_or("memory_io"),
                    );
                }
            }
        }
        if let Some(reason) = reason {
            failed = true;
            out["state"] = json!("unavailable");
            out["revision"] = Value::Null;
            out["reason"] = json!(reason);
        }
        if matches!(read, Operation::Lint) {
            out["passed"] = json!(reason.is_none());
            // The verifier stops at the first unsafe or inconsistent input.
            // Never walk past it to manufacture additional findings.
            out["counts"] = reason.map_or_else(|| json!({}), |r| json!({(r):1}));
        } else {
            out["hits"] = json!([]);
        }
        repos.push(out);
    }
    for ((_, index, _), hit) in best {
        repos[index]["hits"]
            .as_array_mut()
            .expect("query row")
            .push(hit);
    }
    let data = json!({"repos":repos});
    if failed {
        let reason = if matches!(read, Operation::Lint) {
            "memory_lint"
        } else {
            "memory_query_incomplete"
        };
        return Ok(Envelope::err_with(error(Code::CheckFailed, reason), data));
    }
    Ok(Envelope::ok(data))
}

struct Hit {
    at: SystemTime,
    id: BlobId,
    value: Value,
}

// Decode only public fields from the canonical manifest. The vault verifier
// has already reproduced all three indexes and every note byte for byte.
#[derive(serde::Deserialize)]
struct Manifest {
    entries: Vec<Entry>,
}

#[derive(serde::Deserialize)]
struct Entry {
    order: Order,
    outcome: memory::format::Outcome,
}

#[derive(serde::Deserialize)]
struct Order {
    id: BlobId,
    completed_at: SystemTime,
}

fn inspect(config: &Config, row: &Value, read: &Operation) -> Result<Vec<Hit>> {
    let name = RepoName::try_from(row["repo"].as_str().ok_or_else(changed)?.to_owned())
        .map_err(|_| changed())?;
    let path = row["path"].as_str().ok_or_else(changed)?;
    let key = bundle_key(&config.paths.root, path).ok_or_else(changed)?;
    let revision = row["revision"].as_str().ok_or_else(changed)?;
    let edition = memory::vault::inspect_local(config, &name, Some((key, revision)))?
        .edition
        .ok_or_else(changed)?;
    let corrupt = || error(Code::Corrupt, "memory_manifest");
    let Manifest { entries } = serde_json::from_slice(edition.manifest()).map_err(|_| corrupt())?;
    let at = |entry: Option<&Entry>| {
        serde_rfc3339::format(&entry.ok_or_else(corrupt)?.order.completed_at).map_err(|_| corrupt())
    };
    if row["bytes"] != edition.bytes()
        || row["entries"] != entries.len()
        || row["oldest_at"] != at(entries.last())?
        || row["newest_at"] != at(entries.first())?
    {
        return Err(changed());
    }
    let mut hits = Vec::new();
    let Operation::Query { terms, .. } = read else {
        return Ok(hits);
    };
    for entry in entries {
        let Order { id, completed_at } = entry.order;
        let path = format!("wiki/sources/{id}.md");
        let bytes = edition.bundle().get(&path).ok_or_else(corrupt)?;
        let note = std::str::from_utf8(bytes).map_err(|_| corrupt())?;
        let (header, body) = note.split_once("\n---\n").ok_or_else(corrupt)?;
        let title = header
            .lines()
            .find_map(|line| line.strip_prefix("title: \"")?.strip_suffix('"'))
            .ok_or_else(corrupt)?;
        let searchable = format!("{title}\n{body}").to_lowercase();
        if !terms.iter().all(|term| searchable.contains(term)) {
            continue;
        }
        let text = body.strip_prefix("\n# Outcome\n\n").ok_or_else(corrupt)?;
        let excerpt = format!("{title}. {}", text.trim_end().replace('\n', " "));
        // Even the largest v1 path count fits. Refuse an unexpected template.
        if excerpt.len() > 512 {
            return Err(corrupt());
        }
        let value = json!({
            "id": id,
            "path": path,
            "completed_at": serde_rfc3339::format(&completed_at).map_err(|_| corrupt())?,
            "outcome": entry.outcome,
            "excerpt": excerpt,
        });
        hits.push(Hit {
            at: completed_at,
            id,
            value,
        });
    }
    Ok(hits)
}
