//! The commands that can ask a human (cli.md §3 table, §5 steps 2 and the
//! "confirm class" display): `deps approve`, `push`, `publish`, `rm`,
//! `resolve`, `chain`, `config relax`, plus `assign` (`publish --assign`
//! is the same call, D13). Every TTY check runs before any connection.

use std::collections::BTreeMap;
use std::io::BufRead;

use serde_json::{Value, json};
use strata_gitio::Git;
use strata_publish::message::Messages;
use strata_publish::strict::{DROPPED, INTERRUPTED};
use strata_store::Store;
use strata_types::{
    CheckpointId, Code, Config, ProposalId, ReleaseGroup, RepoName, RepoPath, SessionId,
    StrataError,
};

use crate::args::AcceptOrigin;
use crate::ctx::Ctx;
use crate::envelope::Envelope;
use crate::ro::{self, repo_name};
use crate::rpc::{Kind, Stopped};
use crate::tty::{require_tty_for, stdin_is_tty};
use crate::{Result, show};

fn invalid(reason: &str, message: impl Into<String>) -> StrataError {
    StrataError::new(Code::InvalidInput, message).with_detail(json!({ "reason": reason }))
}

/// A decimal id within `i64::MAX`.
pub fn parse_id(s: &str, what: &str) -> Result<u64> {
    let n: u64 = s
        .parse()
        .map_err(|_| invalid("id", format!("{what} {s:?} is not a decimal number")))?;
    if n > i64::MAX as u64 {
        return Err(invalid("id", format!("{what} {s} exceeds i64::MAX")));
    }
    Ok(n)
}

/// A configured repo: `NoSuchRepo` when the configuration loads and does
/// not name it (no connection).
fn known_repo(config: Option<&Config>, name: &RepoName) -> Result<()> {
    if let Some(c) = config {
        c.repo(name)?;
    }
    Ok(())
}

/// A push outcome as the envelope: `Pushed` succeeds, `Refused` is
/// `PushRefused`, `Unknown` is `Unknown`; the outcome stays in `data`.
fn outcome_result(repo: &RepoName, outcome: &Value, data: Value) -> Envelope {
    match outcome.get("kind").and_then(Value::as_str) {
        Some("Pushed") => Envelope::ok(data),
        Some("Refused") => {
            let msg = outcome
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("the remote refused the push");
            Envelope::err_with(
                StrataError::new(Code::PushRefused, msg.to_string())
                    .with_detail(json!({ "repo": repo.as_str() })),
                data,
            )
        }
        _ => Envelope::err_with(
            StrataError::new(
                Code::Unknown,
                format!("whether the push of {repo} landed is unknown; the chain stays"),
            )
            .with_detail(json!({ "reason": "push_unknown", "repo": repo.as_str() })),
            data,
        ),
    }
}

// ---- push ---------------------------------------------------------------

pub fn push(ctx: &Ctx, repo: &str) -> Result<Envelope> {
    let name = repo_name(repo)?;
    let config = ctx.config().ok();
    known_repo(config.as_ref(), &name)?;
    let mut shown = None;
    if ctx.pins().needs_confirm(config.as_ref(), &name) {
        require_tty_for("push")?;
        if let Some(rc) = config.as_ref().and_then(|c| c.repos.get(&name)) {
            shown = show::push_plan(&name, rc, "confirm");
        }
    }
    // Review H2: the daemon pushes only the chain top shown here.
    let reply = ctx.call(
        "push",
        json!({ "repo": name.as_str(), "shown": shown }),
        Kind::Write,
    );
    // Old and new daemons both distinguish Equal from Absent, Behind and
    // Diverged. Never infer success from a local read or an error message.
    let data = match reply {
        Ok(data) => data,
        Err(e)
            if e.code == Code::NoCommit
                && e.detail.as_ref().is_some_and(|d| d["state"] == "Equal") =>
        {
            let detail = e.detail.unwrap();
            let mut data = json!({"status":"noop", "repo":name, "branch":detail["branch"]});
            if let Some(top) = detail["chain_top"]
                .as_str()
                .or_else(|| shown.as_ref().map(|c| c.as_str()))
            {
                data["commit"] = json!(top);
            }
            add_checkout_warning(config.as_ref(), &name, &mut data);
            return Ok(Envelope::ok(data));
        }
        Err(e) if matches!(e.code, Code::NoCommit | Code::PushRefused) => {
            let mut data = json!({});
            add_checkout_warning(config.as_ref(), &name, &mut data);
            return Ok(Envelope::err_with(e, data));
        }
        Err(e) => return Err(e),
    };
    let outcome = data.get("push").cloned().unwrap_or(Value::Null);
    // Publish.md D2a: a headless push may have replayed the chain first.
    let mut shown_data = outcome.clone();
    if let Some(m) = shown_data.as_object_mut() {
        for k in [
            "commit",
            "replayed",
            "rebases",
            "warnings",
            "closed",
            "auto_close",
        ] {
            if let Some(v) = data.get(k) {
                m.insert(k.into(), v.clone());
            }
        }
    }
    add_checkout_warning(config.as_ref(), &name, &mut shown_data);
    Ok(outcome_result(&name, &outcome, shown_data))
}

fn add_checkout_warning(config: Option<&Config>, name: &RepoName, data: &mut Value) {
    let Some(data) = data.as_object_mut() else {
        return;
    };
    let Some(rc) = config.and_then(|c| c.repos.get(name)) else {
        return;
    };
    let Ok(git) = Git::open_for_query(&rc.path) else {
        return;
    };
    let top = data
        .get("commit")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .or_else(|| {
            // A refusal or an older daemon's Equal has no reported tip.
            let chain = strata_deps::publish_chain(&git, &rc.publish.branch).ok()??;
            show::checkout_base(&chain).cloned()
        });
    if let Some(warning) = top.and_then(|top| show::checkout_warning(&git, &top, None))
        && let Some(warnings) = data
            .entry("warnings")
            .or_insert_with(|| json!([]))
            .as_array_mut()
    {
        warnings.push(warning);
    }
}

// ---- config relax --------------------------------------------------------

pub fn config_relax(ctx: &Ctx, repo: &str) -> Result<Envelope> {
    let name = repo_name(repo)?;
    require_tty_for("config relax")?;
    let config = ctx.config().ok();
    known_repo(config.as_ref(), &name)?;
    eprintln!("confirm relaxing the pinned safety settings of {name} to what config.toml says");
    let mut params = json!({ "repo": name.as_str() });
    // One negotiated call: the feature check and the write share a budget.
    let mut call = ctx
        .begin_gated("config_relax", Kind::Write, None)
        .map_err(crate::rpc::CallError::into_error)?;
    if crate::reload::has_reload(&call.status) {
        let cfg = config
            .as_ref()
            .and_then(|c| c.repos.get(&name))
            .ok_or_else(|| {
                StrataError::new(
                    Code::InvalidInput,
                    "read config.toml before confirming its flags",
                )
            })?;
        let shown = strata_daemon::confirm_flow::flags_of(cfg);
        let pinned = std::fs::read(&ctx.paths.pins)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .map(|p| p["repos"][name.as_str()].clone());
        eprintln!(
            "{} -> {}",
            pinned.unwrap_or(Value::Null),
            serde_json::to_value(&shown).unwrap()
        );
        params["shown"] = serde_json::to_value(shown).unwrap();
    }
    let data = call
        .send(&params)
        .map_err(crate::rpc::CallError::into_error)?;
    Ok(Envelope::ok(data))
}

