//! Resolve a caller, then fence each read with the applied catalog and
//! the active session's tracked workspace generations. No write admission.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::json;
use strata_session::{resolve_in, select_in};
use strata_store::{Health, Lifecycle, Store};
use strata_types::{Code, RepoName, RepoPath, SessionId, StrataError};

use super::Binding;
use crate::Result;
use crate::catalog::Catalog;
use crate::startup::Core;

fn error(code: Code, reason: &str, message: &str) -> StrataError {
    StrataError::new(code, message).with_detail(json!({ "reason": reason }))
}

fn missing() -> StrataError {
    error(
        Code::NoSuchSession,
        "memory_session",
        "an active session is required",
    )
}

fn outside() -> StrataError {
    error(
        Code::InvalidInput,
        "memory_scope",
        "outside the tracked session scope",
    )
}

fn changed() -> StrataError {
    error(
        Code::Drift,
        "memory_changed",
        "the project memory scope changed",
    )
}

fn identity() -> StrataError {
    error(
        Code::Drift,
        "memory_identity",
        "the repository binding could not be verified",
    )
}

// Session errors can contain paths, tickets and other sessions' IDs.
fn selection_error(e: StrataError) -> StrataError {
    match e.code {
        Code::NoSuchSession
            if e.detail
                .as_ref()
                .is_some_and(|d| d["reason"] == "stale_cwd") =>
        {
            error(
                Code::NoSuchSession,
                "stale_cwd",
                "the current workspace is stale",
            )
        }
        Code::NoSuchSession => missing(),
        Code::AmbiguousMatch => error(
            Code::AmbiguousMatch,
            "memory_session",
            "more than one session matches",
        ),
        Code::InvalidInput => outside(),
        _ => error(Code::Unknown, "memory_io", "the session could not be read"),
    }
}

/// Only a workspace selection supplies a cwd guard. An explicit selection
/// outside the session tree carries the exact session ID alone.
#[derive(Debug)]
pub struct Selection {
    pub session: SessionId,
    pub cwd: Option<PathBuf>,
}

/// Resolve the caller against the store's own root. Only the ID and the
/// optional workspace guard need to cross the daemon boundary.
pub fn select(store: &Store, cwd: &Path, selector: Option<&str>) -> Result<Selection> {
    let here = location(store, cwd)?;
    let named = selector
        .map(|s| select_in(store, s))
        .transpose()
        .map_err(selection_error)?;
    let session = match (&here, named) {
        (Some((id, _)), Some(named)) if *id != named => return Err(outside()),
        (Some((id, _)), _) => id.clone(),
        (None, Some(id)) => id,
        (None, None) => return Err(missing()),
    };
    Scope::active(store, &session, here.as_ref().map(|(_, name)| name.clone()))?;
    Ok(Selection {
        session,
        cwd: here.map(|_| cwd.to_owned()),
    })
}

fn location(store: &Store, cwd: &Path) -> Result<Option<(SessionId, RepoName)>> {
    if !cwd.is_absolute() || !cwd.is_dir() {
        return Err(outside());
    }
    // resolve_in checks stale_in first. An unrecognized session tree (also
    // a removed session or staging directory) is never an external cwd.
    let root = store.root();
    let here = resolve_in(store, root, cwd).map_err(selection_error)?;
    let real = cwd.canonicalize().map_err(|_| outside())?;
    let sessions = root.join("sessions");
    if let Some((id, name)) = &here {
        let expected = sessions.join(id.as_str()).join(name.as_str());
        if !real.starts_with(&expected)
            || (cwd.starts_with(&sessions) && !cwd.starts_with(&expected))
        {
            return Err(outside());
        }
    } else if real.starts_with(&sessions) || cwd.starts_with(&sessions) {
        return Err(outside());
    }
    Ok(here)
}

#[derive(PartialEq, Eq)]
struct Scope {
    created: SystemTime,
    from: Option<RepoName>,
    tracked: BTreeMap<RepoName, (u64, Health)>,
}

