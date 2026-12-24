//! A session's workspaces: their files, their dependencies, where they stand
//! to main, and the trees that moves and restores left beside them.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use strata_daemon::fetch_after::shadow_dir;
use strata_session::HELD_BY_FORKS;
use strata_store::{
    FixedBases, Health, Lifecycle, MoveIntent, MoveState, RebasePending, SESSION_IDLE,
    SessionRecord, WorkspaceRecord,
};
use strata_types::{Code, CommitOid, RepoName, SessionId, WorkspaceState, serde_rfc3339};

use super::daemon::Work;
use super::files::{filled, is_dir, present};
use super::probe::{Probe, Sink};
use super::repo::{Repo, Repos, fetch_id, push_step};
use super::report::{Check, LIST_MAX, Status, reason_of};
use super::step::{Step, Target};
use super::store::{Scope, Shared};
use crate::Result;

const FILES: &str = "files";
const DEPS: &str = "deps";
const SYNC: &str = "sync";
const TREES: &str = "trees";
const ALL: [&str; 4] = [FILES, TREES, DEPS, SYNC];
/// A move nobody works on any more, which keeps every other one from
/// beginning.
const INTERRUPTED: &str = "move_interrupted";
/// A move keeps the old tree while a process is in it, and the daemon's
/// sweep takes it away afterwards. One that two sweeps left is stale.
const TREE_SETTLES: Duration = Duration::from_secs(2 * strata_daemon::RECONCILE_EVERY.as_secs());

fn object(session: &SessionId, repo: &RepoName) -> String {
    format!("workspace:{session}/{repo}")
}

/// The checks of `repo`'s workspace in a session that `by` keeps from being
/// looked at.
pub(super) fn blocked(session: &SessionId, repo: &RepoName, by: &str) -> [Check; ALL.len()] {
    ALL.map(|name| Check::blocked(&object(session, repo), name, by))
}

/// One probe for each workspace in `scope` of an active session.
pub(super) fn probes(
    shared: &Arc<Shared>,
    rec: &SessionRecord,
    repos: &Repos,
    scope: &Scope,
) -> Vec<Probe<()>> {
    let id = &rec.manifest.id;
    let look = |(name, ws): (&RepoName, &WorkspaceState)| -> Option<Probe<()>> {
        let w = Workspace {
            object: object(id, name),
            at: Target {
                session: Some(id.clone()),
                repo: Some(name.clone()),
                ..Target::default()
            },
            shared: shared.clone(),
            session: id.clone(),
            name: name.clone(),
            root: rec.manifest.root.clone(),
            ws: ws.clone(),
            row: rec.workspaces.get(name)?.clone(),
            repo: repos.get(name)?.clone(),
        };
        Some(Probe {
            object: w.object.clone(),
            owes: &ALL,
            at: w.at.clone(),
            run: Box::new(move |sink| w.look(sink)),
        })
    };
    let in_scope = rec
        .manifest
        .repos
        .iter()
        .filter(|(name, _)| scope.repo(name));
    in_scope.filter_map(look).collect()
}

struct Workspace {
    object: String,
    at: Target,
    shared: Arc<Shared>,
    session: SessionId,
    name: RepoName,
    /// The session's root directory.
    root: PathBuf,
    ws: WorkspaceState,
    row: WorkspaceRecord,
    /// The repo, or the check that says why it could not be opened.
    repo: std::result::Result<Repo, String>,
}

/// A tree beside the workspace: what it means, and where it is.
type Tree = (Check, PathBuf);

impl Workspace {
    /// A finding may only mean that the session moved, or went away, after
    /// its record was read: then the checks run once more on the new record.
    fn look(mut self, sink: &Sink<()>) {
        if self.report(sink) {
            return;
        }
        // Without an answer what was found stands.
        let Ok(now) = self.shared.store.session(&self.session) else {
            return;
        };
        let now = now.filter(|r| !matches!(r.lifecycle, Lifecycle::Removing | Lifecycle::Removed));
        let places = now.as_ref().map(|r| (&r.manifest.repos, &r.workspaces));
        let place = places.and_then(|(ws, rows)| ws.get(&self.name).zip(rows.get(&self.name)));
        let Some((ws, row)) = place else {
            return sink.gone();
        };
        if (ws, row) != (&self.ws, &self.row) {
            (self.ws, self.row) = (ws.clone(), row.clone());
            sink.again();
            self.report(sink);
        }
    }