// ---- rm --------------------------------------------------------------------

pub fn rm(ctx: &Ctx, session: &str, discard: bool, no_trash: bool) -> Result<Envelope> {
    if discard {
        require_tty_for(if no_trash {
            "rm --discard --no-trash"
        } else {
            "rm --discard"
        })?;
    }
    let config = ctx.config()?;
    let store = ro::open_store(&config)?;
    let id = ro::select(&store, session)?;
    if discard {
        eprintln!("remove session {id}: its unpublished changes will be discarded");
    }
    if no_trash {
        eprintln!(
            "remove session {id}: its directories are deleted at once, not kept in the trash"
        );
    }
    // R2: Ctrl-C / SIGTERM tell "not sent" from "the daemon goes on".
    crate::interrupt::install();
    let mut params = json!({ "session": id.as_str(), "discard": discard });
    if no_trash {
        // Only sent when asked: an older daemon refuses the unknown field
        // instead of quietly keeping the trash.
        params["no_trash"] = json!(true);
    }
    match ctx.call_interruptible("rm", params, Kind::Write) {
        Ok(r) => {
            let r = r?;
            // rm-followups R1 (iii): an older daemon has neither key.
            for o in r["orphans"].as_array().into_iter().flatten() {
                eprintln!(
                    "rm: {} was recreated after the retire; moved to trash too",
                    o["path"].as_str().unwrap_or("?")
                );
            }
            for w in r["warnings"].as_array().into_iter().flatten() {
                eprintln!(
                    "rm warning: {}",
                    w["message"]
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| w.to_string())
                );
            }
            Ok(Envelope::ok(r))
        }
        Err(stopped) => {
            let signal = crate::interrupt::exit_with_signal();
            let (code, reason, msg) = match stopped {
                Stopped::NotSent => (
                    Code::NotConfirmed,
                    "interrupted_not_sent",
                    format!("rm of {id} was not sent; nothing happened"),
                ),
                Stopped::Sent => (
                    Code::Unknown,
                    "interrupted_after_send",
                    format!(
                        "rm of {id} continues in the daemon and may still finish or be refused; check \
                         `git-strata status --session {id}` (last rm outcome)"
                    ),
                ),
            };
            eprintln!("{msg}");
            Err(StrataError::new(code, msg).with_detail(json!({
                "reason": reason,
                "session": id.as_str(),
                "sent": stopped == Stopped::Sent,
                "exit": signal,
            })))
        }
    }
}

// ---- resolve -------------------------------------------------------------

/// `resolve` / `chain` with no or two choices (§3.1), before anything else.
pub fn resolve_choice_error(n: usize) -> Result<Envelope> {
    one_choice(n).map(|_| Envelope::ok(Value::Null))
}

fn one_choice(n: usize) -> Result<()> {
    match n {
        0 => Err(invalid(
            "no_choice",
            "choose exactly one; there is no default",
        )),
        1 => Ok(()),
        _ => Err(invalid("both_choices", "choose exactly one")),
    }
}

pub fn resolve(
    ctx: &Ctx,
    session: &str,
    repo: &str,
    abandon: bool,
    accept: bool,
) -> Result<Envelope> {
    one_choice(abandon as usize + accept as usize)?;
    require_tty_for("resolve")?;
    let name = repo_name(repo)?;
    let config = ctx.config()?;
    let store = ro::open_store(&config)?;
    let id = ro::select(&store, session)?;
    let rec = ro::record(&store, &id)?;
    let scene = rec.scene.clone().unwrap_or(Value::Null);
    let ws = rec
        .workspaces
        .get(&name)
        .map(|w| format!("{w:?}"))
        .unwrap_or_else(|| "(no workspace record)".into());
    eprintln!("session {id} repo {name}: phase {:?}", rec.phase);
    eprintln!("  scene {scene}");
    eprintln!("  workspace {ws}");
    eprintln!(
        "  choices: abandon, accept; chosen: {}",
        if abandon { "abandon" } else { "accept" }
    );
    let data = ctx.call(
        "resolve_move",
        json!({ "session": id.as_str(), "repo": name.as_str(), "abandon": abandon, "accept": accept }),
        Kind::Write,
    )?;
    Ok(Envelope::ok(data))
}

// ---- chain -----------------------------------------------------------------

pub fn chain(
    ctx: &Ctx,
    repo: &str,
    accept_origin: Option<AcceptOrigin>,
    restore: bool,
) -> Result<Envelope> {
    one_choice(accept_origin.is_some() as usize + restore as usize)?;
    require_tty_for("chain")?;
    let name = repo_name(repo)?;
    let config = ctx.config()?;
    let rc = config.repo(&name)?;
    let git = Git::open(&rc.path)?;
    let branch = rc.publish.branch.clone();
    let ch = strata_deps::publish_chain(&git, &branch)?;
    if let Some(ch) = &ch {
        eprintln!(
            "{name} {branch}: origin {} chain top {} anchor {} ({:?})",
            ch.origin,
            ch.top
                .as_ref()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "-".into()),
            ch.anchor
                .as_ref()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "-".into()),
            ch.state
        );
    }
    let mut shown = None;
    let choice = match accept_origin {
        Some(AcceptOrigin::Replay) => "AcceptOriginReplay",
        Some(AcceptOrigin::Drop) => "AcceptOriginDrop",
        None => "Restore",
    };
    if restore {
        let Some(ch) = &ch else {
            return Err(invalid(
                "no_chain",
                format!("{name} has no origin/{branch}"),
            ));
        };
        let Some(top) = &ch.top else {
            return Err(invalid(
                "no_chain",
                format!("{name} has no local publish chain to restore"),
            ));
        };
        if !git.is_ancestor(&ch.origin, top)? {
            return Err(StrataError::new(Code::InvalidInput, "origin is not an ancestor of the chain; restoring would not fast-forward")
                .with_detail(json!({ "reason": "not_ancestor", "repo": name.as_str(), "origin": ch.origin, "top": top })));
        }
        if ctx.pins().needs_confirm(Some(&config), &name) {
            show::push_plan(&name, rc, "confirm");
        }
        shown = Some(top.clone());
    } else {
        eprintln!(
            "chosen: {}; nothing is pushed",
            if accept_origin == Some(AcceptOrigin::Replay) {
                "replay onto origin"
            } else {
                "drop the local chain"
            }
        );
    }
    let data = ctx.call(
        "chain_resolve",
        json!({ "repo": name.as_str(), "choice": choice, "shown": shown }),
        Kind::Write,
    )?;
    for w in data
        .get("warnings")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        eprintln!("warning: {w}");
    }
    Ok(match accept_origin {
        Some(AcceptOrigin::Replay) => Envelope::ok(
            json!({ "repo": name.as_str(), "choice": "accept_origin_replay", "refs_moved": true }),
        ),
        Some(AcceptOrigin::Drop) => Envelope::ok(
            json!({ "repo": name.as_str(), "choice": "accept_origin_drop", "refs_moved": true }),
        ),
        None => {
            let outcome = if data.get("pushed") == Some(&Value::Bool(true)) {
                json!({ "kind": "Pushed" })
            } else {
                json!({ "kind": "Unknown" })
            };
            outcome_result(
                &name,
                &outcome,
                json!({ "repo": name.as_str(), "choice": "restore", "outcome": outcome }),
            )
        }
    })
}

