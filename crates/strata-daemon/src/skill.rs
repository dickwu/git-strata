//! The CLI and daemon ship exactly the same agent instructions. This module
//! never contacts the daemon, reads config.toml or discovers a login home.

pub mod auto;
mod files;
mod locations;
mod migration;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::json;
use strata_apfs::{Attrs, FileKind};
use strata_session::catalog::content_hash;
use strata_types::{Code, RepoPath, StrataError};

use crate::Result;
use files::{attrs, path};
use locations::ROOTS;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

macro_rules! embedded {
    ($($name:literal),+ $(,)?) => {
        &[$(($name, include_str!(concat!("../../../skills/git-strata/", $name)))),+]
    };
}

pub const FILES: &[(&str, &str)] = embedded!(
    "SKILL.md",
    "dev-ports.md",
    "errors.md",
    "hooks.md",
    "publish.md",
    "reference.md",
    "sync.md",
);

const STATE: &str = ".agents/.git-strata-skill.json";
type Hashes = BTreeMap<String, String>;

fn embedded_hashes() -> Hashes {
    FILES
        .iter()
        .map(|&(file, text)| (file.to_owned(), content_hash(text.as_bytes())))
        .collect()
}

fn error(code: Code, reason: &str, message: &str) -> StrataError {
    StrataError::new(code, message).with_detail(json!({"reason": reason}))
}

fn home_root(home: &Path) -> Result<&Path> {
    if !home.is_absolute() || home.parent().is_none() {
        return Err(error(
            Code::InvalidInput,
            "no_home",
            "HOME must be an absolute home directory.",
        ));
    }
    Ok(home)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct State {
    auto_update: bool,
    version: Option<String>,
    // Per-location manifests let an explicit install update just one agent.
    // A remembered location may have been deleted. Never recreate it on sync.
    #[serde(default)]
    hashes: BTreeMap<String, Hashes>,
    #[serde(default)]
    checked_all: bool,
    #[serde(default)]
    migrated_locks: BTreeSet<String>,
    last_error: Option<Code>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            auto_update: true,
            version: None,
            hashes: BTreeMap::new(),
            checked_all: false,
            migrated_locks: BTreeSet::new(),
            last_error: None,
        }
    }
}

impl State {
    fn load(home: &Path) -> Result<(Self, Option<Attrs>)> {
        let name = path(STATE);
        let Some(before) = attrs(home_root(home)?, &name)? else {
            return Ok((Self::default(), None));
        };
        if before.kind != FileKind::File {
            return Err(error(
                Code::NotFile,
                "skill_state",
                "Skill state must be a regular file.",
            ));
        }
        let data = files::read(home, &name, 1024 * 1024)?;
        // A damaged opt-out must never silently turn into opt-in.
        let state = serde_json::from_slice(&data).map_err(|_| {
            error(
                Code::Corrupt,
                "skill_state",
                "Cannot read the git-strata skill state JSON.",
            )
        })?;
        Ok((state, Some(before)))
    }

    fn save(
        &self,
        home: &Path,
        before: Option<&Attrs>,
        guard: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        let mut bytes = serde_json::to_vec_pretty(self).expect("plain skill state");
        bytes.push(b'\n');
        let name = path(STATE);
        let original = before
            .map(|_| files::read(home, &name, 1024 * 1024))
            .transpose()?;
        files::write_json(home, &name, before, &bytes, original.as_deref(), guard)
    }

