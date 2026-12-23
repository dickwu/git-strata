//! Helpers of the merge tests (session.md, "Merging a fork").

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use strata_overlay::{Base, MergeConflictKind, RestoreRequest, Restored, WorkspaceRef};
use strata_session::{FileChange, MergeAsk, MergeReport, MergeTrackers, Result, Sessions};
use strata_store::MergeRecord;
use strata_types::{BaseGen, CheckpointId, CommitOid, RepoPath, SessionId};

use super::fork::fork;
use super::snap::{self, DAY, session, take, ws};
use super::{Entry, Fx, repo_name, snapshot};

/// Twenty numbered lines, some of them replaced.
pub fn text(edits: &[(usize, &str)]) -> String {
    let line = |n| match edits.iter().find(|(at, _)| *at == n) {
        Some((_, new)) => format!("{new}\n"),
        None => format!("line {n}\n"),
    };
    (1..=20).map(line).collect()
}

/// `front` and `tool` with files to edit, to delete and to rename, and with
/// places git ignores.
pub fn project() -> Fx {
    let fx = Fx::new();
    let plain = text(&[]);
    let old_name = text(&[(1, "a file that gets another name")]);
    for name in ["front", "tool"] {
        let main = fx.main(name);
        let more: &[(&str, &[u8])] = &[
            (
                ".gitignore",
                b".DS_Store\nnode_modules/\n.cache/\n.env\ndist/\n",
            ),
            ("src/a.txt", plain.as_bytes()),
            ("src/gone.ts", b"gone\n"),
            ("src/extra.ts", b"extra\n"),
            ("src/old_name.ts", old_name.as_bytes()),
            ("run.sh", b"#!/bin/sh\n"),
        ];
        fx.sb.commit(&main, more, "more");
        fx.sb.git(&main, &["push", "-q", "origin", "main"]);
    }
    fx
}

/// Publish a commit on `repo`'s main branch, and build its base.
pub fn advance(
    fx: &Fx,
    s: &Sessions<'_>,
    repo: &str,
    files: &[(&str, &[u8])],
) -> (BaseGen, CommitOid) {
    let main = fx.main(repo);
    let head = CommitOid::try_from(fx.sb.commit(&main, files, "upstream")).unwrap();
    fx.sb.git(&main, &["push", "-q", "origin", "HEAD:main"]);
    (s.ensure_base(&fx.rn(repo), &head).unwrap(), head)
}

/// Every file a merge changes in one repo of the parent, and how.
pub fn changes(report: &MergeReport, repo: &str) -> Vec<String> {
    let files = report.repos[&repo_name(repo)].files.iter();
    let each = files.map(|f| match (f.change, &f.from) {
        (FileChange::Renamed, Some(from)) => format!("{} was {from}", f.path),
        (change, _) => format!("{} {change:?}", f.path),
    });
    each.collect()
}

pub fn conflicts(report: &MergeReport, repo: &str) -> Vec<(String, MergeConflictKind)> {
    let conflicts = report.repos[&repo_name(repo)].conflicts.iter();
    conflicts.map(|c| (c.path.to_string(), c.kind)).collect()
}

/// Put one repo of a session back to a checkpoint: all of it, or `paths`.
pub fn restore(
    fx: &Fx,
    id: &SessionId,
    repo: &str,
    target: CheckpointId,
    paths: Option<&[RepoPath]>,
) -> Result<Restored> {
    let rn = fx.rn(repo);
    let record = fx.store().session(id).unwrap().unwrap();
    let at = &record.manifest.repos[&rn];
    let manifest = fx.store().manifest(&rn, &at.base.tree).unwrap().unwrap();
    let base = Base {
        r#gen: at.base.clone(),
        manifest: manifest.into(),
        dir: fx.store().base_dir(&at.base),
    };
    let ws = WorkspaceRef {
        session: id,
        repo: &rn,
        root: &at.path,
        config: &fx.config.repos[&rn],
        git: &fx.gits[&rn],
        store: fx.store(),
    };
    let ask = RestoreRequest {
        target,
        target_base: None,
        paths,
        verify: false,
    };
    strata_overlay::restore(&ws, &base, None, &ask)
}