// ---- deps approve ----------------------------------------------------------

/// Sessions a read-only rollout plan would move (best effort; `None` when
/// the plan cannot be computed here).
fn planned_moves(
    config: &Config,
    store: &Store,
    id: ProposalId,
    only: &[SessionId],
) -> Option<ApprovePreview> {
    struct NoLock;
    impl strata_deps::RepoWriteLock for NoLock {
        fn with_write(
            &self,
            repo: &RepoName,
            _f: &mut dyn FnMut() -> strata_deps::Result<()>,
        ) -> strata_deps::Result<strata_deps::Result<()>> {
            Err(
                StrataError::new(Code::Busy, format!("the cli takes no lock on {repo}"))
                    .with_detail(json!({ "reason": "readonly_client" })),
            )
        }
    }
    let p = strata_deps::get_proposal(store, id).ok()?;
    let rc = config.repos.get(&p.repo)?;
    let git = Git::open(&rc.path).ok()?;
    let env = strata_deps::InstallEnv {
        path: std::env::var("PATH").unwrap_or_default(),
        timeout: std::time::Duration::from_secs(1),
        child_env: Vec::new(),
    };
    let ctx = strata_deps::Ctx {
        store,
        paths: &config.paths,
        repo: &p.repo,
        cfg: rc,
        git: &git,
        env: &env,
        locks: &NoLock,
    };
    let list: Vec<(SessionId, strata_types::WorkspaceState)> = ro::live(store)
        .ok()?
        .into_iter()
        .filter(|r| only.is_empty() || only.contains(&r.manifest.id))
        .filter_map(|r| {
            r.manifest
                .repos
                .get(&p.repo)
                .cloned()
                .map(|ws| (r.manifest.id.clone(), ws))
        })
        .collect();
    let plan = strata_deps::plan_rollout(&ctx, id, &list, only.is_empty()).ok()?;
    let mut moves = Vec::new();
    let mut blocked = Vec::new();
    for s in &plan.steps {
        match s {
            strata_deps::RolloutStep::Move { session, .. } => moves.push(session.to_string()),
            strata_deps::RolloutStep::Skip { session, reason } if !reason.settles() => {
                blocked.push((session.to_string(), skip_code(reason).to_string()));
            }
            _ => {}
        }
    }
    Some(ApprovePreview {
        repo: p.repo,
        moves,
        blocked,
    })
}

fn skip_code(reason: &strata_deps::SkipReason) -> &'static str {
    match reason {
        strata_deps::SkipReason::BaseAhead { .. } => "BaseAhead",
        strata_deps::SkipReason::Untracked => "Untracked",
        strata_deps::SkipReason::AlreadyThere => "AlreadyThere",
        strata_deps::SkipReason::Fork { .. } => "Fork",
        strata_deps::SkipReason::NotReady => "NotReady",
        strata_deps::SkipReason::OwnChange { .. } => "OwnChange",
        strata_deps::SkipReason::Drift { .. } => "Drift",
        strata_deps::SkipReason::OpenFiles { .. } => "OpenFiles",
        strata_deps::SkipReason::Error { .. } => "Error",
    }
}

struct ApprovePreview {
    repo: RepoName,
    moves: Vec<String>,
    blocked: Vec<(String, String)>,
}

/// A skip that leaves the proposal Pending; the kinds are those of
/// [`strata_deps::SkipReason::settles`].
fn blocking_skip(result: &Value) -> bool {
    if result.get("kind").and_then(Value::as_str) != Some("skipped") {
        return false;
    }
    let kind = result
        .get("code")
        .and_then(Value::as_str)
        .or_else(|| result.pointer("/detail/kind").and_then(Value::as_str))
        .unwrap_or("");
    !matches!(kind, "Untracked" | "AlreadyThere" | "BaseAhead" | "Fork")
}

fn state_kind(proposal: &Value) -> Option<&str> {
    proposal
        .pointer("/state/kind")
        .and_then(Value::as_str)
        .or_else(|| proposal.get("state").and_then(Value::as_str))
}

pub fn deps_approve(ctx: &Ctx, id: &str, sessions: &[String]) -> Result<Envelope> {
    deps_approve_with_cwd(ctx, id, sessions, &crate::args::CwdArgs::default())
}
pub fn deps_approve_with_cwd(
    ctx: &Ctx,
    id: &str,
    sessions: &[String],
    cwd: &crate::args::CwdArgs,
) -> Result<Envelope> {
    let n = parse_id(id, "proposal id")?;
    require_tty_for("deps approve")?;
    let pid = ProposalId::try_from(n)?;
    let config = ctx.config()?;
    let store = ro::open_store(&config).ok();
    let mut only = Vec::new();
    for s in sessions {
        match &store {
            Some(st) => only.push(ro::select(st, s)?),
            None => only.push(
                SessionId::try_from(s.clone())
                    .map_err(|_| invalid("session", format!("{s:?} is not a session id")))?,
            ),
        }
    }
    // The proposal and the sessions it would move, read without
    // `Sessions::open` (a store reader).
    match store.as_ref().map(|st| strata_deps::get_proposal(st, pid)) {
        Some(Ok(p)) => show::proposal("approve proposal", &p),
        Some(Err(e)) => eprintln!("(cannot read proposal {n}: {})", e.message),
        None => eprintln!("(cannot read the store to show proposal {n})"),
    }
    match store
        .as_ref()
        .and_then(|st| planned_moves(&config, st, pid, &only))
    {
        Some(preview) => {
            eprintln!("sessions of {} this approval moves:", preview.repo);
            for s in &preview.moves {
                eprintln!("  {s}");
            }
            if preview.moves.is_empty() {
                eprintln!("  (none)");
            }
            if !preview.blocked.is_empty() {
                eprintln!("sessions this approval cannot move:");
                for (s, code) in &preview.blocked {
                    eprintln!("  {s}  {code}");
                }
                if preview.moves.is_empty() {
                    eprintln!("approving will leave proposal {n} Pending");
                }
            }
        }
        None => eprintln!("(the sessions to move could not be planned here; the daemon decides)"),
    }
    drop(store);
    let params = json!({
        "proposal": n,
        "sessions": if only.is_empty() { Value::Null } else { json!(only.iter().map(|s| s.as_str()).collect::<Vec<_>>()) },
    });
    match crate::cwd_guard::deps_call(ctx, "deps_approve", params, cwd) {
        Ok(data) => {
            let results = data.get("results").cloned().unwrap_or_else(|| json!([]));
            if let Some(arr) = results.as_array() {
                for r in arr {
                    if blocking_skip(r) {
                        let session = r.get("session").and_then(Value::as_str).unwrap_or("?");
                        let code = r
                            .get("code")
                            .and_then(Value::as_str)
                            .or_else(|| r.pointer("/detail/kind").and_then(Value::as_str))
                            .unwrap_or("skipped");
                        eprintln!("session {session} skipped ({code})");
                    }
                }
            }
            let proposal = data.get("proposal").cloned();
            if let Some(kind) = proposal.as_ref().and_then(state_kind) {
                if kind == "Pending" {
                    eprintln!("proposal {n} is still Pending");
                } else {
                    eprintln!("proposal {n} is now {kind}");
                }
            }
            Ok(Envelope::ok(match proposal {
                Some(p) => json!({ "results": results, "proposal": p }),
                None => json!({ "results": results }),
            }))
        }
        Err(e) => {
            if e.code == Code::NoSuchProposal {
                let d = e.detail.clone().unwrap_or(Value::Null);
                eprintln!("proposal {n} can no longer be approved: {d}");
                if let Some(r) = d.get("replacement").filter(|r| r.is_object()) {
                    show::proposal_value("replacement proposal", r);
                }
                if let Some(by) = d.get("state").and_then(|s| s.get("by")) {
                    eprintln!(
                        "superseded by proposal {by}; approve it with `git-strata deps approve {by}` after reading it"
                    );
                }
            } else if e.code == Code::HeadMoved {
                let d = e.detail.clone().unwrap_or(Value::Null);
                eprintln!(
                    "main moved; the proposal's head is not main's tip: {}",
                    d.get("tip").unwrap_or(&Value::Null)
                );
            }
            Err(e)
        }
    }
}

