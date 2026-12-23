//! `git-strata history` (cli.md "Session history"): a session's recorded
//! checkpoints, read only.
//!
//! list, show and diff ask the daemon, and read the store here only when none
//! is listening. export always runs here and asks no daemon, so that it can
//! write only where its caller can.

use std::path::Path;

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use strata_daemon::history;
use strata_overlay::ExportRequest;
use strata_store::Store;
use strata_types::{CheckpointId, Code, Config, RepoPath, SessionId, StrataError};

use crate::args::HistoryCmd;
use crate::cmds::{absolute, invalid};
use crate::confirm::parse_id;
use crate::ctx::Ctx;
use crate::envelope::Envelope;
use crate::rpc::{CallError, Kind};
use crate::{Result, ro};

/// The feature a daemon lists when it has the `history_*` methods.
const FEATURE: &str = "session.history";

pub(crate) fn run(ctx: &Ctx, cmd: HistoryCmd) -> Result<Envelope> {
    let config = ctx.config()?;
    let store = ro::open_store(&config)?;
    let source = Source { ctx, store: &store };
    let data = match cmd {
        HistoryCmd::List {
            session,
            repo,
            reasons,
            path,
            limit,
            cursor,
        } => {
            let params = json!({
                "session": session_id(&store, session.as_deref())?,
                "repo": repo.as_deref().map(ro::repo_name).transpose()?,
                "reasons": reasons,
                "path": path.as_deref().map(repo_path).transpose()?,
                "limit": limit,
                "cursor": cursor,
            });
            source.call("history_list", params, Kind::Read, history::list)?
        }
        HistoryCmd::Show {
            checkpoint,
            session,
            limit,
            cursor,
        } => {
            let params = json!({
                "checkpoint": checkpoint_id(&checkpoint)?,
                "session": session_id(&store, session.as_deref())?,
                "limit": limit,
                "cursor": cursor,
            });
            source.call("history_show", params, Kind::Read, history::show)?
        }
        HistoryCmd::Diff {
            from,
            to,
            base: _,
            session,
            paths,
            max_files,
            max_file_bytes,
            max_text_bytes,
            cursor,
        } => {
            let first = checkpoint_id(&from)?;
            // `diff CP --base` has no TO.
            let (from, to) = match to {
                Some(to) => (Some(first), checkpoint_id(&to)?),
                None => (None, first),
            };
            let params = json!({
                "from": from,
                "to": to,
                "session": session_id(&store, session.as_deref())?,
                "paths": repo_paths(&paths)?,
                "max_files": max_files,
                "max_file_bytes": max_file_bytes,
                "max_text_bytes": max_text_bytes,
                "cursor": cursor,
            });
            source.call("history_diff", params, Kind::Read, history::diff)?
        }
        HistoryCmd::Export {
            checkpoint,
            to,
            paths,
            session,
        } => {
            let id = checkpoint_id(&checkpoint)?;
            let paths = repo_paths(&paths)?;
            let session = session_id(&store, session.as_deref())?;
            let protected = read_only_dirs(ctx, &config);
            let req = ExportRequest {
                paths: &paths,
                target: &absolute(&to),
                protected: &protected,
            };
            history::export(&store, &session, id, &req)?
        }
    };
    Ok(Envelope::ok(data))
}

struct Source<'a> {
    ctx: &'a Ctx,
    store: &'a Store,
}

impl Source<'_> {
    /// The daemon's answer; `local`'s when no daemon is listening.
    fn call<P: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
        kind: Kind,
        local: fn(&Store, &P) -> Result<Value>,
    ) -> Result<Value> {
        match self.ask(method, &params, kind) {
            Err(CallError::Down(_)) => {
                let params = serde_json::from_value(params)
                    .map_err(|e| StrataError::new(Code::Unknown, format!("{method}: {e}")))?;
                local(self.store, &params)
            }
            reply => reply.map_err(CallError::into_error),
        }
    }

    fn ask(
        &self,
        method: &str,
        params: &Value,
        kind: Kind,
    ) -> std::result::Result<Value, CallError> {
        let mut call = self.ctx.begin_gated(method, kind, None)?;
        strata_client::require_feature(&call.status, FEATURE).map_err(CallError::Failed)?;
        call.send(params)
    }
}

/// The session whose history is read. An id is taken as it is, whatever
/// became of the session: the history lookup alone finds closed ones. A
/// ticket or the current directory names a live session, as everywhere.
fn session_id(store: &Store, selector: Option<&str>) -> Result<SessionId> {
    let Some(s) = selector else {
        return Ok(ro::session_or_cwd(store, None)?.0);
    };
    if let Ok(id) = SessionId::try_from(s.to_owned()) {
        return Ok(id);
    }
    ro::select(store, s).map_err(|mut e| {
        if e.code == Code::NoSuchSession {
            e.message = format!(
                "{}; a closed session is found by its exact id only",
                e.message
            );
        }
        e
    })
}

fn checkpoint_id(s: &str) -> Result<CheckpointId> {
    CheckpointId::try_from(parse_id(s, "checkpoint")?)
}

fn repo_paths(paths: &[String]) -> Result<Vec<RepoPath>> {
    paths.iter().map(|p| repo_path(p)).collect()
}

/// A path from the repo's root. It is not resolved against the current
/// directory: a closed session has no workspace to be in.
fn repo_path(p: &str) -> Result<RepoPath> {
    RepoPath::try_from(p.trim_end_matches('/').to_owned()).map_err(|_| {
        invalid(
            "path",
            format!("{p:?} is not a path from the repo's root, such as src/a.ts"),
        )
    })
}

/// Besides the store, where strata itself creates nothing: the main
/// checkouts, and the directory of its own configuration.
fn read_only_dirs<'a>(ctx: &'a Ctx, config: &'a Config) -> Vec<&'a Path> {
    let checkouts = config.repos.values().map(|r| r.path.as_path());
    checkouts.chain([ctx.paths.config_dir.as_path()]).collect()
}

#[cfg(test)]
mod tests {
    use strata_daemon::history::{
        Bounds, LIST_LIMIT, MAX_FILE_BYTES, MAX_FILES, MAX_TEXT_BYTES, SHOW_LIMIT,
    };
    use strata_daemon::{GC_KEEP, STORE_GC_KEEP};

    use crate::help;

    #[test]
    fn the_help_states_the_bounds_in_force() {
        for (text, flag, b) in [
            (help::HISTORY_LIST_AFTER, "--limit", LIST_LIMIT),
            (help::HISTORY_SHOW_AFTER, "--limit", SHOW_LIMIT),
            (help::HISTORY_DIFF_AFTER, "--max-files", MAX_FILES),
            (help::HISTORY_DIFF_AFTER, "--max-file-bytes", MAX_FILE_BYTES),
            (help::HISTORY_DIFF_AFTER, "--max-text-bytes", MAX_TEXT_BYTES),
        ] {
            let Bounds {
                min, default, max, ..
            } = b;
            let stated = format!("{flag} is {min} to {max} (default {default})");
            assert!(text.contains(&stated), "{stated}");
        }
        for (what, keep) in [
            ("a base {} days old", GC_KEEP),
            ("({} days after it closed)", STORE_GC_KEEP),
        ] {
            let stated = what.replace("{}", &(keep.as_secs() / 86_400).to_string());
            assert!(help::HISTORY_AFTER.contains(&stated), "{stated}");
        }
    }
}
