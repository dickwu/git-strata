//! The two sessions of a merge, and the states their repos are merged from.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use strata_gitio::Git;
use strata_overlay::{
    Base, Blobs, Merge, MergeInput, MergeOptions, MergeState, Overlay, PreviewBlobs, merge_states,
};
use strata_store::{ForkRecord, ForkState, SessionRecord, SnapshotRecord, not_a_fork};
use strata_types::{CheckpointId, Code, RepoConfig, RepoName, RepoPath, StrataError, Uncaptured};

use super::{MergeAsk, occupied};
use crate::dispatch::each_repo;
use crate::hidden::{add_hidden, hidden, without};
use crate::snapshot::{Capture, SnapshotTrackers};
use crate::{Result, Sessions};

/// What the work of the fork is measured from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeSince {
    /// The state the fork started from.
    Fork,
    /// The state of the fork that was merged last.
    Merge,
}

/// One repo that both sessions track.
pub(super) struct Side<'s> {
    pub cfg: &'s RepoConfig,
    pub git: &'s Git,
    /// The parent's base generation. The fork may have another one of the
    /// same tree.
    pub base: Base,
    pub since: MergeSince,
    pub fork_from: CheckpointId,
    pub options: MergeOptions,
    /// The fork's changes at `fork_from`.
    from: Overlay,
}

impl Side<'_> {
    /// Whether the fork changed anything since. Without that the parent keeps
    /// what it has.
    pub(super) fn has_work(&self, fork: &Seen) -> bool {
        !self.from.differs_from(&fork.changes).is_empty()
    }

    /// Whether the volume takes names that differ only in case for one.
    pub(super) fn folds_names(&self) -> bool {
        !self.options.volume_case_sensitive
    }

    /// `from`, without the files that the parent, whose workspace is `ws`,
    /// only hides and the fork worked on. The parent did not delete them, and
    /// none of its checkpoints has them. What the fork made of them comes as
    /// new files, which find those of the parent in their place.
    fn start(&self, ws: &Path, ours: &Overlay, theirs: &Overlay) -> Result<Overlay> {
        let hidden = hidden(ws, &self.base, &self.from, ours)?;
        let (was, is) = (self.from.states(), theirs.states());
        let hidden = hidden.iter().map(|h| &h.entry.path);
        let worked: BTreeSet<&RepoPath> = hidden.filter(|p| was.get(p) != is.get(p)).collect();
        Ok(without(&self.from, &worked))
    }
}

pub(super) struct Sides<'s> {
    pub fork: SessionRecord,
    pub parent: SessionRecord,
    pub repos: BTreeMap<RepoName, Side<'s>>,
}

/// What a session has in one repo.
pub(super) struct Seen {
    pub changes: Overlay,
    /// `None` when only looking.
    pub checkpoint: Option<CheckpointId>,
}

/// One session as it was read.
#[derive(Default)]
pub(super) struct Session {
    pub repos: BTreeMap<RepoName, Seen>,
    /// What its workspaces hold and no checkpoint does.
    pub left_out: BTreeMap<RepoName, Vec<Uncaptured>>,
}

fn invalid(reason: &str, message: String, mut detail: Value) -> StrataError {
    detail["reason"] = json!(reason);
    StrataError::new(Code::InvalidInput, message).with_detail(detail)
}