// ---- assign ------------------------------------------------------------------

pub fn assign(ctx: &Ctx, file: &str, session: &str) -> Result<Envelope> {
    let path = RepoPath::try_from(file.to_string()).map_err(|e| {
        invalid(
            "path",
            format!("{file:?} is not a repo path: {}", e.message),
        )
    })?;
    let config = ctx.config()?;
    let store = ro::open_store(&config)?;
    let id = ro::select(&store, session)?;
    let records = store.publishes()?;
    let mentions = |o: &Option<Value>| {
        o.as_ref()
            .is_some_and(|v| v.to_string().contains(&format!("\"{}\"", path.as_str())))
    };
    let group = records
        .iter()
        .rev()
        .find(|r| mentions(&r.outcome))
        .or(records.last())
        .map(|r| r.group.id)
        .unwrap_or(0);
    drop(store);
    let data = ctx.call(
        "assign",
        json!({ "group": group, "path": path.as_str(), "session": id.as_str() }),
        Kind::Write,
    )?;
    Ok(Envelope::ok(data))
}

// ---- publish -------------------------------------------------------------------

/// One (session, repo) piece of the batch with its paths.
pub(crate) type Batch = BTreeMap<(SessionId, RepoName), Vec<RepoPath>>;

/// The repo of `path` in session `id` (cli.md D30): the workspace that has
/// it on disk or in its base. Every path error is the caller's input, so it
/// is reported before any gate: `InvalidInput` `from_repo_prefix` when PATH
/// starts with a repo name (`S:api/x` for `S:x`), `InvalidInput`
/// `from_path` when no workspace has it. When several workspaces have it,
/// the one repo whose checkpoints in the session changed it wins (cli.md
/// D31); with none or several such repos it is `AmbiguousMatch` `from_repo`
/// with the candidates and the `S:REPO:PATH` form in `detail.expected`. A
/// single-repo session takes any other path as its own (a new file the
/// daemon then reads).
fn which_repo(store: &Store, id: &SessionId, path: &RepoPath) -> Result<RepoName> {
    let rec = ro::record(store, id)?;
    let mut hits: Vec<RepoName> = rec
        .manifest
        .repos
        .iter()
        .filter(|(r, ws)| ws_has(store, r, ws, path))
        .map(|(r, _)| r.clone())
        .collect();
    match hits.len() {
        1 => return Ok(hits.remove(0)),
        0 => {}
        _ => {
            let changed: Vec<RepoName> = hits
                .iter()
                .filter(|r| checkpoints_changed(store, id, r, path))
                .cloned()
                .collect();
            if changed.len() == 1 {
                return Ok(changed.into_iter().next().expect("one repo"));
            }
            let expected: Vec<String> = hits.iter().map(|r| format!("{id}:{r}:{path}")).collect();
            return Err(StrataError::new(
                Code::AmbiguousMatch,
                format!(
                    "{path} is in several repos of {id} ({}){}; name the repo with --from SESSION:REPO:PATH, e.g. --from {}",
                    hits.iter().map(|r| r.as_str()).collect::<Vec<_>>().join(", "),
                    if changed.is_empty() { ", none of whose checkpoints changed it".to_string() } else { format!(", and the checkpoints of {} all changed it", changed.iter().map(|r| r.as_str()).collect::<Vec<_>>().join(", ")) },
                    expected[0]
                ),
            )
            .with_detail(json!({
                "reason": "from_repo",
                "session": id.as_str(),
                "path": path.as_str(),
                "candidates": hits.iter().map(|r| r.as_str()).collect::<Vec<_>>(),
                "changed_in": changed.iter().map(|r| r.as_str()).collect::<Vec<_>>(),
                "expected": expected,
            })));
        }
    }
    if let Some((first, rest)) = path.as_str().split_once('/')
        && let Ok(inner) = RepoPath::try_from(rest.to_string())
        && let Some((repo, _)) = rec
            .manifest
            .repos
            .iter()
            .find(|(r, ws)| r.as_str() == first && ws_has(store, r, ws, &inner))
    {
        let expected = format!("{id}:{rest}");
        return Err(StrataError::new(
            Code::InvalidInput,
            format!("--from {id}:{path}: PATH starts with the repo name {repo}; PATH is relative to the repo root, so write --from {expected}"),
        )
        .with_detail(json!({ "reason": "from_repo_prefix", "session": id.as_str(), "path": path.as_str(), "repo": repo.as_str(), "expected": expected })));
    }
    let repos: Vec<&str> = rec.manifest.repos.keys().map(|r| r.as_str()).collect();
    if repos.len() == 1 {
        return Ok(rec.manifest.repos.keys().next().cloned().expect("one repo"));
    }
    Err(from_path_error(id, path, &repos))
}

fn from_path_error(id: &SessionId, path: &RepoPath, repos: &[&str]) -> StrataError {
    StrataError::new(
        Code::InvalidInput,
        format!(
            "--from {id}:{path}: {path} is in no workspace of {id} (repos: {}); --from takes SESSION:PATH or SESSION:REPO:PATH, PATH relative to the repo root with no repo prefix, e.g. {id}:src/a.ts",
            repos.join(", ")
        ),
    )
    .with_detail(json!({ "reason": "from_path", "session": id.as_str(), "path": path.as_str(), "repos": repos, "expected": "SESSION:PATH or SESSION:REPO:PATH (PATH relative to the repo root, no repo prefix)" }))
}

/// Whether workspace `ws` of `repo` has `p` on disk or in its base.
fn ws_has(store: &Store, repo: &RepoName, ws: &strata_types::WorkspaceState, p: &RepoPath) -> bool {
    std::fs::symlink_metadata(ws.path.join(p.as_str())).is_ok()
        || store
            .manifest(repo, &ws.base.tree)
            .ok()
            .flatten()
            .is_some_and(|m| m.entries.contains_key(p))
}