impl Scope {
    fn active(store: &Store, id: &SessionId, from: Option<RepoName>) -> Result<Self> {
        let record = store
            .session(id)
            .map_err(selection_error)?
            .filter(|s| s.lifecycle == Lifecycle::Active)
            .ok_or_else(missing)?;
        let expected = store.root().join("sessions").join(id.as_str());
        if record.manifest.root != expected {
            return Err(outside());
        }
        let mut tracked = BTreeMap::new();
        for (name, ws) in &record.manifest.repos {
            if !ws.tracked {
                continue;
            }
            if ws.path != expected.join(name.as_str()) {
                return Err(outside());
            }
            let row = record.workspaces.get(name).ok_or_else(outside)?;
            tracked.insert(name.clone(), (row.generation, row.health));
        }
        if tracked.is_empty()
            || from
                .as_ref()
                .is_some_and(|name| !tracked.contains_key(name))
        {
            return Err(outside());
        }
        Ok(Self {
            created: record.created,
            from,
            tracked,
        })
    }

    fn capture(store: &Store, id: &SessionId, cwd: Option<&Path>) -> Result<Self> {
        let from = match cwd {
            Some(path) => match location(store, path)? {
                Some((here, repo)) if here == *id => Some(repo),
                _ => return Err(outside()),
            },
            None => None,
        };
        Self::active(store, id, from)
    }
}

/// Give the reader only verified bindings, in RepoName order. A failed
/// binding stays in its row. A changed scope invalidates the entire result.
pub fn read<T>(
    core: &Core,
    session: &SessionId,
    cwd: Option<&Path>,
    only: Option<&RepoName>,
    mut lookup: impl FnMut(&RepoName, &Binding) -> T,
) -> Result<BTreeMap<RepoName, Result<T>>> {
    let _pin = core.admit();
    let catalog = core.snapshot()?;
    // The catalog arena keeps every published snapshot at a stable address.
    // An older request pin must not hide publication of a newer snapshot.
    let current = || std::ptr::eq(catalog, core.catalog.current());
    if !current() || core.store.root() != catalog.config.paths.root {
        return Err(changed());
    }
    let capture = || Scope::capture(&core.store, session, cwd);
    let before = capture()?;
    if only.is_some_and(|name| !before.tracked.contains_key(name)) {
        return Err(outside());
    }
    let binding = |name: &RepoName| {
        let (generation, health) = before.tracked[name];
        if health != Health::Ok {
            return None;
        }
        workspace_binding(core, catalog, session, name, generation)
    };
    let mut rows = BTreeMap::new();
    for name in before
        .tracked
        .keys()
        .filter(|name| only.is_none_or(|r| r == *name))
    {
        let verified = binding(name);
        if !current() {
            return Err(changed());
        }
        let row = verified.ok_or_else(identity).map(|b| lookup(name, b));
        rows.insert(name.clone(), row);
    }
    let intact = current()
        && rows
            .iter()
            .all(|(name, row)| row.is_err() || binding(name).is_some());
    if capture().as_ref() != Ok(&before) || !current() {
        return Err(changed());
    }
    if !intact {
        return Err(identity());
    }
    Ok(rows)
}

fn workspace_binding<'a>(
    core: &Core,
    catalog: &'a Catalog,
    session: &SessionId,
    repo: &RepoName,
    generation: u64,
) -> Option<&'a Binding> {
    let root = &catalog.config.paths.root;
    let git = catalog.gits.get(repo)?;
    let workspace = root
        .join("sessions")
        .join(session.as_str())
        .join(repo.as_str());
    let shadow = crate::fetch_after::shadow_dir(root, session, repo);
    let admin = shadow.join("worktrees").join(generation.to_string());
    // Verify the expected paths before reading the gitfile or the shadow.
    // Never follow the path supplied by the gitfile itself.
    for path in [&workspace, &admin] {
        let relative =
            RepoPath::try_from(path.strip_prefix(root).ok()?.to_str()?.to_owned()).ok()?;
        let dir = strata_apfs::open_rooted(root, &relative).ok()?;
        if !dir.metadata().ok()?.is_dir() || path.canonicalize().ok()? != *path {
            return None;
        }
    }
    if git.worktree_gitdir(&workspace).ok()??.as_os_str() != admin.as_os_str()
        || git.shadow_at(&shadow).ok()?.dir() != shadow
    {
        return None;
    }
    Binding::checked(core, catalog, repo)
}