impl<'a> Sessions<'a> {
    /// The two sessions, refused when the one was not made from the other or
    /// when they no longer stand on one base.
    pub(super) fn merge_sides(&self, ask: &MergeAsk) -> Result<Sides<'_>> {
        let (from, into) = (&ask.from, &ask.into);
        let fork = self.active_session(from, "a merge")?;
        let made = self.store.fork_of(from)?.ok_or_else(|| not_a_fork(from))?;
        if made.parent != *into {
            let parent = &made.parent;
            return Err(invalid(
                "not_the_parent",
                format!("session {from} was forked from session {parent}, not from {into}"),
                json!({ "session": from, "parent": parent, "into": into }),
            ));
        }
        if made.state != ForkState::Ready {
            return Err(invalid(
                "fork_state",
                format!("fork {from} was never finished"),
                json!({ "session": from, "parent": into }),
            ));
        }
        let parent = self.active_session(into, "a merge")?;
        same_base(&made, &parent)?;
        let mut repos = BTreeMap::new();
        for (repo, started) in &made.repos {
            let Some(checkpoint) = started.checkpoint else {
                continue;
            };
            let (fork_from, since) = self.merged_last(&made, repo, checkpoint)?;
            let ws = &parent.manifest.repos[repo];
            let (git, base) = (self.git(repo)?, self.base_of(&ws.base)?);
            let ignorecase = git.read_index(&ws.path)?.ignorecase;
            let side = Side {
                cfg: self.repo_cfg(repo)?,
                git,
                since,
                fork_from,
                from: Overlay::from_checkpoint(&self.store.checkpoint(from, fork_from)?),
                options: MergeOptions::for_base(&base, ignorecase)?,
                base,
            };
            repos.insert(repo.clone(), side);
        }
        Ok(Sides {
            fork,
            parent,
            repos,
        })
    }

    /// The checkpoint of the fork that its work in `repo` is measured from:
    /// what was merged last, so that a second merge brings only what is new
    /// and what the parent changed about the first one stays. A merge that a
    /// restore took back does not count, and what it brought comes again.
    fn merged_last(
        &self,
        fork: &ForkRecord,
        repo: &RepoName,
        start: CheckpointId,
    ) -> Result<(CheckpointId, MergeSince)> {
        let merges = self.store.merges_into(&fork.parent)?.into_iter().rev();
        let mut merges = merges.filter(|m| m.fork == fork.session);
        let last = merges.find_map(|m| m.repos.get(repo).filter(|r| r.in_effect()).map(|r| r.step));
        Ok(match last {
            Some(last) => (last.fork_to, MergeSince::Merge),
            None => (start, MergeSince::Fork),
        })
    }

    /// Read the fork without writing anything anywhere.
    pub(super) fn survey_fork(
        &self,
        sides: &Sides<'_>,
        trackers: SnapshotTrackers<'_>,
    ) -> Result<Session> {
        let read = self.survey_session(&sides.fork, sides, trackers)?;
        self.with_hidden(sides, read)
    }

    /// The fork as it was `read`, with the files it started with, still has,
    /// and no scan lists any more. It did not delete them. Those it changed
    /// count as left out: their content is in no checkpoint.
    pub(super) fn with_hidden(&self, sides: &Sides<'_>, read: Session) -> Result<Session> {
        let mut out = Session {
            repos: BTreeMap::new(),
            left_out: read.left_out,
        };
        for (repo, seen) in read.repos {
            let side = &sides.repos[&repo];
            let ws = &sides.fork.manifest.repos[&repo].path;
            let (changes, changed) = add_hidden(ws, &side.base, &side.from, seen.changes)?;
            out.left_out
                .entry(repo.clone())
                .or_default()
                .extend(changed);
            out.repos.insert(repo, Seen { changes, ..seen });
        }
        Ok(out)
    }

    /// Read a session without writing anything anywhere.
    pub(super) fn survey_session(
        &self,
        record: &SessionRecord,
        sides: &Sides<'_>,
        trackers: SnapshotTrackers<'_>,
    ) -> Result<Session> {
        let mut out = Session::default();
        for (repo, read) in Capture::prepare(self, record, trackers)?.survey()? {
            out.left_out.insert(repo.clone(), read.uncaptured());
            if let Some(side) = sides.repos.get(&repo) {
                let seen = Seen {
                    changes: Overlay {
                        base: side.base.r#gen.clone(),
                        entries: read.entries,
                    },
                    checkpoint: None,
                };
                out.repos.insert(repo, seen);
            }
        }
        Ok(out)
    }

    /// What a snapshot has of a session.
    pub(super) fn snapshot_session(
        &self,
        snapshot: &SnapshotRecord,
        sides: &Sides<'_>,
    ) -> Result<Session> {
        let mut out = Session::default();
        let repos = snapshot.manifest.iter().flat_map(|m| &m.repos);
        for (repo, held) in repos {
            out.left_out.insert(repo.clone(), held.uncaptured.clone());
            if let Some(id) = held.checkpoint.filter(|_| sides.repos.contains_key(repo)) {
                let checkpoint = self.store.checkpoint(&snapshot.request.session, id)?;
                let seen = Seen {
                    changes: Overlay::from_checkpoint(&checkpoint),
                    checkpoint: Some(id),
                };
                out.repos.insert(repo.clone(), seen);
            }
        }
        Ok(out)
    }

    /// Merge every repo in memory. Only content a merge makes is stored, and
    /// not even that when the sessions were only looked at.
    pub(super) fn plan_merge(
        &self,
        sides: &Sides<'_>,
        parent: &Session,
        fork: &Session,
    ) -> Result<BTreeMap<RepoName, Merge>> {
        let repos: Vec<RepoName> = sides.repos.keys().cloned().collect();
        let seam = |r: &RepoName| self.seams.hit("merge.plan", Some(r));
        let plans = each_repo(&repos, &seam, &|repo| {
            let side = &sides.repos[repo];
            let ws = &sides.parent.manifest.repos[repo].path;
            let (ours, theirs) = (&parent.repos[repo], &fork.repos[repo]);
            let our_files = self.unstored(&sides.parent, repo, ours);
            let their_files = self.unstored(&sides.fork, repo, theirs);
            let from = side.start(ws, &ours.changes, &theirs.changes)?;
            let input = MergeInput {
                base: &side.base,
                from: self.state(&from, None),
                ours: self.state(&ours.changes, our_files.as_ref()),
                theirs: self.state(&theirs.changes, their_files.as_ref()),
            };
            let merge = merge_states(&input, &side.options)?;
            occupied::add_to(merge, ws, side, &ours.changes)
        })?;
        Ok(plans.into_iter().collect())
    }

    /// `changes`, with their content read from `files`, else from the store.
    fn state<'m>(
        &'m self,
        changes: &'m Overlay,
        files: Option<&'m PreviewBlobs<'_>>,
    ) -> MergeState<'m> {
        MergeState {
            overlay: changes,
            blobs: files.map_or(self.store as &dyn Blobs, |files| files),
        }
    }

    /// The content of a workspace that no checkpoint has, read from its files.
    fn unstored<'b>(
        &'b self,
        session: &'b SessionRecord,
        repo: &RepoName,
        seen: &Seen,
    ) -> Option<PreviewBlobs<'b>> {
        let root = &session.manifest.repos[repo].path;
        let looked = seen.checkpoint.is_none();
        looked.then(|| PreviewBlobs::new(self.store, root, &seen.changes))
    }
}