    /// Report the four checks; whether all of them passed.
    fn report(&self, sink: &Sink<()>) -> bool {
        let mut passed = true;
        let mut add = |check: Check| {
            passed &= check.status == Status::Pass;
            sink.add(check);
        };
        let files = self.read(FILES, self.files());
        let broken = (files.status != Status::Pass).then(|| files.id());
        add(files);
        let trees = self.read(TREES, self.trees());
        // Both of the others name a move of the workspace as the step.
        let stuck = (trees.reason == INTERRUPTED).then(|| trees.id());
        add(trees);
        let by = broken.or(stuck);
        let with_repo = |name, look: fn(&Self, &Repo) -> Result<Check>| match (&self.repo, &by) {
            (Err(by), _) | (_, Some(by)) => Check::blocked(&self.object, name, by),
            (Ok(repo), None) => self.read(name, look(self, repo)),
        };
        add(with_repo(DEPS, Self::deps));
        add(with_repo(SYNC, Self::sync));
        passed
    }

    /// A check whose reads failed fails with the error.
    fn read(&self, name: &'static str, check: Result<Check>) -> Check {
        check.unwrap_or_else(|e| Check::error(&self.object, name, &e, Step::Status.next(&self.at)))
    }

    fn pass(&self, name: &'static str, reason: &str) -> Check {
        Check::pass(&self.object, name).because(reason)
    }

    fn warn(&self, name: &'static str, reason: &str, step: Step) -> Check {
        Check::warn(&self.object, name, reason, step.next(&self.at))
    }

    fn fail(&self, name: &'static str, reason: &str, step: Step) -> Check {
        Check::fail(&self.object, name, reason, step.next(&self.at))
    }

    /// The workspace directory, its `.git` and its shadow repository.
    fn files(&self) -> Result<Check> {
        let path = &self.ws.path;
        let fail =
            |reason: &str, step: Step| self.fail(FILES, reason, step).with(json!({ "path": path }));
        if self.row.health == Health::Unknown {
            let phase = self.row.scene.as_ref().map(|s| &s["phase"]);
            // `resolve` takes one of its two choices: which one the phase
            // says, but for the swap itself.
            let step = match phase.and_then(Value::as_str) {
                Some("recheck") => Step::AbandonMove,
                Some("pin" | "record") => Step::AcceptMove,
                _ => Step::ResolveMove,
            };
            return Ok(fail("move_failed", step).with(json!({ "phase": phase })));
        }
        if !is_dir(path)? {
            return Ok(fail("workspace_missing", Step::Status));
        }
        if !present(&path.join(".git"))? {
            return Ok(fail("git_file_missing", Step::Status));
        }
        let repo = match &self.repo {
            Ok(repo) => repo,
            Err(by) => return Ok(Check::blocked(&self.object, FILES, by)),
        };
        let root = &self.shared.base.config.paths.root;
        let shadow = shadow_dir(root, &self.session, &self.name);
        match repo.git.shadow_at(&shadow) {
            Ok(_) => Ok(self.pass(FILES, "ok")),
            Err(e) if e.code == Code::NoSuchPath => Ok(fail("shadow_missing", Step::Status)),
            Err(e) if e.code == Code::InvalidInput => {
                let why = json!({ "why": reason_of(&e) });
                Ok(fail("shadow_invalid", Step::Status).with(why))
            }
            Err(e) => Err(e),
        }
    }

