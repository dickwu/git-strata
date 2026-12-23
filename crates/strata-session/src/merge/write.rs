//! Putting a merge in place: both captures, the new workspaces, a last look
//! at both sessions, and then one swap after the other.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use serde_json::json;
use strata_overlay::{Merge, WorkspaceRef};
use strata_store::{
    ActivityScope, MergeStep, MoveBaseline, MoveState, ReleaseReason, SnapshotRecord,
};
use strata_types::{CheckpointId, CheckpointReason, Code, RepoName, SessionId, StrataError};

use super::sides::{Session, Sides};
use super::staging::{Built, Shown};
use super::{MergeAsk, MergeReport, MergeTrackers, changing, listed, report};
use crate::activity::{baseline_of, walk_activity_scoped};
use crate::cwd::held_warnings;
use crate::dispatch::each_repo;
use crate::move_workspace::{Mv, Swapped, auto_deferral, set_detail};
use crate::observe::{Observed, Work};
use crate::seams::is_stop;
use crate::snapshot::{RETRY_AFTER, SNAPSHOT_ATTEMPTS, SnapshotAsk, SnapshotTrackers};
use crate::{Result, Sessions};

/// How long the capture of the fork lives when nobody gets to release it.
const FORK_KEEP: Duration = Duration::from_secs(3600);
/// How long a merge that has replaced a workspace waits for a repo that
/// something else holds.
const LOCK_PATIENCE: Duration = Duration::from_secs(600);

/// How far a merge came.
#[derive(Default)]
struct Progress {
    merged: BTreeMap<RepoName, (Swapped, Shown)>,
    /// The swap of this one failed halfway: nobody knows which tree is in
    /// place until a human looked.
    uncertain: Option<RepoName>,
}

impl Progress {
    /// A workspace of the parent was replaced, or may have been.
    fn touched(&self) -> bool {
        !self.merged.is_empty() || self.uncertain.is_some()
    }
}

/// The same trackers for one more reader.
fn lend<'b>(trackers: &'b mut SnapshotTrackers<'_>) -> SnapshotTrackers<'b> {
    let each = trackers.iter_mut();
    each.map(|(repo, t)| (repo.clone(), &mut **t)).collect()
}

