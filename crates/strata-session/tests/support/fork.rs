//! Helpers of the fork tests (session.md, "Forks").

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::Instant;

use strata_session::{ForkAsk, ForkReport, Result, Sessions};
use strata_store::ForkRecord;
use strata_types::{Action, Checkpoint, ConfirmToken, SessionId, SnapshotId};

use super::Fx;

pub fn ask(snapshot: &SnapshotId) -> ForkAsk {
    ForkAsk {
        snapshot: snapshot.clone(),
        ticket: Some("fork".into()),
        agent: None,
        no_seed_caches: false,
    }
}

pub fn fork(s: &Sessions<'_>, snapshot: &SnapshotId) -> Result<ForkReport> {
    s.fork(&ask(snapshot))
}

/// The state one tracked repo of a fork started from.
pub fn start_of(fx: &Fx, fork: &ForkRecord, repo: &str) -> Checkpoint {
    let id = fork.repos[&fx.rn(repo)].checkpoint;
    let id = id.expect("a tracked repo of a ready fork has a checkpoint");
    fx.store().checkpoint(&fork.session, id).unwrap()
}

/// `rm --discard`, as a human confirms it.
pub fn discard(s: &Sessions<'_>, id: &SessionId) {
    let action = Action::RemoveDiscard {
        session: id.clone(),
        kept_trees: vec![],
    };
    let token = ConfirmToken {
        action,
        issued: Instant::now(),
        nonce: 1,
    };
    s.remove(id, true, Some(token)).unwrap();
}

/// Every file and link of a workspace by path, except git's own and what is
/// installed: its content and whether it is executable.
pub fn files(ws: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let rel = path.strip_prefix(root).unwrap().to_str().unwrap();
            if matches!(rel, ".git" | "node_modules") {
                continue;
            }
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                walk(root, &path, out);
                continue;
            }
            let content = if meta.file_type().is_symlink() {
                format!("-> {}", fs::read_link(&path).unwrap().display())
            } else {
                use std::os::unix::fs::PermissionsExt;
                let exec = if meta.permissions().mode() & 0o100 != 0 {
                    "x "
                } else {
                    ""
                };
                format!(
                    "{exec}{}",
                    String::from_utf8_lossy(&fs::read(&path).unwrap())
                )
            };
            out.insert(rel.to_owned(), content);
        }
    }
    let mut out = BTreeMap::new();
    walk(ws, ws, &mut out);
    out
}