    /// Whether the install inputs still match the pinned dependency set.
    fn deps(&self, repo: &Repo) -> Result<Check> {
        if !self.ws.tracked {
            return Ok(self.pass(DEPS, "not_tracked"));
        }
        let store = &self.shared.store;
        let pinned = &self.ws.base.deps;
        let Some(set) = strata_deps::find_set(store, &self.name, pinned)? else {
            // A repo without dependencies has a set too, an empty one. No
            // move goes on without the record.
            let lost = self.fail(DEPS, "deps_set_missing", Step::KeepStore);
            return Ok(lost.with(json!({ "deps": short(pinned.as_str()) })));
        };
        if set.dirs.is_empty() {
            return Ok(self.pass(DEPS, "no_deps"));
        }
        let Some(d) = strata_deps::drift(&repo.cfg, &repo.git, &self.ws.path, &set)? else {
            return Ok(self.pass(DEPS, "ok"));
        };
        let inputs = json!({
            "pinned_inputs": short(&d.pinned_inputs), "found_inputs": short(&d.found_inputs),
        });
        Ok(self.warn(DEPS, "deps_drift", Step::SwitchDeps).with(inputs))
    }

    /// Conflicts to settle, a move the daemon put off, or main being ahead.
    fn sync(&self, repo: &Repo) -> Result<Check> {
        if !self.ws.tracked {
            return Ok(self.pass(SYNC, "not_tracked"));
        }
        let follows = repo.cfg.follow_main();
        if !self.row.conflicts.is_empty() {
            return self.conflicts(follows);
        }
        let store = &self.shared.store;
        // As `sync --check` has it: a fork keeps its base, and so does its
        // parent for as long as the fork can be merged into it.
        let bases = store.fixed_bases()?;
        if let Some(p) = store.rebase_pending_of(&self.session, &self.name)? {
            if bases.holds(&p) {
                return Ok(self.pass(SYNC, HELD_BY_FORKS));
            }
            return Ok(self.put_off(&p, repo, &bases));
        }
        if !follows || bases.is_fork(&self.session) {
            return Ok(self.pass(SYNC, "not_following"));
        }
        let Some(tip) = &repo.tip else {
            return Ok(Check::blocked(&self.object, SYNC, &fetch_id(&self.name)));
        };
        let head = &self.ws.head;
        let check = if repo.git.is_ancestor(tip, head)? {
            self.pass(SYNC, "ok")
        } else if repo.git.is_ancestor(head, tip)? {
            let commits = json!({ "commits": repo.commits(head, tip)? });
            let check = if bases.is_fixed(&self.session) {
                self.pass(SYNC, HELD_BY_FORKS)
            } else {
                self.warn(SYNC, "behind_main", Step::Sync)
            };
            check.with(commits)
        } else {
            // `sync` refuses: the base has commits that main has not.
            let next = Step::BaseDiverged.next(&self.at_move(&bases));
            Check::fail(&self.object, SYNC, "base_diverged", next)
        };
        Ok(check.with(json!({ "as_of": repo.fetched })))
    }

    /// Files the last move left for the session's agent to settle.
    fn conflicts(&self, follows: bool) -> Result<Check> {
        let paths = &self.row.conflicts;
        // `sync` settles them against its saved report; it has none for a
        // repo that does not follow main.
        let report = if follows {
            self.shared.store.sync_report(&self.session, &self.name)?
        } else {
            Vec::new()
        };
        let at = Target {
            paths: paths.clone(),
            report,
            ..self.at.clone()
        };
        let generated = &self.row.retained_generated;
        let step = if generated.is_empty() {
            Step::Resolved
        } else {
            Step::Regenerated
        };
        let check = Check::warn(&self.object, SYNC, "sync_conflicts", step.next(&at));
        let shown = json!({
            "count": paths.len(), "paths": paths.iter().take(LIST_MAX).collect::<Vec<_>>(),
        });
        if generated.is_empty() {
            return Ok(check.with(shown));
        }
        let some: Vec<_> = generated.iter().take(LIST_MAX).map(|g| &g.path).collect();
        let kept = json!({ "generated_count": generated.len(), "generated": some });
        Ok(check.with(shown).with(kept))
    }

