//! The `merge` RPC (daemon.md, "Merging a fork"). `strata-session` merges;
//! this file keeps both sessions still meanwhile, lends their Trackers, and
//! shapes the reply.

use serde_json::{Map, Value, json};
use strata_overlay::ConflictHunk;
use strata_session::cwd::{MoveCwd, caller_in, refuse_caller_in, with_move_cwd};
use strata_session::{MergeAsk, MergeReport, MergeTrackers, RepoMerge};
use strata_store::Lifecycle;
use strata_types::{Code, RepoName, SessionManifest, StrataError};

use crate::du::HOLD_WAIT;
use crate::handlers::{Trackers, json_of, writing};
use crate::resolve::with_queues_guarded;
use crate::rpc::MergeParams;
use crate::snapshot::{left_out, named};
use crate::startup::Daemon;
use crate::{Result, SNAPSHOT_KEEP};

/// How many rows of a list a reply has.
const LISTED: usize = 200;
/// How much text of the regions in conflict a reply has, over all repos.
const REGIONS_BYTES: usize = 256 * 1024;

pub(crate) fn merge(d: &Daemon<'_>, trackers: &Trackers<'_>, p: &MergeParams) -> Result<Value> {
    refuse_caller(d, p)?;
    let ask = MergeAsk {
        from: p.from.clone(),
        into: p.into.clone(),
        dry_run: p.dry_run,
        keep: SNAPSHOT_KEEP,
    };
    let policy = MoveCwd {
        allow_cwd: p.allow_cwd,
        allow_cwd_holders: p.allow_cwd_holders,
        caller_pids: p.caller_pids.clone(),
        daemon_pid: Some(std::process::id() as i32),
    };
    let both = [p.from.clone(), p.into.clone()];
    let report = with_queues_guarded(d.core, &d.sessions, &p.into, &both, || {
        // A disk usage scan keeps directories of the workspace open.
        let _hold = (!p.dry_run)
            .then(|| {
                writing();
                d.du.hold_sessions(&[p.into.as_str()], HOLD_WAIT)
            })
            .transpose()?;
        // Read before, so that no later error can hide what the merge did.
        let sides = active(d, p)?;
        let merged = with_move_cwd(policy, || {
            lending(trackers, sides.as_ref(), |lent| {
                d.sessions.merge_fork(&ask, lent)
            })
        });
        // A Tracker knows the workspace it was made for, not the one that is in
        // its place now. After an error either may be there.
        let replaced = |repo: &RepoName| match &merged {
            Ok(done) => done.replaced(repo),
            Err(_) => !p.dry_run,
        };
        let repos = sides.iter().flat_map(|(_, parent)| parent.repos.keys());
        for repo in repos.filter(|repo| replaced(repo)) {
            trackers.restart(&p.into, repo);
        }
        merged
    })?;
    answer(report)
}

/// Both sessions, the fork first. `None` unless both are there to be merged.
fn active(d: &Daemon<'_>, p: &MergeParams) -> Result<Option<(SessionManifest, SessionManifest)>> {
    let one = |id| -> Result<Option<SessionManifest>> {
        let record = d.core.store.session(id)?;
        let record = record.filter(|r| r.lifecycle == Lifecycle::Active);
        Ok(record.map(|r| r.manifest))
    };
    Ok(one(&p.from)?.zip(one(&p.into)?))
}