impl Sessions<'_> {
    /// The merge itself. What the parent was before stays protected once a
    /// workspace may have been replaced; the capture of the fork never does.
    pub(super) fn write_merge(
        &self,
        ask: &MergeAsk,
        sides: &Sides<'_>,
        mut trackers: MergeTrackers<'_>,
    ) -> Result<MergeReport> {
        let note = format!("merged into {}", ask.into);
        let work = self.capture(&ask.from, note, FORK_KEEP, lend(&mut trackers.fork))?;
        let out = self.merge_capture(ask, sides, &work, trackers);
        if !out.as_ref().is_err_and(is_stop) {
            // One that cannot go now goes once it expires.
            let _ = self.release_snapshot(&work.request.id, ReleaseReason::Dropped);
        }
        out
    }

    fn capture(
        &self,
        session: &SessionId,
        note: String,
        keep: Duration,
        trackers: SnapshotTrackers<'_>,
    ) -> Result<SnapshotRecord> {
        let ask = SnapshotAsk {
            session: session.clone(),
            strict: false,
            note: Some(note),
            keep,
        };
        self.take_snapshot(&ask, trackers)
    }

    fn merge_capture(
        &self,
        ask: &MergeAsk,
        sides: &Sides<'_>,
        work: &SnapshotRecord,
        mut trackers: MergeTrackers<'_>,
    ) -> Result<MergeReport> {
        let fork = self.with_hidden(sides, self.snapshot_session(work, sides)?)?;
        // Before the parent is read: whatever is written there from now on is
        // in what is read, or newer than this.
        let baselines = self.baselines(sides, &fork)?;
        let note = format!("before merging {}", ask.from);
        let before = self.capture(&ask.into, note, ask.keep, trackers.parent)?;
        let id = &before.request.id;

        let mut done = Progress::default();
        let trackers = lend(&mut trackers.fork);
        let out = self.merge_onto(ask, sides, &fork, &before, &baselines, trackers, &mut done);
        if out.as_ref().is_err_and(is_stop) {
            return out;
        }
        if !done.touched() {
            let _ = self.release_snapshot(id, ReleaseReason::Dropped);
        }
        let snapshot = done.touched().then(|| id.clone());
        out.map(|report| MergeReport { snapshot, ..report })
    }

    #[allow(clippy::too_many_arguments)]
    fn merge_onto(
        &self,
        ask: &MergeAsk,
        sides: &Sides<'_>,
        fork: &Session,
        before: &SnapshotRecord,
        baselines: &BTreeMap<RepoName, MoveBaseline>,
        trackers: SnapshotTrackers<'_>,
        done: &mut Progress,
    ) -> Result<MergeReport> {
        let parent = self.snapshot_session(before, sides)?;
        let plan = self.plan_merge(sides, &parent, fork)?;
        let mut report = report(ask, sides, &parent, fork, &plan);
        if !report.clean {
            return Ok(report);
        }
        let steps = steps_of(&report)?;
        self.seams.hit("merge.begin", None)?;
        let snapshot = &before.request.id;
        let now = SystemTime::now();
        let merge = self
            .store
            .begin_merge(&ask.into, &ask.from, snapshot, &steps, now)?;

        let built = self.build_all(merge.id, ask, sides, &plan, &parent, baselines);
        let result = built.and_then(|built| {
            if let Err(e) = self.look_again(ask, sides, fork, trackers, &built) {
                self.give_up(built, &e);
                return Err(e);
            }
            self.swap_all(built, done)
        });
        if result.as_ref().is_err_and(is_stop) {
            return result.map(|()| report);
        }

        if let Err(e) = self.store.end_merge(merge.id, SystemTime::now()) {
            // The rows of the moves say what is merged, not this one. The next
            // merge, or the next start, ends it.
            let warning = json!({ "reason": "merge_not_ended", "merge": merge.id, "error": e });
            report.warnings.push(warning);
        }
        report.merge = Some(merge.id);
        for (repo, (swapped, shown)) in &done.merged {
            self.finish_repo(ask, sides, repo, swapped, shown, &mut report)?;
        }
        result.map_err(|e| stopped(e, merge.id, before, &report, done))?;
        Ok(report)
    }

    /// What nothing in a workspace of the parent may be newer than when it is
    /// replaced. Only for the repos where the fork did anything: the others
    /// keep their workspace.
    fn baselines(
        &self,
        sides: &Sides<'_>,
        fork: &Session,
    ) -> Result<BTreeMap<RepoName, MoveBaseline>> {
        let worked = sides.repos.iter();
        let worked = worked.filter(|(repo, side)| side.has_work(&fork.repos[*repo]));
        let worked: Vec<RepoName> = worked.map(|(repo, _)| repo.clone()).collect();
        let parent = &sides.parent.manifest;
        let seam = |r: &RepoName| self.seams.hit("merge.baseline", Some(r));
        let taken = each_repo(&worked, &seam, &|repo| {
            let ws = &parent.repos[repo].path;
            // Everything in the workspace is taken over, so nothing in it is
            // left out, not even the dependency directories.
            let scope = ActivityScope {
                fold: sides.repos[repo].folds_names(),
                ..ActivityScope::default()
            };
            let mut attempt = 1;
            loop {
                let seen = walk_activity_scoped(ws, &scope, &[])?;
                let Some(late) = &seen.late else {
                    return Ok(baseline_of(&seen));
                };
                if attempt == SNAPSHOT_ATTEMPTS {
                    let path = late.strip_prefix(ws).unwrap_or(late);
                    let changed = json!({ "count": 1, "paths": [path] });
                    return Err(changing(&parent.id, [(repo.clone(), changed)]));
                }
                std::thread::sleep(RETRY_AFTER * attempt);
                attempt += 1;
            }
        })?;
        Ok(taken.into_iter().collect())
    }

    /// Build every workspace that changes. All of them are there, or none.
    fn build_all<'p>(
        &'p self,
        merge: u64,
        ask: &MergeAsk,
        sides: &'p Sides<'p>,
        plan: &BTreeMap<RepoName, Merge>,
        parent: &Session,
        baselines: &'p BTreeMap<RepoName, MoveBaseline>,
    ) -> Result<BTreeMap<RepoName, Built<'p>>> {
        let changed = plan.iter().filter(|(_, m)| !m.apply.is_empty());
        let changed: Vec<RepoName> = changed.map(|(repo, _)| repo.clone()).collect();
        let built = Mutex::new(BTreeMap::new());
        let seam = |r: &RepoName| self.seams.hit("merge.build", Some(r));
        let all = each_repo(&changed, &seam, &|repo| {
            let observed = moving(&ask.into, repo);
            observed.step("prepare");
            let ours = &parent.repos[repo].changes.entries;
            let one = self.with_lock(repo, || {
                self.build_merged(merge, sides, repo, &plan[repo], ours, &baselines[repo])
            })?;
            let mut built = built.lock().unwrap_or_else(PoisonError::into_inner);
            built.insert(repo.clone(), one);
            Ok(())
        });
        let built = built.into_inner().unwrap_or_else(PoisonError::into_inner);
        if let Err(e) = all {
            self.give_up(built, &e);
            return Err(e);
        }
        Ok(built)
    }

    /// Whether both sessions still are what was merged. After this the first
    /// workspace is replaced.
    fn look_again(
        &self,
        ask: &MergeAsk,
        sides: &Sides<'_>,
        fork: &Session,
        trackers: SnapshotTrackers<'_>,
        built: &BTreeMap<RepoName, Built<'_>>,
    ) -> Result<()> {
        self.seams.hit("merge.verify", None)?;
        let now = self.survey_fork(sides, trackers)?;
        let mut moved = BTreeMap::new();
        for (repo, was) in &fork.repos {
            let differ = was.changes.differs_from(&now.repos[repo].changes);
            if !differ.is_empty() {
                moved.insert(repo.clone(), listed(&differ));
            }
        }
        if !moved.is_empty() {
            return Err(changing(&ask.from, moved));
        }
        // A single workspace is looked at right before its swap.
        if built.len() > 1 {
            for (repo, b) in built {
                let observed = moving(&ask.into, repo);
                self.recheck(&b.prepared, &observed)
                    .map_err(|e| late_write(e, &ask.into, repo))?;
            }
        }
        Ok(())
    }

    /// One repo after the other. The first that fails ends it, and what was
    /// built for the rest goes away.
    fn swap_all(
        &self,
        mut built: BTreeMap<RepoName, Built<'_>>,
        done: &mut Progress,
    ) -> Result<()> {
        while let Some((repo, next)) = built.pop_first() {
            match self.swap_one(&next, done) {
                Ok(swapped) => done.merged.insert(repo, (swapped, next.shown)),
                Err(e) => {
                    let e = late_write(e, next.prepared.mv.session, &repo);
                    self.give_up(built, &e);
                    return Err(e);
                }
            };
        }
        Ok(())
    }

    /// Put one built workspace in place, under its repo's lock.
    fn swap_one(&self, built: &Built<'_>, done: &mut Progress) -> Result<Swapped> {
        let p = &built.prepared;
        let mv = &p.mv;
        let observed = moving(mv.session, mv.name);
        // The rest of a merge that is half in place is worth a longer wait.
        let patience = done.touched().then_some(LOCK_PATIENCE);
        let mut began = false;
        let swapped = self.with_lock_for(mv.name, patience, || {
            began = true;
            let ready = self.seams.hit("merge.swap", Some(mv.name));
            ready
                .and_then(|()| self.recheck(p, &observed))
                .map_err(|e| self.prepare_failed(mv, "recheck", e))?;
            self.swap_in(p, &observed)
                .inspect_err(|_| done.uncertain = self.uncertain(mv))
        });
        swapped.map_err(|e| {
            if began {
                e
            } else {
                self.prepare_failed(mv, "recheck", e)
            }
        })
    }

    /// The repo of `mv`, whose swap failed, unless the move was called off
    /// before anything was swapped.
    fn uncertain(&self, mv: &Mv<'_>) -> Option<RepoName> {
        let moves = self.store.move_intents(mv.session).unwrap_or_default();
        let at = moves.iter().find(|i| i.repo == *mv.name && i.n == mv.n);
        let called_off =
            at.is_some_and(|i| matches!(i.state, MoveState::Preparing | MoveState::Refused));
        (!called_off).then(|| mv.name.clone())
    }

    /// Take away what was built and will not be used. Only directories of the
    /// parent's own are touched, and the caller holds its queue.
    fn give_up(&self, built: BTreeMap<RepoName, Built<'_>>, why: &StrataError) {
        if is_stop(why) {
            return;
        }
        for b in built.values() {
            let unused = "the merge stopped before this workspace was put in place";
            let unused = StrataError::new(Code::Busy, unused);
            // What cannot go now keeps its open intent. The next move of the
            // workspace collects it, or the next start.
            let _ = self.prepare_failed(&b.prepared.mv, "recheck", unused);
        }
    }

    /// The report of a repo whose merge is in place, with its first
    /// checkpoint. The merge stands without one, so a failure is only told.
    fn finish_repo(
        &self,
        ask: &MergeAsk,
        sides: &Sides<'_>,
        repo: &RepoName,
        swapped: &Swapped,
        shown: &Shown,
        report: &mut MergeReport,
    ) -> Result<()> {
        let seam = self.seams.hit("merge.checkpoint", Some(repo));
        let after = match seam.and_then(|()| self.checkpoint_merged(ask, sides, repo)) {
            Ok(id) => Some(id),
            Err(e) if is_stop(&e) => return Err(e),
            Err(e) => {
                let warning = json!({ "reason": "checkpoint_failed", "repo": repo, "error": e });
                report.warnings.push(warning);
                None
            }
        };
        for mut warning in held_warnings(swapped.old_tree.as_deref(), &swapped.old_holders) {
            warning["repo"] = json!(repo);
            report.warnings.push(warning);
        }
        if let Some(row) = report.repos.get_mut(repo) {
            row.after = after;
            row.now_ignored = shown.now_ignored.clone();
            row.now_visible = shown.now_visible.clone();
            row.old_tree = swapped.old_tree.clone();
        }
        Ok(())
    }

    fn checkpoint_merged(
        &self,
        ask: &MergeAsk,
        sides: &Sides<'_>,
        repo: &RepoName,
    ) -> Result<CheckpointId> {
        let side = &sides.repos[repo];
        let at = WorkspaceRef {
            session: &ask.into,
            repo,
            root: &sides.parent.manifest.repos[repo].path,
            config: side.cfg,
            git: side.git,
            store: self.store,
        };
        let reason = CheckpointReason::merge(&ask.from);
        let made = strata_overlay::checkpoint(&at, &side.base, None, reason)?;
        Ok(made.checkpoint.id)
    }
}