    /// Where a step goes that takes the session to another commit.
    fn at_move(&self, bases: &FixedBases) -> Target {
        let forked = bases.is_fixed(&self.session).then(|| self.session.clone());
        Target {
            forked: forked.into_iter().collect(),
            ..self.at.clone()
        }
    }

    /// A move to a published commit that did not happen yet.
    fn put_off(&self, p: &RebasePending, repo: &Repo, bases: &FixedBases) -> Check {
        let check = match &p.head {
            // The commit to move to does not exist yet.
            None => self.pass(SYNC, "waiting_for_publish"),
            // The proposal's own check says how the install does.
            Some(_) if ["installing", "waiting_install"].contains(&p.reason.as_str()) => {
                self.pass(SYNC, "waiting_for_install")
            }
            Some(head) => self.move_due(p, head, repo, &self.at_move(bases)),
        };
        check.with(json!({
            "cause": strata_session::rebase_cause(&p.reason, p.detail.as_ref()),
            "attempts": p.attempts, "since": serde_rfc3339::format(&p.first_at).ok(),
            "publish": p.planned_publish,
        }))
    }

    /// The daemon tries the move to `head` again and again, but where the repo
    /// pushes its publishes not before origin has the commit, and not while
    /// nobody uses the session. `sync` goes to main's tip at once, which is the
    /// top of the publish chain unless `pin_unpushed` is off. It refuses a
    /// workspace whose own commit is not in there, as after a push that replayed
    /// that commit. If the daemon cannot make that move either, a person has to
    /// approve that `sync` does.
    fn move_due(&self, p: &RebasePending, head: &str, repo: &Repo, at: &Target) -> Check {
        let base = &self.shared.base;
        let head = CommitOid::try_from(head.to_owned()).ok();
        let on_main =
            |commit: &CommitOid| repo.tip.as_ref().is_some_and(|tip| repo.has(tip, commit));
        let gets_there = repo.cfg.follow_main() && head.as_ref().is_some_and(on_main);
        let syncs = gets_there && on_main(&self.ws.head);
        let flags = base.pins.effective(&base.config, &self.name);
        let pushes = flags.map_or(repo.cfg.publish.push, |f| f.push);
        // As `strata_publish::pending` has it.
        let unpushed = (p.unpushed || p.reason == "publish_unfinished")
            && pushes
            && !head.as_ref().is_some_and(|head| repo.pushed(head));
        if unpushed && !syncs {
            let push = push_step(base, &self.name, repo).next(at);
            return Check::warn(&self.object, SYNC, "waiting_for_push", push);
        }
        if p.reason == SESSION_IDLE {
            let step = if syncs { Step::SyncIdle } else { Step::Status };
            let behind = head.and_then(|head| repo.commits(&self.ws.head, &head).ok());
            return Check::warn(&self.object, SYNC, SESSION_IDLE, step.next(at))
                .with(json!({ "commits": behind }));
        }
        let stuck = strata_session::rebase_stuck(p, SystemTime::now());
        let reason = if stuck { "sync_stuck" } else { "sync_pending" };
        let step = if syncs {
            Step::Sync
        } else if gets_there && ["conflicts", "deps_changed"].contains(&p.reason.as_str()) {
            Step::SyncToCopy
        } else {
            Step::Status
        };
        Check::warn(&self.object, SYNC, reason, step.next(at))
    }

    /// The trees beside the workspace: the worst one decides.
    fn trees(&self) -> Result<Check> {
        let store = &self.shared.store;
        let kept = store.move_activities(&self.session)?;
        let mut found: Vec<Tree> = Vec::new();
        let moves = store.move_intents(&self.session)?;
        for i in moves.iter().filter(|i| i.repo == self.name) {
            let of_move = kept.iter().find(|k| k.repo == i.repo && k.n == i.n);
            let written = of_move.is_some_and(|k| k.late_writes.is_some());
            found.extend(self.tree(i, written)?);
        }
        found.extend(self.restore()?);
        let shown = json!({
            "count": found.len(),
            "trees": found.iter().take(LIST_MAX).map(|(c, path)| {
                json!({ "reason": c.reason, "path": path })
            }).collect::<Vec<_>>(),
        });
        let worst = found.into_iter().map(|(check, _)| check).max_by_key(rank);
        Ok(match worst {
            Some(check) => check.with(shown),
            None => self.pass(TREES, "ok"),
        })
    }

