//! The trash purger (next-gc). `store/trash/` entries that gc found eligible
//! are renamed (O(1)) into `store/trash-purge/` under the gc lock; this
//! module deletes what is in there, in bounded steps, holding neither the gc
//! lock nor any repo lock. The directory is the queue: a crash or restart
//! loses nothing, and a half-deleted entry is simply carried on (removal is
//! idempotent and a directory is only removed once it is empty).
//!
//! Drain hook: [`Store::purge_step`] takes a `stop` poll and a budget; the
//! daemon calls it in a loop and checks drain/shutdown between steps (and
//! `stop` ends one inside a step at the next entry).

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use strata_apfs::{FileKind, RemoveLimit};
use strata_types::{Code, RepoPath};

use crate::seams::Seam;
use crate::{PurgeProgress, PurgeStep, Result, Store};

pub(crate) const PURGE_DIR: &str = "store/trash-purge";

/// Entries removed per step when the caller has no better number.
pub const DEFAULT_PURGE_STEP: u64 = 5_000;

#[derive(Default)]
pub(crate) struct Purge {
    /// Queue entries (by name) some step is deleting right now. Steps on
    /// different threads take different entries; a step never waits for
    /// another one, it counts the entry as still queued and moves on.
    claimed: Mutex<BTreeSet<String>>,
    /// Steps running now.
    active: AtomicUsize,
    stats: Mutex<Stats>,
}

/// Holds one entry's claim until dropped.
struct Claim<'a>(&'a Purge, String);

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.0.claimed.lock().unwrap_or_else(|p| p.into_inner()).remove(&self.1);
    }
}

#[derive(Default)]
struct Stats {
    entries_removed: u64,
    files_removed: u64,
    /// Entries (by name) that could not be removed completely; skipped until
    /// a caller asks to retry them.
    stuck: BTreeSet<String>,
    last_error: Option<String>,
}

/// A bound on one [`Store::purge_step`].
#[derive(Clone, Copy)]
pub struct PurgeLimit<'a> {
    /// Stop after this many filesystem entries removed (files, links, dirs).
    pub max_removed: u64,
    /// Polled during the step; `true` ends it at the next entry.
    pub stop: Option<&'a dyn Fn() -> bool>,
    /// Try the entries an earlier step found stuck again.
    pub retry_stuck: bool,
}

impl Default for PurgeLimit<'_> {
    fn default() -> Self {
        PurgeLimit { max_removed: DEFAULT_PURGE_STEP, stop: None, retry_stuck: false }
    }
}

fn lock(m: &Mutex<Stats>) -> std::sync::MutexGuard<'_, Stats> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Store {
    pub(crate) fn purge_dir(&self) -> Result<Vec<RepoPath>> {
        let dir = RepoPath::try_from(PURGE_DIR.to_string()).expect("purge dir");
        match strata_apfs::attrs_of(&self.real_root, &dir) {
            Ok(a) if matches!(a.kind, FileKind::Dir) => {}
            Ok(_) => return Ok(Vec::new()),
            Err(e) if e.code == Code::NoSuchPath => return Ok(Vec::new()),
            Err(e) => return Err(e),
        }
        let mut names: Vec<RepoPath> =
            strata_apfs::list_dir(&self.real_root, Some(&dir)).map(|r| r.map(|(p, _)| p)).collect::<Result<_>>()?;
        names.sort();
        Ok(names)
    }

    /// Delete part of what is queued in `store/trash-purge/`. Takes neither
    /// the gc lock nor a repo lock. Several steps may run at once (one per
    /// purger thread); each works on entries no other step has claimed.
    pub fn purge_step(&self, limit: PurgeLimit<'_>) -> Result<PurgeStep> {
        self.writable()?;
        struct Active<'a>(&'a AtomicUsize);
        impl Drop for Active<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        self.purge.active.fetch_add(1, Ordering::SeqCst);
        let _active = Active(&self.purge.active);
        if limit.retry_stuck {
            lock(&self.purge.stats).stuck.clear();
        }
        let mut step = PurgeStep::default();
        let mut budget = limit.max_removed;
        let entries = self.purge_dir()?;
        let stuck_now = lock(&self.purge.stats).stuck.clone();
        let mut left = 0u64;
        for rel in entries {
            let name = rel.as_str().rsplit('/').next().unwrap_or("").to_string();
            if stuck_now.contains(&name) {
                step.stuck.push(self.root.join(rel.as_str()));
                continue;
            }
            if budget == 0 || step.halted || limit.stop.is_some_and(|f| f()) {
                step.halted = true;
                left += 1;
                continue;
            }
            // Another thread's entry: still queued as far as this step knows.
            if !self.purge.claimed.lock().unwrap_or_else(|p| p.into_inner()).insert(name.clone()) {
                left += 1;
                continue;
            }
            let _claim = Claim(&self.purge, name.clone());
            // Another step may have marked it stuck since this one took its
            // snapshot and released the claim: look again now that the claim
            // is ours, or a transient failure would be retried at once by a
            // second purger thread (Codex du-speed r1 #2).
            if !limit.retry_stuck && lock(&self.purge.stats).stuck.contains(&name) {
                step.stuck.push(self.root.join(rel.as_str()));
                continue;
            }
            let fails = self.seams.take(|s| match s {
                Seam::GcUnlinkFails { errno } => Some(*errno),
                _ => None,
            });
            let report = if fails.is_some() {
                None
            } else {
                match strata_apfs::remove_tree_rooted_limited(
                    &self.real_root,
                    &rel,
                    RemoveLimit { max_removed: Some(budget), stop: limit.stop },
                ) {
                    Ok(r) => Some(r),
                    Err(e) if e.code == Code::NoSuchPath => continue,
                    Err(e) => {
                        lock(&self.purge.stats).last_error = Some(e.message.clone());
                        None
                    }
                }
            };
            match report {
                Some(r) => {
                    step.files_removed += r.removed;
                    budget = budget.saturating_sub(r.removed);
                    if r.is_complete() {
                        step.entries_removed += 1;
                    } else if r.halted {
                        step.halted = true;
                        left += 1;
                    } else {
                        lock(&self.purge.stats).stuck.insert(name);
                        step.stuck.push(self.root.join(rel.as_str()));
                    }
                }
                None => {
                    lock(&self.purge.stats).stuck.insert(name);
                    step.stuck.push(self.root.join(rel.as_str()));
                }
            }
        }
        step.remaining = left;
        let mut st = lock(&self.purge.stats);
        st.entries_removed += step.entries_removed;
        st.files_removed += step.files_removed;
        Ok(step)
    }

    /// What the purger has done since this handle opened and what is queued
    /// now (the `daemon_status` purge block).
    pub fn purge_progress(&self) -> Result<PurgeProgress> {
        let queued = self.purge_dir()?;
        let st = self.purge.stats.lock().unwrap_or_else(|p| p.into_inner());
        let stuck: Vec<PathBuf> = queued
            .iter()
            .filter(|p| st.stuck.contains(p.as_str().rsplit('/').next().unwrap_or("")))
            .map(|p| self.root.join(p.as_str()))
            .collect();
        Ok(PurgeProgress {
            pending_entries: (queued.len() - stuck.len()) as u64,
            running: self.purge.active.load(Ordering::SeqCst) > 0,
            entries_removed: st.entries_removed,
            files_removed: st.files_removed,
            stuck,
            last_error: st.last_error.clone(),
        })
    }
}