/// Whether any checkpoint of `repo` in session `id` records `path` (or,
/// for a directory, a path under it) as changed. Read-only; an unreadable
/// checkpoint counts as not changing it.
fn checkpoints_changed(store: &Store, id: &SessionId, repo: &RepoName, path: &RepoPath) -> bool {
    let under = format!("{}/", path.as_str());
    let Ok(infos) = store.checkpoints(id, Some(repo)) else {
        return false;
    };
    infos.iter().any(|info| {
        store.checkpoint(id, info.id).is_ok_and(|c| {
            c.entries
                .iter()
                .any(|e| e.path == *path || e.path.as_str().starts_with(&under))
        })
    })
}

/// One `--from` entry: the session selector and the text after its first
/// ':' (`PATH` or `REPO:PATH`, told apart against the session).
pub(crate) struct FromEntry {
    session: String,
    rest: String,
}

/// `S:REPO:PATH` (cli.md D31): REPO is the text between the first and the
/// second ':' when it is one of the session's repos; otherwise everything
/// after the first ':' is PATH (`S:PATH`, which may itself contain ':').
/// So a PATH whose first segment is `<repo>:...` must be written
/// `S:<repo>:<repo>:...`.
fn split_repo<'a>(
    rec: &'a strata_store::SessionRecord,
    rest: &str,
) -> Option<(&'a RepoName, String)> {
    let (r, p) = rest.split_once(':')?;
    rec.manifest
        .repos
        .keys()
        .find(|k| k.as_str() == r)
        .map(|k| (k, p.to_string()))
}

/// The `--from` errors that are about a path (not the session selector):
/// reported as they are, before the TTY gate.
fn is_path_error(e: &StrataError) -> bool {
    let reason = e
        .detail
        .as_ref()
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str);
    matches!(reason, Some("from_path" | "from_repo_prefix" | "from_repo"))
}

pub(crate) fn parse_from(entries: &[String]) -> Result<Vec<FromEntry>> {
    entries
        .iter()
        .map(|e| {
            let (s, p) = e.split_once(':').ok_or_else(|| {
                invalid(
                    "from_syntax",
                    format!("{e:?} is not SESSION:PATH or SESSION:REPO:PATH"),
                )
            })?;
            if s.is_empty() {
                return Err(invalid("from_syntax", format!("{e:?} names no session")));
            }
            // Either p is a repo path, or it is REPO:PATH with both parts
            // well-formed; which one is decided against the session.
            let as_path = RepoPath::try_from(p.to_string());
            let qualified = p.split_once(':').is_some_and(|(r, q)| {
                strata_types::RepoName::try_from(r.to_string()).is_ok()
                    && RepoPath::try_from(q.to_string()).is_ok()
            });
            if let Err(x) = as_path
                && !qualified
            {
                return Err(invalid(
                    "from_syntax",
                    format!("{p:?} is not a repo path: {}", x.message),
                ));
            }
            Ok(FromEntry {
                session: s.to_string(),
                rest: p.to_string(),
            })
        })
        .collect()
}

pub(crate) fn build_batch(config: &Config, from: &[FromEntry]) -> Result<Batch> {
    let store = ro::open_store(config)?;
    let mut batch = Batch::new();
    for f in from {
        let id = ro::select(&store, &f.session)?;
        let rec = ro::record(&store, &id)?;
        let (repo, path) = if let Some((repo, p)) = split_repo(&rec, &f.rest) {
            let path = RepoPath::try_from(p.clone()).map_err(|x| {
                invalid(
                    "from_syntax",
                    format!("{p:?} is not a repo path: {}", x.message),
                )
            })?;
            let ws = &rec.manifest.repos[repo];
            if !ws_has(&store, repo, ws, &path) {
                return Err(StrataError::new(
                    Code::InvalidInput,
                    format!("--from {id}:{repo}:{path}: {path} is not in {repo}'s workspace of {id} (on disk or in its base)"),
                )
                .with_detail(json!({ "reason": "from_path", "session": id.as_str(), "path": path.as_str(), "repo": repo.as_str(), "repos": rec.manifest.repos.keys().map(|r| r.as_str()).collect::<Vec<_>>(), "expected": "SESSION:REPO:PATH (PATH relative to REPO's root)" })));
            }
            (repo.clone(), path)
        } else {
            let path = match RepoPath::try_from(f.rest.clone()) {
                Ok(p) => p,
                Err(_) => {
                    // Shaped like REPO:PATH but REPO is not in the session.
                    let repos: Vec<&str> = rec.manifest.repos.keys().map(|r| r.as_str()).collect();
                    let r = f.rest.split_once(':').map(|(r, _)| r).unwrap_or_default();
                    return Err(StrataError::new(
                        Code::InvalidInput,
                        format!("--from {id}:{}: {r} is not a repo of {id} (repos: {})", f.rest, repos.join(", ")),
                    )
                    .with_detail(json!({ "reason": "from_path", "session": id.as_str(), "path": f.rest, "repos": repos, "expected": "SESSION:PATH or SESSION:REPO:PATH" })));
                }
            };
            let repo = which_repo(&store, &id, &path)?;
            (repo, path)
        };
        let v = batch.entry((id, repo)).or_default();
        if !v.contains(&path) {
            v.push(path);
        }
    }
    Ok(batch)
}

/// §5.4: number the cwd session's changed paths (its newest checkpoints),
/// read numbers or paths from stdin up to an empty line. Needs a terminal.
pub(crate) fn interactive_batch(config: &Config) -> Result<Batch> {
    if !stdin_is_tty() {
        return Err(invalid(
            "no_batch",
            "give --from SESSION:PATH, or run in a terminal to choose",
        ));
    }
    let store = ro::open_store(config)?;
    let (id, _) = ro::session_or_cwd(&store, None)?;
    let mut items: Vec<(RepoName, RepoPath)> = Vec::new();
    let rec = ro::record(&store, &id)?;
    for repo in rec.manifest.repos.keys() {
        let infos = store.checkpoints(&id, Some(repo))?;
        if let Some(last) = infos.iter().max_by_key(|c| c.id) {
            let c = store.checkpoint(&id, last.id)?;
            for e in c.entries {
                items.push((repo.clone(), e.path));
            }
        }
    }
    items.sort();
    items.dedup();
    if items.is_empty() {
        return Err(invalid(
            "no_batch",
            format!("session {id} has no checkpointed changes to publish"),
        ));
    }
    eprintln!("changed paths of {id} (newest checkpoint per repo):");
    for (i, (r, p)) in items.iter().enumerate() {
        eprintln!("  {:>3}  {r}  {p}", i + 1);
    }
    eprintln!("numbers or paths, one per line; an empty line ends");
    let mut batch = Batch::new();
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let line = line.map_err(|e| invalid("stdin", format!("cannot read stdin: {e}")))?;
        let t = line.trim();
        if t.is_empty() {
            break;
        }
        let pick = match t.parse::<usize>() {
            Ok(n) if n >= 1 && n <= items.len() => vec![items[n - 1].clone()],
            Ok(_) => {
                return Err(invalid(
                    "pick",
                    format!("{t} is not one of the numbers shown"),
                ));
            }
            Err(_) => {
                let v: Vec<_> = items
                    .iter()
                    .filter(|(_, p)| p.as_str() == t)
                    .cloned()
                    .collect();
                if v.is_empty() {
                    return Err(invalid(
                        "pick",
                        format!("{t:?} is neither a number nor a listed path"),
                    ));
                }
                v
            }
        };
        for (r, p) in pick {
            let v = batch.entry((id.clone(), r)).or_default();
            if !v.contains(&p) {
                v.push(p);
            }
        }
    }
    if batch.is_empty() {
        return Err(invalid("no_batch", "nothing was chosen"));
    }
    Ok(batch)
}