/// The parent's workspace of `repo` as work in progress.
fn moving(parent: &SessionId, repo: &RepoName) -> Observed {
    crate::observe::begin(Work::Move {
        repo: repo.clone(),
        session: parent.clone(),
    })
}

/// What the store records before anything is built.
fn steps_of(report: &MergeReport) -> Result<BTreeMap<RepoName, MergeStep>> {
    let steps = report.repos.iter().map(|(repo, row)| {
        let (Some(fork_to), Some(ours)) = (row.fork_to, row.before) else {
            let message = format!("a capture for the merge has no checkpoint of {repo}");
            return Err(StrataError::new(Code::Corrupt, message)
                .with_detail(json!({ "reason": "checkpoint_missing", "repo": repo })));
        };
        let step = MergeStep {
            fork_from: row.fork_from,
            fork_to,
            ours,
            changed: !row.files.is_empty(),
        };
        Ok((repo.clone(), step))
    });
    steps.collect()
}

/// A move names a write it found with the words of a sync.
fn late_write(e: StrataError, parent: &SessionId, repo: &RepoName) -> StrataError {
    match auto_deferral(&e) {
        Some((reason, changed)) if reason == "changed_during_move" => {
            changing(parent, [(repo.clone(), changed)])
        }
        _ => e,
    }
}