/// A session with some progress, and a fork of it.
pub struct Pair {
    pub parent: SessionId,
    pub fork: SessionId,
}

impl Pair {
    /// In every repo of `tracked` the parent has an edit in `src/a.txt` and an
    /// untracked `src/so_far.ts`, and nothing of it is published.
    pub fn new(fx: &Fx, s: &Sessions<'_>, tracked: &[&str]) -> Pair {
        let parent = session(fx, s, tracked);
        for repo in tracked {
            let ws = ws(fx, &parent, repo);
            fs::write(ws.join("src/a.txt"), text(&[(2, "so far")])).unwrap();
            fs::write(ws.join("src/so_far.ts"), "so far\n").unwrap();
        }
        Pair::of(s, parent)
    }

    /// `parent` as it is, and a fork of it.
    pub fn of(s: &Sessions<'_>, parent: SessionId) -> Pair {
        let from = take(s, &snap::ask(&parent)).unwrap().request.id;
        let fork = fork(s, &from).unwrap().manifest.id;
        Pair { parent, fork }
    }

    /// The workspaces of `repo`: the parent's and the fork's.
    pub fn both(&self, fx: &Fx, repo: &str) -> (PathBuf, PathBuf) {
        (ws(fx, &self.parent, repo), ws(fx, &self.fork, repo))
    }

    pub fn ask(&self) -> MergeAsk {
        MergeAsk {
            from: self.fork.clone(),
            into: self.parent.clone(),
            dry_run: false,
            keep: DAY,
        }
    }

    pub fn merge(&self, s: &Sessions<'_>) -> Result<MergeReport> {
        s.merge_fork(&self.ask(), MergeTrackers::default())
    }

    pub fn dry_run(&self, s: &Sessions<'_>) -> Result<MergeReport> {
        let ask = MergeAsk {
            dry_run: true,
            ..self.ask()
        };
        s.merge_fork(&ask, MergeTrackers::default())
    }

    /// Every recorded merge into the parent.
    pub fn records(&self, fx: &Fx) -> Vec<MergeRecord> {
        fx.store().merges_into(&self.parent).unwrap()
    }
}

/// One workspace: its inode, its generation, the admin directories its git
/// has, and every file in it.
type Workspace = (u64, u64, Vec<String>, Vec<Entry>);

/// A session as a merge that writes nothing has to leave it.
#[derive(Debug, PartialEq)]
pub struct Seen {
    /// What is in its directory, stagings and old trees included.
    names: Vec<String>,
    workspaces: BTreeMap<String, Workspace>,
}

pub fn names(dir: &Path) -> Vec<String> {
    let entries = fs::read_dir(dir).unwrap();
    let names = entries.map(|e| e.unwrap().file_name().to_string_lossy().into_owned());
    let mut names: Vec<String> = names.collect();
    names.sort();
    names
}

pub fn generation(fx: &Fx, id: &SessionId, repo: &str) -> u64 {
    let record = fx.store().session(id).unwrap().unwrap();
    record.workspaces[&fx.rn(repo)].generation
}

pub fn seen(fx: &Fx, id: &SessionId) -> Seen {
    let record = fx.store().session(id).unwrap().unwrap();
    let shadows = fx.root().join("sessions/.repos").join(id.as_str());
    let each = record.manifest.repos.iter().map(|(repo, ws)| {
        let admin = shadows.join(format!("{repo}.git/worktrees"));
        let seen = (
            fs::metadata(&ws.path).unwrap().ino(),
            record.workspaces[repo].generation,
            names(&admin),
            snapshot(&ws.path),
        );
        (repo.to_string(), seen)
    });
    Seen {
        names: names(&record.manifest.root),
        workspaces: each.collect(),
    }
}