/// The repos where `parent` no longer stands on what `fork` started from.
pub(crate) fn left_base<'f>(
    fork: &'f ForkRecord,
    parent: &SessionRecord,
) -> BTreeMap<&'f RepoName, Value> {
    let tracked = fork.repos.iter().filter(|(_, r)| r.tracked);
    let left = tracked.filter_map(|(repo, from)| {
        let now = parent.manifest.repos.get(repo).filter(|ws| ws.tracked);
        if now.is_some_and(|ws| ws.base.tree == from.base.tree && ws.head == from.head) {
            return None;
        }
        let now = now.map(|ws| json!({ "tree": ws.base.tree, "head": ws.head }));
        let started = json!({ "tree": from.base.tree, "head": from.head });
        Some((repo, json!({ "fork": started, "parent": now })))
    });
    left.collect()
}

/// The fork, the state it started from and the parent are changes of one
/// tree. Once the parent stands on another one, what the parent changed can no
/// longer be told from what came with that base.
fn same_base(fork: &ForkRecord, parent: &SessionRecord) -> Result<()> {
    let moved = left_base(fork, parent);
    if moved.is_empty() {
        return Ok(());
    }
    let (session, parent) = (&fork.session, &fork.parent);
    let names: Vec<&str> = moved.keys().map(|r| r.as_str()).collect();
    let message = format!(
        "session {parent} has another base in {} than when {session} was forked from it",
        names.join(", ")
    );
    Err(
        StrataError::new(Code::HeadMoved, message).with_detail(json!({
            "reason": "parent_moved",
            "session": session,
            "parent": parent,
            "repos": moved,
            "fix": format!(
                "take a new snapshot of {parent}, fork it again, and bring the work of {session} over by hand"
            ),
        })),
    )
}