/// `-m` and `--message-for` as the daemon takes them.
pub(crate) fn parse_messages(message: &[String], message_for: &[String]) -> Result<Messages> {
    let mut messages = Messages::default();
    if !message.is_empty() {
        messages.message = Some(message.join("\n\n"));
    }
    for item in message_for {
        let (repo, text) = item
            .split_once('=')
            .ok_or_else(|| invalid("message_repo", "--message-for needs REPO=TEXT"))?;
        let repo = RepoName::try_from(repo.to_string())?;
        messages
            .message_for
            .entry(repo)
            .and_modify(|m| {
                m.push_str("\n\n");
                m.push_str(text);
            })
            .or_insert_with(|| text.to_owned());
    }
    if let Some(m) = &messages.message {
        strata_publish::message::validate(m)?;
    }
    for m in messages.message_for.values() {
        strata_publish::message::validate(m)?;
    }
    Ok(messages)
}

/// A before-publish checkpoint of every workspace in `batch`, as the release
/// group the daemon takes.
pub(crate) fn checkpoint_batch(ctx: &Ctx, batch: &Batch) -> Result<ReleaseGroup> {
    let mut batches = Vec::new();
    for ((session, repo), paths) in batch {
        let reply = ctx.call(
            "checkpoint",
            json!({ "session": session, "repo": repo, "reason": { "kind": "BeforePublish" }, "paths": paths }),
            Kind::Write,
        )?;
        let id = reply["checkpoint"]["id"].as_u64().ok_or_else(|| {
            invalid(
                "rpc_failed",
                "the daemon's checkpoint reply has no checkpoint id",
            )
        })?;
        let checkpoint = CheckpointId::try_from(id)?;
        batches.push(strata_types::Batch {
            session: session.clone(),
            repo: repo.clone(),
            checkpoint,
            paths: paths.clone(),
        });
    }
    Ok(ReleaseGroup { id: 0, batches })
}

pub fn publish(
    ctx: &Ctx,
    from: &[String],
    assign_to: Option<&[String]>,
    message: &[String],
    message_for: &[String],
    dry_run: bool,
) -> Result<Envelope> {
    if let Some(a) = assign_to {
        if !from.is_empty() {
            return Err(invalid(
                "assign_with_from",
                "--assign is its own call; do not combine it with --from",
            ));
        }
        return assign(ctx, &a[0], &a[1]);
    }
    let messages = parse_messages(message, message_for)?;
    let has_message = messages.message.is_some() || !messages.message_for.is_empty();
    if has_message {
        strata_client::require_feature(&ctx.probe(None)?, "publish.message")?;
    }
    let add_messages = |params: &mut Value| {
        if has_message {
            params["message"] = json!(messages.message);
            params["message_for"] = json!(messages.message_for);
        }
    };
    let config = ctx.config()?;
    let pins = ctx.pins();
    let gate = |repos: &mut dyn Iterator<Item = &RepoName>| -> Result<Vec<RepoName>> {
        let front: Vec<RepoName> = repos
            .filter(|r| pins.pushes(Some(&config), r) && pins.needs_confirm(Some(&config), r))
            .cloned()
            .collect();
        if !front.is_empty() {
            require_tty_for("publish")?;
        }
        Ok(front)
    };
    let batch = if from.is_empty() {
        interactive_batch(&config)?
    } else {
        let parsed = parse_from(from)?;
        match build_batch(&config, &parsed) {
            Ok(b) => b,
            // D30: a bad PATH is the caller's input and is reported as it
            // is; a NotTty here would hide it (no connection either way). So
            // is a session that is gone: a full publish closes its session,
            // so a retry after a lost reply lands here.
            Err(e) if dry_run || is_path_error(&e) || e.code == Code::NoSuchSession => {
                return Err(e);
            }
            Err(e) => {
                // The session is unreadable, so the batch's repos are
                // unknown: gate on every configured repo before reporting.
                gate(&mut config.repos.keys())?;
                return Err(e);
            }
        }
    };
    let repos: Vec<RepoName> = {
        let mut v: Vec<RepoName> = batch.keys().map(|(_, r)| r.clone()).collect();
        v.dedup();
        v
    };
    // Review-2 N2: the TTY gate and the confirmations cover only the repos
    // this publish will still commit. Every batch gets before-publish
    // checkpoints and a read-only `publish_plan` first, so a re-run whose
    // guarded repos already landed is not refused on a non-TTY. Before the
    // gate nothing but those is sent: no
    // `publish`, no prompt, no credential. A failure of either step on a
    // non-TTY is the gate's `NotTty` (as before), with the failure attached,
    // except retryable Busy and baseline refusals, which keep their own code.
    let guarded: Vec<RepoName> = repos
        .iter()
        .filter(|r| pins.pushes(Some(&config), r) && pins.needs_confirm(Some(&config), r))
        .cloned()
        .collect();
    let tty_refused = |e: StrataError| -> StrataError {
        if e.code == Code::Busy {
            return e;
        }
        if e.detail
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            .is_some_and(|r| {
                matches!(
                    r,
                    "base_not_on_main"
                        | "base_diverged_from_main"
                        | "base_behind_main"
                        | "baseline_moved"
                )
            })
        {
            return e;
        }
        match require_tty_for("publish") {
            Err(mut t) => {
                if let Some(d) = t.detail.as_mut().and_then(Value::as_object_mut) {
                    d.insert(
                        "plan_error".into(),
                        json!({ "code": e.code, "message": e.message, "detail": e.detail }),
                    );
                }
                t
            }
            Ok(()) => e,
        }
    };
    let plan_error = |e| {
        if dry_run || guarded.is_empty() {
            e
        } else {
            tty_refused(e)
        }
    };
    // Before-publish checkpoints, then the plan, the gate, the publish.
    let group = checkpoint_batch(ctx, &batch).map_err(plan_error)?;
    messages.validate(&group)?;
    let mut plan_params = json!({ "group": group });
    add_messages(&mut plan_params);
    let preview = ctx
        .call("publish_plan", plan_params, Kind::Read)
        .map_err(plan_error)?;
    let remaining: Vec<RepoName> =
        serde::Deserialize::deserialize(&preview["repos"]).map_err(|_| {
            plan_error(invalid(
                "rpc_failed",
                "the daemon's publish_plan reply has invalid or missing repos",
            ))
        })?;
    if dry_run {
        return Ok(Envelope::ok(preview));
    }
    let front = gate(&mut guarded.iter().filter(|r| remaining.contains(r)))?;
    let mut shown = serde_json::Map::new();
    for r in &front {
        if let Some(rc) = config.repos.get(r) {
            if let Some(subject) = preview["subjects"][r.as_str()]["subject"].as_str() {
                eprintln!("commit ({r}): {subject}");
            }
            let top = show::push_plan(r, rc, "publish will ask to confirm");
            shown.insert(r.as_str().to_string(), json!(top));
        }
    }
    // Review-3 T1: the guarded repos this gate covered; the daemon refuses
    // (before any prompt) a guarded repo outside it.
    let plan: Vec<&str> = front.iter().map(|r| r.as_str()).collect();
    let mut params = json!({ "group": group, "shown": shown, "plan": plan });
    add_messages(&mut params);
    publish_reply(&config, ctx.call("publish", params, Kind::Write))
}