    fn cli_done(&self, lock: &migration::Lock) -> bool {
        self.checked_all
            && self.version.as_deref() == Some(VERSION)
            && self.last_error.is_none()
            && self.migrated_locks.contains(&lock.key)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CopyStatus {
    Missing,
    Deleted,
    Symlink,
    Blocked,
    Current,
    Outdated,
    Modified,
    Unmanaged,
}

impl CopyStatus {
    pub fn drift(self) -> bool {
        matches!(
            self,
            Self::Outdated | Self::Modified | Self::Unmanaged | Self::Blocked
        )
    }
}

#[derive(Debug, Serialize)]
pub struct Location {
    pub agent: &'static str,
    pub path: String,
    pub status: CopyStatus,
}

#[derive(Debug, Serialize)]
pub struct Status {
    pub embedded_version: &'static str,
    pub installed_version: Option<String>,
    pub auto_update: bool,
    pub last_error: Option<Code>,
    pub blocked_reason: Option<&'static str>,
    pub locations: Vec<Location>,
}

fn linked_parent(e: &StrataError) -> bool {
    e.code == Code::NotDirectory && e.detail.as_ref().is_some_and(|d| d["reason"] == "symlink")
}

fn inspect(
    home: &Path,
    agent: &str,
    dir: &RepoPath,
    state: &State,
    embedded: &Hashes,
) -> Result<(CopyStatus, Option<Attrs>)> {
    use CopyStatus::*;
    let previous = state.hashes.get(agent);
    let before = match attrs(home, dir) {
        Ok(Some(a)) => a,
        Ok(None) => return Ok((if previous.is_some() { Deleted } else { Missing }, None)),
        // A linked ancestor is never a shortcut into an unlisted location.
        Err(e) if linked_parent(&e) => return Ok((Symlink, None)),
        Err(e) if e.code == Code::NotDirectory => return Ok((Blocked, None)),
        Err(e) => return Err(e),
    };
    let status = match before.kind {
        FileKind::Symlink { .. } => Symlink,
        FileKind::Dir => {
            let actual = files::hashes(home, dir, previous.unwrap_or(embedded))?;
            let known = previous.is_some() && actual.as_ref() == previous;
            if known && state.version.as_deref() != Some(VERSION) {
                Outdated
            } else if actual.as_ref() == Some(embedded) {
                Current
            } else if known {
                Outdated
            } else if previous.is_some() {
                Modified
            } else {
                Unmanaged
            }
        }
        _ => Blocked,
    };
    Ok((status, Some(before)))
}

pub fn status(home: &Path) -> Result<Status> {
    let (state, _) = State::load(home)?;
    let embedded = embedded_hashes();
    let mut locations = Vec::new();
    for &(agent, parent) in ROOTS {
        let dir = path(format!("{parent}/git-strata"));
        let status = inspect(home, agent, &dir, &state, &embedded)
            .map_or(CopyStatus::Blocked, |(status, _)| status);
        locations.push(Location {
            agent,
            path: format!("~/{dir}"),
            status,
        });
    }
    let blocked_reason = if state.auto_update
        && locations.iter().any(|location| {
            matches!(
                location.status,
                CopyStatus::Current
                    | CopyStatus::Outdated
                    | CopyStatus::Modified
                    | CopyStatus::Unmanaged
            )
        }) {
        auto::blocked_reason(home)
    } else {
        None
    };
    Ok(Status {
        embedded_version: VERSION,
        installed_version: state.version,
        auto_update: state.auto_update,
        last_error: state.last_error,
        blocked_reason,
        locations,
    })
}

/// Opting out neither migrates the external lock nor changes any installed copy.
pub fn set_auto_update(home: &Path, enabled: bool) -> Result<()> {
    let writer = files::writer(home_root(home)?)?;
    let (mut state, before) = State::load(home)?;
    if state.auto_update != enabled {
        state.auto_update = enabled;
        // Re-enabling should pick up edits or independent copies added while off.
        state.checked_all = false;
        state.save(home, before.as_ref(), &|| {
            files::confirm_file(home, &path(files::WRITER), &writer).map(drop)
        })?;
    }
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct Changes {
    pub embedded_version: &'static str,
    pub updated: Vec<&'static str>,
    pub backups: Vec<String>,
    pub installed: usize,
    pub auto_update: bool,
}

impl Changes {
    fn new(auto_update: bool) -> Self {
        Self {
            embedded_version: VERSION,
            updated: vec![],
            backups: vec![],
            installed: 0,
            auto_update,
        }
    }

    fn partial(&self, mut error: StrataError) -> StrataError {
        if (!self.updated.is_empty() || !self.backups.is_empty())
            && let Some(detail) = error
                .detail
                .get_or_insert_with(|| json!({}))
                .as_object_mut()
        {
            detail.insert("updated".into(), json!(self.updated));
            if let Some(paths) = detail
                .entry("backups")
                .or_insert_with(|| json!([]))
                .as_array_mut()
            {
                paths.extend(self.backups.iter().map(|path| json!(path)));
            }
        }
        error
    }
}

enum Request<'a> {
    Update { force: bool },
    Install(&'a [String]),
    Daemon,
    Cli,
}

fn xdg_state_home() -> Option<PathBuf> {
    std::env::var_os("XDG_STATE_HOME").map(PathBuf::from)
}

pub fn update(home: &Path, force: bool) -> Result<Changes> {
    sync(
        home,
        xdg_state_home().as_deref(),
        Request::Update { force },
        &|| Ok(()),
    )
}

pub fn install(home: &Path, agents: &[String]) -> Result<Changes> {
    sync(
        home,
        xdg_state_home().as_deref(),
        Request::Install(agents),
        &|| Ok(()),
    )
}

fn has_copy(home: &Path) -> Result<bool> {
    let mut problem = None;
    for &(_, parent) in ROOTS {
        match attrs(home, &path(format!("{parent}/git-strata"))) {
            Ok(Some(a)) if a.kind == FileKind::Dir => return Ok(true),
            Ok(None)
            | Ok(Some(Attrs {
                kind: FileKind::Symlink { .. },
                ..
            })) => {}
            Err(e) if linked_parent(&e) => {}
            Ok(Some(_))
            | Err(StrataError {
                code: Code::NotDirectory,
                ..
            }) => {
                problem.get_or_insert_with(blocked);
            }
            Err(e) => {
                problem.get_or_insert(e);
            }
        }
    }
    problem.map_or(Ok(false), Err)
}

fn blocked() -> StrataError {
    error(
        Code::NotDirectory,
        "skill_blocked",
        "A file or linked parent blocks the requested skill directory.",
    )
}

fn sync(
    home: &Path,
    xdg: Option<&Path>,
    request: Request<'_>,
    guard: &dyn Fn() -> Result<()>,
) -> Result<Changes> {
    let automatic = matches!(request, Request::Daemon | Request::Cli);
    let install = match request {
        Request::Install(agents) => locations::selected(agents)?,
        _ => BTreeSet::new(),
    };
    let (initial, _) = State::load(home)?;
    let mut changes = Changes::new(initial.auto_update);
    if (automatic && !initial.auto_update) || (install.is_empty() && !has_copy(home)?) {
        return Ok(changes);
    }

    guard()?;
    let writer = files::writer(home)?;
    let writer_guard = &|| {
        files::confirm_file(home, &path(files::WRITER), &writer)?;
        guard()
    };
    // A concurrent install or opt-out could have landed since preflight.
    let (mut state, before) = State::load(home)?;
    changes.auto_update = state.auto_update;
    if automatic && !state.auto_update {
        return Ok(changes);
    }
    // A manual edit need not honor the writer lock. Recheck the preference
    // file around each automatic exchange, except its own guarded save.
    let guard = &|| {
        if automatic && attrs(home, &path(STATE))? != before {
            return Err(error(
                Code::Busy,
                "skill_changed",
                "Skill settings changed during sync.",
            ));
        }
        writer_guard()
    };
    let prior = state.clone();
    let result = (|| {
        let lock = migration::Lock::locate(home, xdg)?;
        if matches!(request, Request::Cli) && state.cli_done(&lock) {
            return Ok(());
        }
        let embedded = embedded_hashes();
        // A sandbox may allow only some locations. Finish independent copies,
        // but report the first failure and keep the full refresh retryable.
        let mut problem = None;
        for &(agent, parent) in ROOTS {
            if !install.is_empty() && !install.contains(agent) {
                continue;
            }
            let dir = path(format!("{parent}/git-strata"));
            let (status, original) = match inspect(home, agent, &dir, &state, &embedded) {
                Ok(found) => found,
                Err(e) => {
                    problem.get_or_insert(e);
                    continue;
                }
            };
            use CopyStatus::*;
            match status {
                Missing | Deleted if !install.contains(agent) => continue,
                Symlink if original.is_some() || !install.contains(agent) => continue,
                Symlink | Blocked => {
                    problem.get_or_insert_with(blocked);
                    continue;
                }
                _ => {}
            }
            if status != Current || matches!(request, Request::Update { force: true }) {
                let known = match status {
                    Outdated => state.hashes.get(agent),
                    Current if state.hashes.contains_key(agent) => Some(&embedded),
                    _ => None,
                };
                if let Err(e) = files::publish(
                    home,
                    agent,
                    &dir,
                    original.as_ref(),
                    known,
                    &mut changes,
                    guard,
                ) {
                    guard()?;
                    problem.get_or_insert(e);
                    continue;
                }
            }
            state.hashes.insert(agent.to_owned(), embedded.clone());
            changes.installed += 1;
        }
        if changes.installed != 0 {
            // Ownership of successful locations is independent of failures
            // elsewhere. Only a complete scan can suppress the CLI fallback.
            if state.version.as_deref() != Some(VERSION) {
                state.checked_all = false;
                state.version = Some(VERSION.into());
            }
            if !state.migrated_locks.contains(&lock.key) {
                lock.migrate(guard, &mut changes.backups)?;
                state.migrated_locks.insert(lock.key);
            }
            if install.is_empty() && problem.is_none() {
                state.checked_all = true;
                state.last_error = None;
            }
        }
        problem.map_or(Ok(()), Err)
    })();
    guard().map_err(|e| changes.partial(e))?;
    if let Err(e) = &result {
        state.checked_all = false;
        if automatic {
            state.last_error = Some(e.code);
        }
    }
    // Persist partial progress too, retaining the first failure if both fail.
    let saved = if state == prior {
        Ok(())
    } else {
        state.save(home, before.as_ref(), writer_guard)
    };
    result.and(saved).map_err(|e| changes.partial(e))?;
    Ok(changes)
}
