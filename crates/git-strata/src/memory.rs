//! Read-only discovery. The daemon verifies editions, the CLI checks the
//! applied catalog and projects only the fields of the requested command.

use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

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
    StrataError::new(code, "project memory discovery failed").with_detail(json!({"reason":reason}))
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

pub(crate) fn run(ctx: &Ctx, cmd: MemoryCmd) -> Result<Envelope> {
    let (args, paths) = match cmd {
        MemoryCmd::Path(args) => (args, true),
        MemoryCmd::Status(args) => (args, false),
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
    // launchd may own the socket even while the daemon is down.
    running(ctx)?;
    let mut call = ctx
        .begin_gated("memory_resolve", Kind::Read, Some(&deadline))
        .map_err(call_error)?;
    strata_client::require_feature(&call.status, FEATURE)?;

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
    let cwd = std::env::current_dir().map_err(|_| error(Code::NoSuchSession, "stale_cwd"))?;
    let selected = memory::select(&store, &cwd, args.session.as_deref())?;
    let params = serde_json::to_value(strata_daemon::rpc::MemoryResolveParams {
        session: selected.session.clone(),
        cwd: selected.cwd,
        repo: repo.clone(),
    })
    .map_err(|_| error(Code::InvalidInput, "memory_scope"))?;
    running(ctx)?;
    let data = call.send(&params).map_err(call_error)?;
    if data["generation"] != generation
        || data["source_hash"] != hash
        || config_source(ctx).map_err(|_| changed())? != source
    {
        return Err(changed());
    }
    // A peer change must not add, omit or reorder a participant.
    let record = store
        .session(&selected.session)
        .map_err(|_| io_error())?
        .filter(|s| s.lifecycle == strata_store::Lifecycle::Active)
        .ok_or_else(changed)?;
    let expected = record
        .manifest
        .repos
        .iter()
        .filter(|(name, ws)| ws.tracked && repo.as_ref().is_none_or(|r| r == *name))
        .map(|(name, _)| Some(name.as_str()));
    let rows = data["repos"].as_array().ok_or_else(changed)?;
    if rows.is_empty() || !expected.eq(rows.iter().map(|r| r["repo"].as_str())) {
        return Err(changed());
    }
    let repos = rows
        .iter()
        .map(|row| project(row, &config.paths.root, paths))
        .collect::<Result<Vec<_>>>()?;
    if deadline.remaining().is_some_and(|left| left.is_zero()) {
        return Err(limit());
    }
    Ok(Envelope::ok(json!({"repos":repos})))
}

fn valid_bundle(root: &Path, path: &str, revision: &str) -> bool {
    let parents = root.join("memory/v1/repos");
    let Some(key) = Path::new(path)
        .strip_prefix(&parents)
        .ok()
        .and_then(|p| p.iter().next())
        .and_then(|s| s.to_str())
    else {
        return false;
    };
    // Match the spelling too. Path equality alone normalizes extra separators
    // and dot components.
    root.is_absolute()
        && BlobId::try_from(key.to_owned()).is_ok()
        && BlobId::try_from(revision.to_owned()).is_ok()
        && parents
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

fn project(row: &Value, root: &Path, paths: bool) -> Result<Value> {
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
    let mut out = json!({"repo":row["repo"], "state":row["state"], "revision":row["revision"]});
    if paths {
        out["path"] = row["path"].clone();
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