    /// The tree of one move; `written`: something was written to it after
    /// the move had copied it.
    fn tree(&self, i: &MoveIntent, written: bool) -> Result<Option<Tree>> {
        let old = i.old_tree.as_ref();
        let (check, path) = match i.state {
            MoveState::Preparing | MoveState::Swapping => {
                return Ok(Some((self.open_move(i)?, i.staging.clone())));
            }
            // It never swapped the trees. The next move or `rm` clears it.
            MoveState::Abandoned => (
                self.warn(TREES, "move_leftover", Step::Status),
                i.staging.clone(),
            ),
            MoveState::Done => {
                let settles = |ended: SystemTime| ended + TREE_SETTLES > SystemTime::now();
                let check = if written || old.is_some() {
                    // It has something the workspace has not.
                    self.warn(TREES, "old_tree_changed", Step::Status)
                } else if i.ended.is_some_and(settles) {
                    self.pass(TREES, "old_tree_kept")
                } else {
                    self.warn(TREES, "old_tree_kept", Step::Status)
                };
                (check, old.unwrap_or(&i.staging).clone())
            }
            MoveState::Refused | MoveState::Unknown => return Ok(None),
        };
        Ok(present(&path)?.then_some((check, path)))
    }

    /// A move that goes on, or one that stopped. The daemon's next start
    /// clears it if it had not swapped the trees, else hands it to `resolve`.
    ///
    /// A merge opens the moves of all its repos before it swaps the first, and
    /// the daemon lists a move only for the repo that it works on.
    fn open_move(&self, i: &MoveIntent) -> Result<Check> {
        let daemon = &self.shared.base.daemon;
        let still = || {
            let now = self.shared.store.move_intents(&self.session)?;
            let same = |m: &MoveIntent| m.repo == i.repo && m.n == i.n && m.state == i.state;
            Ok(now.iter().any(same))
        };
        let stopped = || Check::fail(&self.object, TREES, INTERRUPTED, daemon.recover());
        self.settle(&["move", "merge"], still, "moving", stopped)
    }

    /// What a restore keeps while it runs, or left when it stopped.
    fn restore(&self) -> Result<Option<Tree>> {
        let name = format!("{}{}", strata_overlay::RESTORE_TEMP_PREFIX, self.name);
        let dir = self.root.join(name);
        if !filled(&dir)? {
            return Ok(None);
        }
        let stopped = || self.fail(TREES, "restore_interrupted", Step::RestoreScene);
        let check = self.settle(&["restore"], || filled(&dir), "restoring", stopped)?;
        Ok(Some((check, dir)))
    }

    /// The `trees` check on work of `kinds` in this workspace.
    fn settle(
        &self,
        kinds: &[&str],
        still: impl FnOnce() -> Result<bool>,
        running: &str,
        stopped: impl FnOnce() -> Check,
    ) -> Result<Check> {
        let work = Work {
            kinds,
            session: Some(&self.session),
            repos: &[&self.name],
        };
        let check = (self.object.as_str(), TREES);
        let daemon = &self.shared.base.daemon;
        daemon.settle(check, &work, still, running, stopped)
    }
}

/// How much one tree matters next to the others.
fn rank(c: &Check) -> u8 {
    match (c.status, c.reason.as_str()) {
        (Status::Fail, INTERRUPTED) => 6,
        (Status::Fail, _) => 5,
        (Status::Unchecked, _) => 4,
        (_, "old_tree_changed") => 3,
        (_, "move_leftover") => 2,
        (Status::Warn, _) => 1,
        (Status::Pass, _) => 0,
    }
}

/// Enough of a hash to compare by eye.
fn short(hash: &str) -> &str {
    hash.get(..12).unwrap_or(hash)
}