/// The envelope of a publish, from the daemon's reply or refusal.
pub(crate) fn publish_reply(config: &Config, reply: Result<Value>) -> Result<Envelope> {
    match reply {
        Ok(data) => {
            let published = data
                .get("published")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let already = data
                .get("already_published")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut envelope = publish_envelope(config, &published, &already, None);
            carry_enrichment(&mut envelope, &data);
            Ok(envelope)
        }
        Err(e) => {
            // Review H4: what landed before the stop (in this call or an
            // earlier one) is reported in `data`; the error names the repo.
            let list = |k: &str| {
                e.detail
                    .as_ref()
                    .and_then(|d| d.get(k))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
            };
            // Review M4: the failing repo's commit (and what is known of
            // its push) when the error came after its commit was written.
            let (mut before, already) = (list("published_before"), list("already_published"));
            if let Some(l) = e
                .detail
                .as_ref()
                .and_then(|d| d.get("landed"))
                .filter(|l| l.is_object())
            {
                before.push(l.clone());
            }
            if before.is_empty() && already.is_empty() {
                // deps-drift §2.5: a failure before any commit (a check, a
                // refused gate) still says what the checks used.
                for m in failure_warning_lines(&e) {
                    eprintln!("warning: {m}");
                }
                return Err(e);
            }
            // A definite remote refusal after the commit is `PushRefused`
            // (cli.md §5), not the publish layer's `Unknown`.
            let refused = bare_refusal(&e);
            Ok(publish_envelope(
                config,
                &before,
                &already,
                (!refused).then_some(e),
            ))
        }
    }
}

/// Preserve enrichment through the CLI's rebuilt publish envelope, even
/// when its existing push-outcome rules turn a daemon ok into an error.
fn carry_enrichment(envelope: &mut Envelope, daemon: &Value) {
    for key in ["upstream", "closed", "auto_close"] {
        if let Some(v) = daemon.get(key) {
            envelope.data[key] = v.clone();
        }
    }
}

/// The publish layer's `Unknown` for a definite remote refusal after the
/// commit, which the envelope reports as `PushRefused`. Review-3 T2: a
/// recording failure (`reason` = `row_moved` / `row_not_closed`) that wraps
/// a refusal is not one; it stays the error.
fn bare_refusal(e: &StrataError) -> bool {
    e.code == Code::Unknown
        && e.detail.as_ref().is_some_and(|d| {
            d.get("kind").and_then(Value::as_str) == Some("PushRefused")
                && d.get("reason").is_none()
        })
}

/// `detail.reason` of a commit that was taken off the chain.
const COMMIT_DROPPED: &str = "commit_dropped";

/// The `PushRefused` of a repo an earlier publish landed (`entry` of
/// `already_published`, or of a plan's `landed`) and whose push was refused, or
/// was never sent (`push_not_sent`: the run of a plan died before it). Its row
/// stays `Done`, so a re-run cannot clear it and `detail.fix` names what can.
/// The daemon has already refreshed the entry: a `Refused` or `Interrupted` here
/// is a commit still unpushed. One that was taken off the chain
/// (`commit_dropped`) cannot be pushed any more, and the entry's `fix` plans the
/// change again.
pub(crate) fn unpushed(entry: &Value) -> Option<StrataError> {
    let repo = entry["repo"].as_str().unwrap_or_default();
    let mut detail = json!({ "repo": repo, "fix": format!("git-strata push {repo}") });
    let push = &entry["push"];
    let message = if entry["stopped"] == DROPPED {
        detail["reason"] = json!(COMMIT_DROPPED);
        detail["commit"] = entry["commit"].clone();
        detail["fix"] = entry["fix"].clone();
        format!(
            "the commit of {repo} was taken off the chain before origin had it: there is nothing to push"
        )
    } else if push["kind"] == "Refused" {
        push["message"].as_str().unwrap_or("refused").to_owned()
    } else if entry["stopped"] == INTERRUPTED {
        detail["reason"] = json!("push_not_sent");
        detail["commit"] = entry["commit"].clone();
        format!("the run that committed {repo} died before its push: nothing was sent")
    } else {
        return None;
    };
    Some(StrataError::new(Code::PushRefused, message).with_detail(detail))
}

/// `{commits, checks_ran, waiting, pushes, already_published}`; `ok` only
/// if every push outcome is `Pushed`. `already_published` (review H4): the
/// repos of this group that an earlier publish already landed, not
/// committed again (`[{repo, publish, commit, push}]`).
fn publish_envelope(
    config: &Config,
    published: &[Value],
    already: &[Value],
    failed: Option<StrataError>,
) -> Envelope {
    let mut commits = serde_json::Map::new();
    let mut checks = 0u64;
    let mut pushes = Vec::new();
    let mut bad: Option<StrataError> = None;
    let mut touched = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    for p in published {
        let repo = p
            .get("repo")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if let Some(c) = p.get("commit") {
            commits.insert(repo.clone(), c.clone());
        }
        checks += p.get("checks_ran").and_then(Value::as_u64).unwrap_or(0);
        for w in p
            .get("warnings")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            lines.push(match deps_warning_line(w) {
                Some(m) => format!("warning: {m}"),
                None => format!("warning ({repo}): {w}"),
            });
        }
        touched.push(repo.clone());
        if let Some(o) = p.get("push").filter(|o| !o.is_null()) {
            pushes.push(json!({ "repo": repo, "outcome": o }));
            if bad.is_none() {
                match o.get("kind").and_then(Value::as_str) {
                    Some("Pushed") => {}
                    Some("Refused") => {
                        bad = Some(
                            StrataError::new(
                                Code::PushRefused,
                                o.get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("refused")
                                    .to_string(),
                            )
                            .with_detail(json!({ "repo": repo })),
                        )
                    }
                    _ => {
                        bad = Some(
                            StrataError::new(
                                Code::Unknown,
                                format!(
                                    "whether the push of {repo} landed is unknown; the chain stays"
                                ),
                            )
                            .with_detail(json!({ "reason": "push_unknown", "repo": repo })),
                        )
                    }
                }
            }
        }
    }
    // deps-drift §2.5: a failure after staging still says what the checks
    // used. The daemon also copies the failing repo's `deps_warning` into
    // its `landed.warnings`, so each line is printed once.
    lines.extend(
        failed
            .as_ref()
            .map(failure_warning_lines)
            .unwrap_or_default()
            .into_iter()
            .map(|m| format!("warning: {m}")),
    );
    for l in dedup(lines) {
        eprintln!("{l}");
    }
    let waiting = waiting_proposals(config, &touched);
    let mut data = json!({ "commits": commits, "checks_ran": checks, "waiting": waiting, "pushes": pushes, "already_published": already });
    let sources: BTreeMap<_, _> = published
        .iter()
        .chain(already)
        .filter_map(|p| Some((p.get("repo")?.as_str()?, p.get("message_source")?.as_str()?)))
        .collect();
    if !sources.is_empty() {
        data["message_source"] = json!(sources);
    }
    // A dropped commit is named from now on, whatever anybody does. One that can
    // still be pushed must not go unsaid for it.
    let dropped = |e: &StrataError| {
        let detail = e.detail.as_ref();
        detail.is_some_and(|d| d["reason"] == COMMIT_DROPPED)
    };
    let unpushed = already.iter().filter_map(unpushed).min_by_key(dropped);
    match failed.or(bad).or(unpushed) {
        Some(e) => Envelope::err_with(e, data),
        None => Envelope::ok(data),
    }
}