/// `e` ended a merge that was recorded. Without a replaced workspace that is
/// all there is to say.
fn stopped(
    mut e: StrataError,
    id: u64,
    before: &SnapshotRecord,
    report: &MergeReport,
    done: &Progress,
) -> StrataError {
    if !done.touched() {
        return e;
    }
    let changes = report.repos.iter().filter(|(_, r)| !r.files.is_empty());
    let (merged, left): (Vec<&RepoName>, Vec<&RepoName>) = changes
        .map(|(repo, _)| repo)
        .filter(|repo| done.uncertain.as_ref() != Some(*repo))
        .partition(|repo| done.merged.contains_key(*repo));
    let first = match &done.uncertain {
        Some(repo) => format!(
            "nobody knows whether {repo} has the merge: let a human look at both trees and run git-strata resolve --session {} --repo {repo} --accept or --abandon",
            report.into
        ),
        None => "once the cause is gone".to_owned(),
    };
    let mut detail = json!({
        "id": id,
        "merged": merged,
        "not_merged": left,
        "snapshot": before.request.id,
        "next": format!("{first}, then run the same merge again; what is merged is not merged twice"),
    });
    if let Some(repo) = &done.uncertain {
        detail["uncertain"] = json!(repo);
    }
    set_detail(&mut e, "merge", detail);
    e.message = format!("the merge stopped between two repos: {}", e.message);
    e
}