/// Run `f` with the Trackers of both sessions, which [`active`] found.
fn lending(
    trackers: &Trackers<'_>,
    sides: Option<&(SessionManifest, SessionManifest)>,
    f: impl FnOnce(MergeTrackers<'_>) -> Result<MergeReport>,
) -> Result<MergeReport> {
    let Some((fork, parent)) = sides else {
        // Refused in there; a Tracker would outlive the workspace.
        return f(MergeTrackers::default());
    };
    trackers.lend(parent, |parent| {
        trackers.lend(fork, |fork| f(MergeTrackers { parent, fork }))
    })
}

/// A shell in a workspace that is replaced goes on in the old one.
fn refuse_caller(d: &Daemon<'_>, p: &MergeParams) -> Result<()> {
    let Some(cwd) = p.cwd.as_ref().filter(|_| !p.dry_run && !p.allow_cwd) else {
        return Ok(());
    };
    let Some(parent) = d.core.store.session(&p.into)?.map(|r| r.manifest) else {
        return Ok(());
    };
    let tracked = parent.repos.iter().filter(|(_, ws)| ws.tracked);
    let tracked: Vec<RepoName> = tracked.map(|(repo, _)| repo.clone()).collect();
    let Some(at) = caller_in(&d.core.store, &parent, &tracked, cwd)? else {
        return Ok(());
    };
    let holders = if p.allow_cwd_holders {
        " --allow-cwd-holders"
    } else {
        ""
    };
    let again = format!(
        "git-strata merge --from {} --into {}{holders}",
        p.from, p.into
    );
    Err(refuse_caller_in(cwd, p.into.as_str(), at, "merge", &again))
}

// ---- the reply -------------------------------------------------------------

/// The reply, or `Conflict`, reason `merge_conflicts`, with the same in its
/// detail. A dry run only tells, so conflicts are no failure of it.
fn answer(report: MergeReport) -> Result<Value> {
    if report.clean || report.dry_run {
        return Ok(reply(report));
    }
    let repos = report.repos.iter().filter(|(_, r)| !r.conflicts.is_empty());
    let repos: Vec<&str> = repos.map(|(repo, _)| repo.as_str()).collect();
    let message = format!(
        "{} and {} changed the same files in {}; nothing was merged",
        report.into,
        report.from,
        repos.join(", ")
    );
    let mut detail = reply(report);
    detail["reason"] = json!("merge_conflicts");
    if let Some(next) = detail.as_object_mut().and_then(|d| d.remove("next")) {
        detail["fix"] = next;
    }
    Err(StrataError::new(Code::Conflict, message).with_detail(detail))
}

/// The report, with long lists cut, `warnings` that say what to look at, and
/// `next`.
fn reply(report: MergeReport) -> Value {
    let (warnings, next) = (warnings(&report), next(&report));
    let mut room = REGIONS_BYTES;
    let rows = report.repos.into_iter();
    let rows = rows.map(|(repo, r)| (repo.to_string(), row(r, &mut room)));
    let rows = Value::Object(rows.collect());
    let mut reply = json_of(&MergeReport {
        repos: Default::default(),
        warnings: Vec::new(),
        ..report
    });
    reply["repos"] = rows;
    reply["warnings"] = json!(warnings);
    reply["next"] = json!(next);
    reply
}

/// Cut `list` to [`LISTED`] rows. `omitted` counts the others under `name`.
pub(crate) fn cut<T>(list: &mut Vec<T>, name: &str, omitted: &mut Map<String, Value>) {
    if list.len() > LISTED {
        omitted.insert(name.to_owned(), json!(list.len() - LISTED));
        list.truncate(LISTED);
    }
}

fn row(mut r: RepoMerge, room: &mut usize) -> Value {
    let mut omitted = Map::new();
    cut(&mut r.files, "files", &mut omitted);
    cut(&mut r.merged, "merged", &mut omitted);
    cut(&mut r.lww, "lww", &mut omitted);
    cut(&mut r.conflicts, "conflicts", &mut omitted);
    cut(&mut r.install_inputs, "install_inputs", &mut omitted);
    cut(&mut r.now_ignored, "now_ignored", &mut omitted);
    cut(&mut r.now_visible, "now_visible", &mut omitted);
    let mut fits = |hunk: &ConflictHunk| {
        let text = hunk.base.len() + hunk.ours.len() + hunk.theirs.len();
        let left = room.checked_sub(text);
        *room = left.unwrap_or(*room);
        left.is_some()
    };
    let conflicts: Vec<Value> = r
        .conflicts
        .drain(..)
        .map(|mut c| {
            let all = c.hunks.len();
            let told = c.hunks.iter().take_while(|h| fits(h)).count();
            c.hunks.truncate(told);
            let mut v = json_of(&c);
            if told < all {
                v["omitted"] = json!({ "hunks": all - told });
            }
            v
        })
        .collect();
    let mut v = json_of(&r);
    v["conflicts"] = json!(conflicts);
    if !omitted.is_empty() {
        v["omitted"] = Value::Object(omitted);
    }
    v
}

fn next(report: &MergeReport) -> String {
    let (from, into) = (&report.from, &report.into);
    if !report.clean {
        "make every path in conflicts the same in both sessions, then run the merge again".into()
    } else if report.dry_run {
        format!("git-strata merge --from {from} --into {into}")
    } else if report.snapshot.is_none() {
        format!(
            "nothing to do: {from} did nothing that {into} has not got already. What {into} changed back since stays so; a restore of the whole repo to a checkpoint from before the merge undoes the merge"
        )
    } else {
        format!("run your checks in {into}, checkpoint, then git-strata publish")
    }
}

/// What a reader of the reply must not overlook, as `{kind, repo, message}`
/// and more. The files the fork has and a checkpoint cannot hold come first.
fn warnings(report: &MergeReport) -> Vec<Value> {
    let left = report.left_out.iter();
    let left = left.flat_map(|(repo, all)| left_out(repo, all, "the merge"));
    let rows = report.repos.iter().flat_map(|(repo, r)| {
        let kinds = [
            (
                "install_inputs",
                &r.install_inputs,
                "what dependencies are installed from changes, and what is installed is from before; run the install again:",
            ),
            (
                "now_ignored",
                &r.now_ignored,
                "untracked files are ignored by git after the merge, and still there:",
            ),
            (
                "now_visible",
                &r.now_visible,
                "ignored files are untracked after the merge:",
            ),
        ];
        let told = kinds.into_iter().filter(|(_, paths, _)| !paths.is_empty());
        told.map(move |(kind, paths, what)| {
            let count = paths.len() as u64;
            let message = format!("{repo}: {what} {}", named(paths, count));
            json!({ "kind": kind, "repo": repo, "count": count, "message": message })
        })
    });
    left.chain(rows)
        .chain(report.warnings.iter().map(told))
        .collect()
}

/// A warning of `strata-session`, which has a `reason` and no words.
fn told(w: &Value) -> Value {
    let text = |v: &Value| v.as_str().unwrap_or("?").to_owned();
    let repo = text(&w["repo"]);
    let why = text(&w["error"]["message"]);
    let old = text(&w["old_tree"]);
    let kind = text(&w["reason"]);
    let message = match kind.as_str() {
        "checkpoint_failed" => {
            format!("{repo}: merged, but the merged workspace has no checkpoint yet: {why}")
        }
        "merge_not_ended" => {
            format!("the merge is in place, but the store could not record its end: {why}")
        }
        "cwd_stale" => format!("{repo}: shells are still in the old workspace {old}; cd again"),
        "held_old_tree" => {
            format!("{repo}: processes still have files of the old workspace {old} open")
        }
        _ => kind.clone(),
    };
    let mut told = w.clone();
    if let Value::Object(m) = &mut told {
        m.remove("reason");
    }
    told["kind"] = json!(kind);
    told["message"] = json!(message);
    told
}