/// deps-drift §2.5: the deps lines a publish error carries: the staged
/// `deps_warning` and a `deps_inputs_left` snapshot report.
fn failure_warning_lines(e: &StrataError) -> Vec<String> {
    let Some(d) = e.detail.as_ref() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(m) = d.get("deps_warning").and_then(deps_warning_line) {
        out.push(m.to_string());
    }
    if let Some(m) = d
        .get("deps_inputs_left")
        .and_then(|l| l.get("message"))
        .and_then(Value::as_str)
    {
        out.push(m.to_string());
    }
    out
}

/// `lines` in order, each once.
fn dedup(lines: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for l in lines {
        if !out.contains(&l) {
            out.push(l);
        }
    }
    out
}

/// deps-drift §2.5: the one-line text of a deps warning (its
/// `detail.message`), `None` for other kinds. Each message starts with its
/// repo's name, so `dedup` only merges the same warning of the same repo.
fn deps_warning_line(w: &Value) -> Option<&str> {
    match w.get("kind").and_then(Value::as_str)? {
        "DepsSubstituted" | "DepsReinstalled" | "DepsInputsLeft" => {
            w.get("detail")?.get("message")?.as_str()
        }
        _ => None,
    }
}

fn waiting_proposals(config: &Config, repos: &[String]) -> Vec<Value> {
    let Ok(store) = ro::open_store(config) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for r in repos {
        let Ok(name) = RepoName::try_from(r.clone()) else {
            continue;
        };
        if let Ok(ps) = strata_deps::open_proposals(&store, Some(&name)) {
            out.extend(
                ps.into_iter()
                    .filter(|p| p.state == strata_deps::ProposalState::AwaitingPublish)
                    .map(|p| json!(p)),
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        Config {
            paths: strata_types::Paths {
                root: std::path::PathBuf::from("/unused"),
            },
            repos: Default::default(),
            status: Default::default(),
            dev_ports: Default::default(),
            publish: Default::default(),
            webhooks: BTreeMap::new(),
            store: Default::default(),
        }
    }

    #[test]
    fn cli_publish_reply_carries_upstream() {
        let config = config();
        let upstream = json!({ "s-abcdefgh": { "clean": false, "repos": {} } });
        for kind in ["Pushed", "Refused", "Unknown"] {
            let published =
                [json!({"repo":"tool","commit":"abc","checks_ran":1,"push":{"kind":kind}})];
            let mut envelope = publish_envelope(&config, &published, &[], None);
            let (ok, error) = (envelope.ok, serde_json::to_value(&envelope.error).unwrap());
            carry_enrichment(&mut envelope, &json!({"upstream":upstream}));
            assert_eq!(envelope.data["upstream"], upstream);
            assert_eq!(envelope.ok, ok);
            assert_eq!(serde_json::to_value(&envelope.error).unwrap(), error);
        }
    }

    /// Whether its push was refused or never sent, a dropped commit has no way to
    /// origin. It is in every answer from now on, so another one that can still be
    /// pushed goes first.
    #[test]
    fn a_dropped_commit_is_not_pushed_and_hides_no_other() {
        let refused = json!({ "kind": "Refused", "message": "denied" });
        let other = json!({ "repo": "web", "commit": "def", "push": refused });
        for push in [refused.clone(), Value::Null] {
            let dropped = json!({
                "repo": "tool", "commit": "abc", "push": push, "stopped": "Dropped", "fix": "again",
            });
            let answer = |already: &[Value]| {
                let envelope = publish_envelope(&config(), &[], already, None);
                let e = envelope.error.expect("an error");
                assert_eq!(e.code, Code::PushRefused);
                e.detail.expect("a detail")
            };
            let detail = json!({
                "repo": "tool", "commit": "abc", "reason": "commit_dropped", "fix": "again",
            });
            assert_eq!(answer(std::slice::from_ref(&dropped)), detail, "{push}");
            let first = json!({ "repo": "web", "fix": "git-strata push web" });
            assert_eq!(answer(&[dropped, other.clone()]), first, "{push}");
        }
    }

    fn unknown(d: Value) -> StrataError {
        StrataError::new(Code::Unknown, "x").with_detail(d)
    }

    /// Review-3 T2: the CLI turns only the bare refusal into `PushRefused`;
    /// a recording failure around one keeps its own error.
    #[test]
    fn only_a_bare_refusal_becomes_push_refused() {
        let push = serde_json::json!({ "kind": "Refused", "message": "denied" });
        assert!(bare_refusal(&unknown(
            serde_json::json!({ "kind": "PushRefused", "message": "denied", "push": push })
        )));
        for reason in ["row_moved", "row_not_closed"] {
            let wrapped = serde_json::json!({
                "reason": reason, "kind": "PushRefused", "push": push,
                "cause": { "code": "Unknown", "detail": { "kind": "PushRefused" } },
            });
            assert!(!bare_refusal(&unknown(wrapped)), "{reason}");
        }
        assert!(!bare_refusal(&unknown(
            serde_json::json!({ "reason": "push_unknown", "kind": "Unknown" })
        )));
        assert!(!bare_refusal(&StrataError::new(Code::PushRefused, "x")));
    }

    /// deps-drift §2.5: the deps lines of a failure, read from
    /// `deps_warning` and `deps_inputs_left`; other kinds are not lines.
    #[test]
    fn failure_warning_lines_read_both_deps_keys() {
        let w = json!({ "kind": "DepsSubstituted", "detail": { "message": "used X" } });
        let e = unknown(json!({ "deps_warning": w, "deps_inputs_left": { "message": "left /s" } }));
        assert_eq!(
            failure_warning_lines(&e),
            vec!["used X".to_string(), "left /s".to_string()]
        );
        let other = unknown(
            json!({ "deps_warning": { "kind": "ObserveFailed", "detail": { "message": "m" } } }),
        );
        assert!(failure_warning_lines(&other).is_empty());
        assert!(failure_warning_lines(&StrataError::new(Code::Unknown, "x")).is_empty());
    }

    /// The failing repo's `deps_warning` is also in its `landed.warnings`:
    /// printed once, order kept.
    #[test]
    fn dedup_keeps_the_first_of_each_line() {
        let l = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(dedup(l(&["a", "b", "a", "c", "b"])), l(&["a", "b", "c"]));
        assert!(dedup(Vec::new()).is_empty());
    }
}
