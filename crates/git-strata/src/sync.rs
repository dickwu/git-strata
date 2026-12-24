//! Main-sync CLI and the optional, bounded Claude Code Stop hook.
use std::io::{Read, Write};
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};
use strata_session::cwd::sync_command;
use strata_types::{Code, RepoName, RepoPath, RepoUpstream, StrataError, Upstream, UpstreamAuto};

use crate::Result;
use crate::args::SyncArgs;
use crate::ctx::Ctx;
use crate::envelope::Envelope;
use crate::rpc::Kind;

pub const HOOK_BUDGET: Duration = Duration::from_secs(5);

pub(crate) struct Deadline(mpsc::Sender<()>);
impl Deadline {
    pub(crate) fn start(start: Instant) -> Option<Self> {
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("stop-hook-deadline".into())
            .spawn(move || {
                if matches!(
                    rx.recv_timeout(HOOK_BUDGET.saturating_sub(start.elapsed())),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    std::process::exit(0);
                }
            })
            .ok()?;
        Some(Self(tx))
    }
}
impl Drop for Deadline {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

fn params(args: &SyncArgs, cwd: &Path) -> Value {
    json!({ "session": args.session, "cwd": cwd, "repos": args.repos, "check": args.check,
        "fetch": !args.no_fetch, "resolved": args.resolved, "keep": args.keep,
        "target": args.target, "generation": args.generation, "accept_diverged": args.accept_diverged,
        "hook": args.hook })
}

pub fn old_daemon(mut e: StrataError) -> StrataError {
    if e.code == Code::InvalidInput
        && e.detail.as_ref().and_then(|d| d["reason"].as_str()) == Some("unknown_method")
    {
        e.code = Code::Unsupported;
        e.message = "this daemon does not support sync; ask the human to update the daemon".into();
        e.detail = Some(json!({ "reason": "daemon_too_old", "method": "sync" }));
    }
    e
}

pub fn run(ctx: &Ctx, args: &SyncArgs) -> Result<Envelope> {
    let cwd = std::env::current_dir()
        .map_err(|e| StrataError::new(Code::NoSuchPath, format!("cannot read cwd: {e}")))?;
    let kind = if args.check { Kind::Read } else { Kind::Write };
    let mut request = params(args, &cwd);
    if !args.check {
        crate::cwd_guard::add(&mut request, &args.cwd);
    }
    let deadline = crate::wait::deadline(&ctx.wait, 600)?;
    let data = crate::wait::with_progress(
        ctx,
        "sync",
        args.session.clone(),
        &ctx.wait,
        &deadline,
        || {
            let mut op = ctx.begin_call("sync", kind, Some(&deadline))?;
            match op.send(&request) {
                Err(crate::rpc::CallError::Failed(e))
                    if !args.check && crate::cwd_guard::rejected(&e) =>
                {
                    crate::cwd_guard::local_sync(ctx, &request, &args.cwd, &cwd)
                        .map_err(crate::rpc::CallError::Failed)?;
                    crate::cwd_guard::strip(&mut request);
                    op.send(&request)
                }
                other => other,
            }
        },
    )
    .map_err(|e| old_daemon(e.into_error()))?;
    Ok(Envelope::ok(data))
}

#[derive(Deserialize)]
struct StopInput {
    cwd: std::path::PathBuf,
    #[serde(default)]
    stop_hook_active: bool,
}

pub(crate) fn hook(args: &SyncArgs, started: Instant) -> i32 {
    let read = || -> Option<Value> {
        let mut input = Vec::new();
        std::io::stdin()
            .take(1024 * 1024)
            .read_to_end(&mut input)
            .ok()?;
        let input: StopInput = serde_json::from_slice(&input).ok()?;
        if input.stop_hook_active {
            return None;
        }
        let ctx = Ctx::with_wait(crate::args::WaitArgs {
            timeout: Some(HOOK_BUDGET.as_secs_f64()),
            ..Default::default()
        })
        .ok()?;
        let budget = HOOK_BUDGET
            .checked_sub(started.elapsed())
            .filter(|b| !b.is_zero())?;
        let mut request = params(args, &input.cwd);
        // Hook ownership is determined from its input cwd, never a stale
        // caller's --session flag; checks never perform a fetch.
        request["session"] = Value::Null;
        request["fetch"] = json!(false);
        let data = ctx.call_within("sync", request, Kind::Read, budget).ok()?;
        let upstream: Upstream = serde_json::from_value(data.get("upstream")?.clone()).ok()?;
        if started.elapsed() >= HOOK_BUDGET {
            return None;
        }
        for warning in data["base_warnings"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            eprintln!("note: {warning}");
        }
        // An older daemon's reply has no `mark`, and gets the old words.
        let done = data["mark"]["state"].as_str() == Some("done");
        block_reason(&upstream, done).map(|reason| {
            let reason = reason.replace(
                "<session-id>",
                data["session"].as_str().unwrap_or("<session-id>"),
            );
            json!({ "decision": "block", "reason": reason })
        })
    };
    if let Some(block) = read() {
        let _ = writeln!(std::io::stdout().lock(), "{block}");
    }
    0
}

fn retained_reason(repo: &RepoName, u: &RepoUpstream, done: bool) -> String {
    let paths = u
        .conflicts
        .iter()
        .map(
            |p| match u.retained_generated.iter().find(|r| r.path == *p) {
                Some(r) => format!(
                    "{} (rm.regenerable {}, kept at {})",
                    p.as_str(),
                    r.pattern,
                    r.target
                ),
                None => p.as_str().to_owned(),
            },
        )
        .collect::<Vec<_>>()
        .join(", ");
    let review = if !u.retained_generated.is_empty() {
        if u.retained_generated.len() == u.conflicts.len() {
            "Regenerate the files against the new base with all inputs present and verify the output"
        } else {
            "Regenerate the files marked rm.regenerable against the new base and verify the output. Review and merge the other kept files"
        }
    } else {
        match u.conflicts_regenerable {
            Some(true) => "Regenerate the kept files against the new base and verify the output",
            Some(false) => "Review the kept files and merge any missing changes",
            None => "Review the kept files, regenerate any generated files and verify the result",
        }
    };
    let command = u
        .fix
        .as_deref()
        .filter(|fix| fix.contains(" --resolved"))
        .map(str::to_owned)
        .unwrap_or_else(|| sync_command("<session-id>", repo, &u.conflicts));
    let resume = if done {
        " Mark this session active before editing."
    } else {
        ""
    };
    format!(
        "{repo} kept the session version of {paths}. The current base is {}.{resume} {review}, then acknowledge with `{command}`. For paths in a saved sync report, use that report's --target HEAD --generation N.",
        u.base_head
    )
}

fn edit_paths(paths: &[RepoPath], count: Option<u64>) -> String {
    let mut files = paths
        .iter()
        .map(RepoPath::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if let Some(n) = count
        .and_then(|n| n.checked_sub(paths.len() as u64))
        .filter(|n| *n > 0)
    {
        files.push_str(&format!(" (+{n} more)"));
    }
    files
}

fn edit_notice(repo: &RepoName, u: &RepoUpstream) -> Option<String> {
    if u.overlap_escalation_new != Some(true) || !u.following || u.shared_paths.is_empty() {
        return None;
    }
    let target = &u.main.as_ref()?.head;
    let shared = edit_paths(&u.shared_paths, u.shared_count);
    let warning = if u.overlap_paths.is_empty() {
        "Review the incoming changes before continuing.".into()
    } else {
        let files = edit_paths(&u.overlap_paths, u.overlap_count);
        format!("Overlapping edits in {files}. Plan to merge both changes.")
    };
    Some(format!(
        "Main at {target} also changed {shared} in {repo}. {warning}"
    ))
}

/// Whether a sync is the way on for this repo. The daemon offers one to a
/// session that is held by its forks when its own publish cannot move it.
fn syncs(u: &RepoUpstream) -> bool {
    u.following || u.fix.is_some()
}

fn blocked_reason(repo: &RepoName, u: &RepoUpstream, auto: &UpstreamAuto, done: bool) -> String {
    let target = auto
        .target
        .as_ref()
        .or(u.main.as_ref())
        .map(|t| format!(" at {}", t.head))
        .unwrap_or_default();
    let paths = auto
        .detail
        .as_ref()
        .and_then(|d| d["paths"].as_array())
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    let mut files = paths.join(", ");
    if let Some(count) = auto.detail.as_ref().and_then(|d| d["count"].as_u64())
        && count > paths.len() as u64
    {
        files.push_str(&format!(" (+{} more)", count - paths.len() as u64));
    }
    let behind = u
        .behind
        .filter(|&n| !u.unchecked && n > 0)
        .map(|n| {
            let cap = if u.capped { "+" } else { "" };
            let unit = if n == 1 && !u.capped {
                "commit"
            } else {
                "commits"
            };
            format!(" · {n}{cap} {unit} behind")
        })
        .unwrap_or_default();
    let action = if syncs(u) {
        let command = sync_command("<session-id>", repo, &[]);
        let resume = if done {
            " Mark this session active before editing."
        } else {
            ""
        };
        format!(
            "Run `{command}` for the conflict report.{resume} Merge the changes and rerun that command with --resolved PATH for each reported path and the report's --target HEAD --generation N."
        )
    } else {
        "Review the rebase plan for this non-following repo.".into()
    };
    let unit = if auto.attempts == 1 {
        "attempt"
    } else {
        "attempts"
    };
    let affected = if files.is_empty() {
        "Conflict paths unavailable".to_owned()
    } else {
        format!("Conflicting paths include {files}")
    };
    format!(
        "Auto-sync blocked in {repo}{target}{behind}. {affected}. Pending since {} ({} {unit}). {action}",
        auto.since, auto.attempts
    )
}

/// `done`: the session is marked done, so the sentences for a following repo
/// stop at the sync. An agent that cds back is a cwd holder, and its later `rm`
/// refuses `OpenFiles`.
pub fn block_reason(upstream: &Upstream, done: bool) -> Option<String> {
    let mut reasons = Vec::new();
    for (repo, u) in &upstream.repos {
        if !u.conflicts.is_empty() && u.conflicts_escalation_new.unwrap_or(u.following) {
            reasons.push(retained_reason(repo, u, done));
        }
        let preview = edit_notice(repo, u);
        if let Some(auto) = &u.auto
            && auto.reason.as_deref() == Some("conflicts")
        {
            // Older daemons do not latch conflicts. Preserve their hand-back
            // without turning a consumed latch into an ordinary behind warning.
            let legacy = u.conflicts_escalation_new.is_none() && auto.escalated_at.is_none();
            if auto.state == "deferred" && (auto.escalation_new || (legacy && u.following)) {
                let mut reason = blocked_reason(repo, u, auto, done);
                if let Some(notice) = preview {
                    reason.push(' ');
                    reason.push_str(&notice);
                }
                reasons.push(reason);
            } else if let Some(notice) = preview {
                reasons.push(notice);
            }
            continue;
        }
        if let Some(mut notice) = preview {
            if done {
                notice.push_str(" Mark this session active before editing.");
            }
            if u.conflicts.is_empty() && !u.auto.as_ref().is_some_and(|a| a.escalation_new) {
                let command = sync_command("<session-id>", repo, &[]);
                notice.push_str(&format!(" When ready, run `{command}`."));
            }
            reasons.push(notice);
        }
        if let Some(auto) = &u.auto
            && auto.escalation_new
            && auto.state == "deferred"
        {
            let cause = strata_session::rebase_cause(
                auto.reason.as_deref().unwrap_or("busy"),
                auto.detail.as_ref(),
            );
            let action = if !u.conflicts.is_empty() {
                "ask the user to release the named holders or pause writes before reviewing the kept files".into()
            } else if syncs(u) {
                format!(
                    "ask the user to release the named holders or wait for a stopping point, then run `{}`{}",
                    u.fix
                        .as_deref()
                        .unwrap_or("cd ~ && git-strata sync --session <session-id>"),
                    if done {
                        ""
                    } else {
                        " and cd back into the workspace"
                    }
                )
            } else {
                "ask the user to release the named holders or pause writes, then review the dependency/rebase plan for this non-following repo".into()
            };
            reasons.push(format!(
                "auto-rebase of {repo} has been deferred {} times since {}: {cause}; {action}.",
                auto.attempts, auto.since
            ));
            continue;
        }
        let behind = if u.unchecked {
            0
        } else {
            u.behind.unwrap_or(0)
        };
        // It is finished, and stays where it is until somebody goes on with it.
        let follows_main = u.auto.as_ref().is_some_and(|auto| auto.source == "main");
        if !u.following
            || (done && follows_main)
            || (behind == 0 && u.deps.is_none())
            || u.overlap_escalation_new.is_some()
            || !u.conflicts.is_empty()
            || !u.unpublished.unwrap_or(true)
        {
            continue;
        }
        let summary = u
            .deps
            .as_ref()
            .and_then(|d| d.summary.as_deref())
            .filter(|s| !s.is_empty());
        let prefix = if behind > 0 {
            let count = if u.capped {
                format!("at least {behind}")
            } else {
                behind.to_string()
            };
            let deps = summary.map(|s| format!(" (deps: {s})")).unwrap_or_default();
            format!("main moved {count} commits since your base in {repo}{deps}. Run")
        } else {
            let deps = summary.map(|s| format!(" ({s})")).unwrap_or_default();
            format!("main's dependencies changed in {repo}{deps}; run")
        };
        let then = if done {
            "; if it returns conflicts, resolve them as it says. This session is marked done: stay out of the workspace, because a shell inside it holds the session open, and run `mark active` first if you mean to keep working."
        } else {
            ", cd back to the workspace, resolve any conflicts it returns (merge upstream's change, then `cd ~ && git-strata sync --session <session-id> --resolved PATH --target … --generation …`), cd back, re-run checks, then publish."
        };
        reasons.push(format!(
            "{prefix} `cd ~ && git-strata sync --session <session-id>`{then}"
        ));
    }
    (!reasons.is_empty()).then(|| reasons.join("\n"))
}
