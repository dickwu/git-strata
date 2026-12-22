//! `new` (§5.1): validate (phase A), resolve heads and bases (phase B),
//! register (phase C), build the layout (phase D), observe main (phase E).

use serde::{Deserialize, Serialize};
use serde_json::json;
use strata_types::{AgentName, Code, CommitOid, RepoName, SessionManifest, StrataError, TreeOid};

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use std::time::SystemTime;

use strata_apfs::{IoSide, classify_io_error};
use strata_deps::RepoWriteLock;
use strata_store::{Lifecycle, SeedRow};
use strata_types::{BaseGen, RepoPath, SessionId, WorkspaceState};

use crate::fork::{ForkStart, vacant};
use crate::scene::{Scene, SceneOp, cause_of, kept_dirs, unknown_error};
use crate::seed::{SeedSource, ancestors, drop_connector_files, seed_files, seed_plan};
use crate::sys::{lstat, rp};
use crate::{Result, Sessions, dispatch};

/// What phase B settled for one repo (§5.1 step 10).
pub(crate) struct Plan {
    pub(crate) files: Vec<SeedSource>,
    /// Seed caches to clone (tracked repos only).
    pub(crate) caches: Vec<RepoPath>,
}

/// What the layout of a new session is built from, beside its manifest.
pub(crate) struct Build<'b> {
    pub(crate) plans: &'b BTreeMap<RepoName, (BaseGen, Plan)>,
    pub(crate) no_seed_caches: bool,
    /// The state its workspaces start from; `None`: their bases as they are.
    pub(crate) fork: Option<&'b ForkStart<'b>>,
}

impl Build<'_> {
    fn op(&self) -> SceneOp {
        match self.fork {
            Some(_) => SceneOp::Fork,
            None => SceneOp::New,
        }
    }
}

/// Background workers cloning seed caches during `new`'s layout (D54).
/// APFS runs clonefile calls on one volume one at a time (measured, D54),
/// so more workers would not make the caches land sooner.
const CACHE_WORKERS: usize = 1;

/// `refs/strata/pins/<id>` in the main checkout (§4.2).
pub(crate) fn pin_ref(id: &SessionId) -> String {
    format!("refs/strata/pins/{id}")
}

/// Add `repo` to a seed refusal's detail.
fn with_repo(mut e: StrataError, repo: &RepoName) -> StrataError {
    if let Some(serde_json::Value::Object(m)) = &mut e.detail
        && m.get("field").and_then(|v| v.as_str()) == Some("seed_files")
    {
        m.insert("repo".into(), json!(repo.as_str()));
    }
    e
}

pub(crate) mod add;
pub(crate) mod validate;

/// Which repos a new session gets a workspace of (session.md D51).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Layout {
    /// Every configured repo, the requested ones tracked (design §3 sibling
    /// layout, §6.1). The default.
    #[default]
    Siblings,
    /// Only the requested repos, all tracked. More can be added later with
    /// `Sessions::add`.
    Only,
}

/// `new`'s result: the manifest, plus warnings: observing main failed after
/// the session was built (§5.1 step 15) [D15], an explicit `--base` ahead of
/// main, or a due fetch skipped because the repo was busy (new-lock §2.2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewReport {
    pub manifest: SessionManifest,
    /// Empty means no warnings.
    pub warnings: Vec<NewWarning>,
}

/// Serialised with a `kind` tag carrying the variant name (types.md §2.2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum NewWarning {
    BaseAheadOfMain {
        repo: RepoName,
        rev: String,
        head: CommitOid,
        main: CommitOid,
        ahead: u32,
        commits: Vec<serde_json::Value>,
    },
    /// `deps::observe_main` failed for this repo; `detail` is deps' error
    /// as returned. The session is Active all the same.
    ObserveFailed { repo: RepoName, detail: StrataError },
    /// new-lock §2.2: the fetch of `repo` was due but its write lock was
    /// held (`holder`, for `holder_session`), so the head is the tip as the
    /// lock's last holder left it, last fetched at `last_fetch_at`. D53's
    /// freshness bound is relaxed only while the repo is busy.
    FetchSkipped {
        repo: RepoName,
        holder: Option<String>,
        holder_session: Option<SessionId>,
        #[serde(default, with = "crate::status::opt_rfc3339")]
        last_fetch_at: Option<SystemTime>,
    },
}

impl Sessions<'_> {
    /// Create a session of `repos` (§5.1).
    #[allow(clippy::new_ret_no_self)] // `new` is the spec's operation name, not a constructor
    pub fn new(&self, ticket: Option<&str>, repos: &[RepoName]) -> Result<NewReport> {
        self.new_with(ticket, repos, Layout::Siblings)
    }

    /// `new` with an explicit layout (D51): `Layout::Only` builds workspaces
    /// of the requested repos only and fetches only those.
    pub fn new_with(
        &self,
        ticket: Option<&str>,
        repos: &[RepoName],
        layout: Layout,
    ) -> Result<NewReport> {
        self.new_as(ticket, repos, layout, None)
    }

    /// `new_with`, recording which agent created the session (stored with
    /// the session row, immutable; `None` = not known).
    pub fn new_as(
        &self,
        ticket: Option<&str>,
        repos: &[RepoName],
        layout: Layout,
        agent: Option<&AgentName>,
    ) -> Result<NewReport> {
        self.new_at(ticket, repos, layout, agent, &BTreeMap::new())
    }

    pub fn new_at(
        &self,
        ticket: Option<&str>,
        repos: &[RepoName],
        layout: Layout,
        agent: Option<&AgentName>,
        bases: &BTreeMap<RepoName, String>,
    ) -> Result<NewReport> {
        self.new_with_options(ticket, repos, layout, agent, bases, false)
    }

    pub fn new_with_options(
        &self,
        ticket: Option<&str>,
        repos: &[RepoName],
        layout: Layout,
        agent: Option<&AgentName>,
        bases: &BTreeMap<RepoName, String>,
        no_seed_caches: bool,
    ) -> Result<NewReport> {
        if !bases.is_empty() && (layout != Layout::Only || bases.keys().any(|r| !repos.contains(r)))
        {
            return Err(StrataError::new(
                Code::InvalidInput,
                "--base requires named --repo workspaces",
            )
            .with_detail(json!({"reason":"base_flags"})));
        }
        for rev in bases.values() {
            validate_base_rev(rev)?;
        }
        let v = self.validate_new(ticket, repos, layout, no_seed_caches)?;
        // new-lock §2.4a: a fence checkpoint before the head work.
        self.locks.check_fence(&v.members)?;
        // status-bar §11.2, §12.8: the daemon's `session_create` activity,
        // from the minted id on; dispatch workers inherit the observer.
        let observed = crate::observe::begin(crate::observe::Work::SessionCreate {
            repos: v.members.clone(),
            session: Some(v.id.clone()),
        });
        observed.step("head");
        let resolved = self.head_phase(&v.members, bases, "new").map_err(|mut e| {
            if e.detail.as_ref().and_then(|d| d["reason"].as_str()) == Some("base_behind_main") {
                let quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
                let mut command = String::from("git-strata new");
                if let Some(ticket) = ticket {
                    command.push_str(&format!(" {}", quote(ticket)));
                }
                for repo in repos {
                    command.push_str(&format!(" --repo {}", quote(repo.as_str())));
                }
                if let Some(agent) = agent {
                    command.push_str(&format!(" --agent {}", quote(agent.as_str())));
                }
                if no_seed_caches {
                    command.push_str(" --no-seed-caches");
                }
                if let Some(d) = &mut e.detail {
                    d["fix"] = json!(command);
                }
            }
            e
        })?;
        let mut base_warnings = Vec::new();
        let heads: BTreeMap<RepoName, (CommitOid, TreeOid)> = resolved
            .into_iter()
            .map(|(r, (head, tree, warning))| {
                if let Some(w) = warning {
                    base_warnings.push(w);
                }
                (r, (head, tree))
            })
            .collect();
        let all: Vec<RepoName> = heads.keys().cloned().collect();

        // Phase B, steps 9-10: base generations and seed plans (cache fill).
        observed.step("base");
        let planned = dispatch::each_repo(&all, &|_| Ok(()), &|r| {
            let (_, tree) = &heads[r];
            let bg = self.base_flow(r, tree, None)?;
            let plan = self.plan_repo(r, &bg, tree, v.tracked.contains(r) && !no_seed_caches)?;
            Ok((bg, plan))
        })?;
        let plans: BTreeMap<RepoName, (BaseGen, Plan)> = planned.into_iter().collect();

        // Phase C, step 11: the first visible write.
        let paths_root = self.config.paths.root.clone();
        let root = paths_root.join("sessions").join(v.id.as_str());
        let manifest = SessionManifest {
            id: v.id.clone(),
            ticket: ticket.map(str::to_string),
            agent: agent.cloned(),
            root: root.clone(),
            repos: all
                .iter()
                .map(|r| {
                    let ws = WorkspaceState {
                        base: plans[r].0.clone(),
                        head: heads[r].0.clone(),
                        path: root.join(r.as_str()),
                        tracked: v.tracked.contains(r),
                    };
                    (r.clone(), ws)
                })
                .collect(),
        };
        let build = Build {
            plans: &plans,
            no_seed_caches,
            fork: None,
        };
        self.enroll_and_build(&manifest, &build, &observed)?;

        // Step 15: observe main; failures are warnings only.
        observed.step("observe");
        base_warnings.extend(self.observe_all(&manifest));
        Ok(NewReport {
            manifest,
            warnings: base_warnings,
        })
    }

    /// §5.1 steps 11-14, for `new` and `fork`: the rows, then the layout.
    pub(crate) fn enroll_and_build(
        &self,
        m: &SessionManifest,
        build: &Build<'_>,
        observed: &crate::observe::Observed,
    ) -> Result<()> {
        // rm-followups R1: step 7 again, the row and the two root
        // directories under `enroll`, so the orphan sweep never sees this
        // id between them; released right after the mkdirs (layout_steps).
        observed.step("enroll");
        self.seams.hit("new.enroll", None)?;
        // new-lock §2.4a: before the first visible write.
        let repos: Vec<RepoName> = m.repos.keys().cloned().collect();
        self.locks.check_fence(&repos)?;
        let enroll = self.enroll.lock().unwrap_or_else(|p| p.into_inner());
        self.id_free(&m.id)?;
        let at = SystemTime::now();
        if let Some(fork) = build.fork {
            let pin = pin_ref(&m.id);
            let ports = self.dev_ports_policy()?;
            self.store
                .create_fork(m, &fork.snapshot.id, &pin, at, ports)?;
        } else if self.catalog.is_some() {
            self.store
                .create_session_with_policy(m, at, self.dev_ports_policy()?)?;
        } else {
            self.store.create_session(m, at)?;
        }
        self.build_layout(m, build, enroll, observed)
    }

    /// §5.1 step 10: the seed-file plan and, for tracked repos, the seed caches.
    pub(crate) fn plan_repo(
        &self,
        repo: &RepoName,
        bg: &BaseGen,
        tree: &TreeOid,
        tracked: bool,
    ) -> Result<Plan> {
        let cfg = self.repo_cfg(repo)?;
        let git = self.git(repo)?;
        let base = self.store.base_dir(bg);
        let files = seed_plan(cfg, git, &cfg.path, &base, tree).map_err(|e| with_repo(e, repo))?;
        let mut caches = Vec::new();
        if tracked {
            for c in &cfg.seed_caches {
                let src = cfg.path.join(c.as_str());
                match lstat(&src).map_err(|e| classify_io_error(&e, IoSide::Read, &src))? {
                    Some(m) if m.is_dir() && !m.file_type().is_symlink() => {}
                    _ => continue,
                }
                if vacant(&base, c)? {
                    caches.push(c.clone());
                }
            }
        }
        Ok(Plan { files, caches })
    }

    /// §5.1 steps 12-14. Any failure here is after the first visible write:
    /// the session becomes `Unknown` with its scene, then `new` rolls the
    /// session back as `remove --discard` would (D56): Removing, unpin,
    /// retire both directories, Removed. Only when the rollback fails too
    /// does the Unknown scene (or the rollback's own scene) stay for a human.
    /// A `StopAt` seam returns as is (a crash).
    /// R1: the rollback retires only the directories this `new` created
    /// (same identity); any other is left and named in `not_owned`.
    fn build_layout(
        &self,
        m: &SessionManifest,
        build: &Build<'_>,
        enroll: MutexGuard<'_, ()>,
        observed: &crate::observe::Observed,
    ) -> Result<()> {
        let at = Mutex::new(("root", None::<RepoName>));
        let owned = Mutex::new(Vec::new());
        match self.layout_steps(m, build, &at, &owned, enroll, observed) {
            Ok(()) => Ok(()),
            Err(e) if crate::seams::is_stop(&e) => Err(e),
            Err(e) => {
                let (phase, repo) = at.into_inner().unwrap_or_else(|p| p.into_inner());
                let unknown = self.new_unknown(build.op(), m, phase, repo.as_ref(), &e);
                let owned = owned.into_inner().unwrap_or_else(|p| p.into_inner());
                match self.roll_back_new(m, &owned) {
                    Ok(not_owned) => Err(rolled_back_error(
                        build.op(),
                        m,
                        phase,
                        repo.as_ref(),
                        &e,
                        &not_owned,
                    )),
                    Err(re) if crate::seams::is_stop(&re) => Err(re),
                    Err(_) => Err(self.scene_error_or(&m.id, unknown)),
                }
            }
        }
    }

    /// D56: undo a failed `new` from its Unknown row through `teardown`.
    fn roll_back_new(
        &self,
        m: &SessionManifest,
        owned: &[(PathBuf, crate::orphans::Ident)],
    ) -> Result<Vec<PathBuf>> {
        self.seams.hit("new.rollback", None)?;
        let rec = match self.store.session(&m.id)? {
            Some(r) if r.lifecycle == Lifecycle::Unknown => r,
            _ => {
                return Err(StrataError::new(
                    Code::Unknown,
                    format!("new {}: the row is not Unknown; not rolled back", m.id),
                )
                .with_detail(json!({ "reason": "lifecycle", "session": m.id.as_str() })));
            }
        };
        self.teardown(&rec, Lifecycle::Unknown, Some(owned), None)
            .map(|t| t.not_owned)
    }

    /// The error of the scene now on the row (the rollback's own when it
    /// got past Removing), else `fallback`; status shows the same error.
    fn scene_error_or(&self, id: &SessionId, fallback: StrataError) -> StrataError {
        match self.store.session(id) {
            Ok(Some(r)) if r.lifecycle == Lifecycle::Unknown => r
                .scene
                .and_then(|v| serde_json::from_value::<Scene>(v).ok())
                .map(|s| s.error)
                .unwrap_or(fallback),
            _ => fallback,
        }
    }

    /// Record the scene and build the error (§6.3). If `set_lifecycle`
    /// fails too the row stays `Creating`; `recover` marks it next start.
    fn new_unknown(
        &self,
        op: SceneOp,
        m: &SessionManifest,
        phase: &str,
        repo: Option<&RepoName>,
        e: &StrataError,
    ) -> StrataError {
        let kept = kept_dirs(&self.config.paths.root, &m.id, m.repos.keys().cloned());
        let mut extra = serde_json::Map::new();
        if let Some(r) = repo {
            extra.insert("repo".into(), json!(r.as_str()));
            if let Some(ws) = m.repos.get(r) {
                extra.insert("path".into(), json!(ws.path.display().to_string()));
            }
        }
        let err = unknown_error(op, &m.id, None, phase, cause_of(e), &kept, extra);
        let now = SystemTime::now();
        let scene = Scene {
            op,
            session: m.id.clone(),
            repo: repo.cloned(),
            phase: phase.into(),
            at: now,
            kept,
            error: err.clone(),
        };
        if let Ok(v) = serde_json::to_value(&scene) {
            let _ = self.store.set_lifecycle(
                &m.id,
                Lifecycle::Creating,
                Lifecycle::Unknown,
                Some(&v),
                now,
            );
        }
        err
    }

    fn layout_steps(
        &self,
        m: &SessionManifest,
        build: &Build<'_>,
        at: &Mutex<(&'static str, Option<RepoName>)>,
        owned: &Mutex<Vec<(PathBuf, crate::orphans::Ident)>>,
        enroll: MutexGuard<'_, ()>,
        observed: &crate::observe::Observed,
    ) -> Result<()> {
        let plans = build.plans;
        let id = &m.id;
        let proot = &self.config.paths.root;
        let repos: Vec<RepoName> = m.repos.keys().cloned().collect();
        let enter = |phase: &'static str| -> Result<()> {
            *at.lock().unwrap_or_else(|p| p.into_inner()) = (phase, None);
            observed.step(phase);
            self.store.set_session_phase(id, phase)
        };
        // One phase over `repos`; the first failing repo in RepoName order
        // (the one dispatch returns) is the scene's repo.
        let each = |phase: &'static str,
                    repos: &[RepoName],
                    f: &(dyn Fn(&RepoName) -> Result<()> + Sync)|
         -> Result<()> {
            let failed = Mutex::new(std::collections::BTreeSet::new());
            let mark = |r: &RepoName| {
                failed
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(r.clone());
            };
            let seam = |r: &RepoName| {
                self.seams
                    .hit(&format!("new.{phase}"), Some(r))
                    .inspect_err(|_| mark(r))
            };
            let run = |r: &RepoName| f(r).inspect_err(|_| mark(r));
            let out = dispatch::each_repo(repos, &seam, &run);
            if out.is_err() {
                let first = failed
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .iter()
                    .next()
                    .cloned();
                at.lock().unwrap_or_else(|p| p.into_inner()).1 = first;
            }
            out.map(|_| ())
        };

        // 12. root
        enter("root")?;
        self.seams.hit("new.root", None)?;
        strata_apfs::mkdir_rooted(proot, &rp("sessions"), 0o755, true)?;
        let own = |p: PathBuf| -> Result<()> {
            if let Some(i) = crate::orphans::dir_identity(&p)? {
                owned.lock().unwrap_or_else(|p| p.into_inner()).push((p, i));
            }
            Ok(())
        };
        strata_apfs::mkdir_rooted(proot, &rp(format!("sessions/{id}")), 0o755, false)?;
        own(proot.join("sessions").join(id.as_str()))?;
        // The shared parent may exist; the leaf is created exclusively, so
        // a `.repos/<id>` made by anyone else fails here (Exists) and is
        // never recorded as ours (impl-p3 review).
        strata_apfs::mkdir_rooted(proot, &rp("sessions/.repos"), 0o755, true)?;
        self.seams.hit("new.repos_dir", None)?;
        strata_apfs::mkdir_rooted(proot, &rp(format!("sessions/.repos/{id}")), 0o755, false)?;
        own(proot.join("sessions/.repos").join(id.as_str()))?;
        self.seams.hit("new.enrolled", None)?;
        drop(enroll);

        // 13.1 and 13.4. Each tracked repo's seed caches are cloned by a
        // background worker as soon as that repo's workspace is cloned
        // (D54), overlapping the other repos' clones only (D56).
        let wants_cache = |r: &RepoName| !build.no_seed_caches && m.repos[r].tracked;
        let (tx, rx) = std::sync::mpsc::channel::<RepoName>();
        let tx = Mutex::new(Some(tx));
        let rx = Mutex::new(rx);
        let cache_errs: Mutex<BTreeMap<RepoName, StrataError>> = Mutex::new(BTreeMap::new());
        let cache_one = |r: &RepoName| -> Result<()> {
            self.seams.hit("new.seed_caches", Some(r))?;
            let cfg = self.repo_cfg(r)?;
            let ws = &m.repos[r].path;
            for c in &plans[r].1.caches {
                if let Some(fork) = build.fork
                    && !fork.takes(r, ws, c)?
                {
                    continue;
                }
                if let Some(parent) = ancestors(c).last() {
                    strata_apfs::mkdir_rooted(ws, parent, 0o755, true)?;
                }
                strata_apfs::clone_tree_rooted(&cfg.path.join(c.as_str()), ws, c)?;
                drop_connector_files(ws, c)?;
            }
            Ok(())
        };
        // 13.1 workspace. The seed caches are cloned behind the workspace
        // clones and joined before step 13.2: a clonefile of a large cache
        // stalls the volume's metadata writes, and the git steps run under
        // timeouts (incident 2026-10-27: a 216 GB src-tauri/target clone
        // made four shadow `git init`s time out).
        enter("workspace")?;
        let abort = std::sync::atomic::AtomicBool::new(false);
        let ws_res = std::thread::scope(|sc| {
            for _ in 0..CACHE_WORKERS {
                crate::catalog::spawn_pinned(sc, || {
                    loop {
                        let next = rx.lock().unwrap_or_else(|p| p.into_inner()).recv();
                        let Ok(r) = next else { return };
                        // Once a workspace or one repo's caches failed no
                        // further repo starts (as dispatch).
                        if abort.load(std::sync::atomic::Ordering::SeqCst)
                            || !cache_errs
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .is_empty()
                        {
                            continue;
                        }
                        if let Err(e) = cache_one(&r) {
                            cache_errs
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .insert(r, e);
                        }
                    }
                });
            }
            let r = each("workspace", &repos, &|r| {
                strata_apfs::clone_tree_rooted(
                    &self.store.base_dir(&plans[r].0),
                    &m.root,
                    &rp(r.as_str()),
                )?;
                if let Some(fork) = build.fork {
                    fork.place(self.store, r, &m.repos[r].path)?;
                }
                if wants_cache(r)
                    && let Some(tx) = tx.lock().unwrap_or_else(|p| p.into_inner()).as_ref()
                {
                    let _ = tx.send(r.clone());
                }
                Ok(())
            });
            if r.is_err() {
                abort.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            // Closing the channel lets the workers finish what was sent; the
            // scope joins them.
            tx.lock().unwrap_or_else(|p| p.into_inner()).take();
            r
        });
        ws_res?;

        // 13.4 seed_caches (tracked repos only): the workers are joined.
        enter("seed_caches")?;
        if let Some((r, e)) = cache_errs
            .into_inner()
            .unwrap_or_else(|p| p.into_inner())
            .into_iter()
            .next()
        {
            at.lock().unwrap_or_else(|p| p.into_inner()).1 = Some(r);
            return Err(e);
        }

        // 13.2 git. new-lock §2.3: the shadow repository and its index are
        // this session's own, so no repo lock; the fence and shutdown checks
        // of the removed take stay (§2.4a).
        enter("git")?;
        self.locks.check_fence(&repos)?;
        each("git", &repos, &|r| {
            self.refuse_if_shut_down()?;
            let git = self.git(r)?;
            let ws = &m.repos[r];
            let dir = self.shadow_dir(id, r);
            let shadow = git.ensure_shadow(&dir)?;
            git.attach_worktree(&shadow, 1, &ws.head, &ws.path, &ws.path)?;
            Ok(())
        })?;

        // 13.3 pin: a create-only update under git's own ref lock (§2.3).
        enter("pin")?;
        self.locks.check_fence(&repos)?;
        each("pin", &repos, &|r| {
            self.refuse_if_shut_down()?;
            self.git(r)?
                .update_ref(&pin_ref(id), &m.repos[r].head, None)
        })?;

        // 13.5 seed_files
        enter("seed_files")?;
        each("seed_files", &repos, &|r| {
            let (plan, ws) = (&plans[r].1.files, &m.repos[r].path);
            let records = match build.fork {
                Some(fork) => seed_files(&fork.seeds(r, ws, plan)?, ws)?,
                None => seed_files(plan, ws)?,
            };
            let rows: Vec<SeedRow> = records.iter().map(SeedRow::from).collect();
            self.store.record_seeds(id, r, &rows)
        })?;

        // The state a fork starts from, proved and recorded.
        if let Some(fork) = build.fork {
            enter("fork_state")?;
            each("fork_state", &repos, &|r| fork.record(self, m, r))?;
        }

        // 14. finalize. new-lock §2.4a: the authorization point; a fence
        // refusal here rolls back (D56) and nothing becomes Active.
        enter("finalize")?;
        self.seams.hit("new.finalize", None)?;
        self.locks.check_fence(&repos)?;
        for rel in [format!("sessions/{id}"), format!("sessions/.repos/{id}")] {
            let fd = strata_apfs::open_rooted(proot, &rp(rel))?;
            strata_apfs::full_fsync(&fd)?;
        }
        if build.fork.is_some() {
            self.store.finish_fork(id)?;
            return Ok(());
        }
        self.store.set_lifecycle(
            id,
            Lifecycle::Creating,
            Lifecycle::Active,
            None,
            SystemTime::now(),
        )?;
        Ok(())
    }

    /// §5.1 step 15: every repo is observed; a failure is a warning.
    fn observe_all(&self, m: &SessionManifest) -> Vec<NewWarning> {
        let repos: Vec<RepoName> = m.repos.keys().cloned().collect();
        let out: Vec<std::sync::Mutex<Option<StrataError>>> =
            repos.iter().map(|_| std::sync::Mutex::new(None)).collect();
        let next = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..dispatch::WORKERS.min(repos.len()).max(1) {
                crate::catalog::spawn_pinned(s, || {
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if i >= repos.len() {
                            return;
                        }
                        let r = &repos[i];
                        let res = self.seams.hit("new.observe", Some(r)).and_then(|_| {
                            let ws = &m.repos[r];
                            let ctx = self.deps_ctx(r)?;
                            let tree = &ws.base.tree;
                            strata_deps::observe_main(
                                &ctx,
                                tree,
                                &ws.head,
                                &self.store.base_dir(&ws.base),
                            )
                        });
                        if let Err(e) = res {
                            *out[i].lock().unwrap_or_else(|p| p.into_inner()) = Some(e);
                        }
                    }
                });
            }
        });
        repos
            .into_iter()
            .zip(out)
            .filter_map(|(repo, e)| {
                e.into_inner()
                    .unwrap_or_else(|p| p.into_inner())
                    .map(|detail| NewWarning::ObserveFailed { repo, detail })
            })
            .collect()
    }

    /// §5.1 step 8 for `members` (new-lock §2.2, §4.1): each repo's head on
    /// `FETCH_WORKERS` workers (D53), `bases` naming an explicit `--base`,
    /// `label` the holder a due fetch's lock take shows (`new`, `add`). All
    /// workers are joined first. A refusal is certified replay-safe
    /// (`detail.retry_safe: true`) only when every repo that failed failed
    /// with `Busy` `lock_wait`: the phase wrote nothing but fetch records
    /// and tracking refs. Any other failure is returned instead, uncertified.
    pub(crate) fn head_phase(
        &self,
        members: &[RepoName],
        bases: &BTreeMap<RepoName, String>,
        label: &str,
    ) -> Result<Vec<(RepoName, Head)>> {
        dispatch::each_repo_all(
            dispatch::FETCH_WORKERS,
            members,
            &|r| self.seams.hit("head", Some(r)),
            &|r| self.head_at(r, bases.get(r).map(String::as_str), label),
        )
        .map_err(certify_head)
    }

    /// One repo's head (new-lock §2.2). Without `rev`: a fresh fetch (D53)
    /// reads the release-point snapshot without the lock; a due fetch tries
    /// the lock without waiting and runs today's fetch under it, and when
    /// the lock is held uses the snapshot with a `FetchSkipped` warning. An
    /// explicit `rev`, a snapshot that is not valid and a tracking ref never
    /// fetched take the lock with the bounded wait, as before.
    fn head_at(&self, repo: &RepoName, rev: Option<&str>, label: &str) -> Result<Head> {
        let cfg = self.repo_cfg(repo)?;
        let git = self.git(repo)?;
        let fresh = self.fetch_is_fresh(repo);
        let mut warning = None;
        // `Some(tip)`: settled without the bounded take (`tip` may be None:
        // no tracking ref under the lock); `None`: take the lock below.
        let unlocked: Option<Option<CommitOid>> = match rev {
            Some(_) => None,
            None if fresh => self.snapshot_tip(repo, cfg, git)?.map(Some),
            None => {
                let mut fetched_at = None;
                let mut out = None;
                let tried = self.locks.try_write_as(repo, label, &mut || {
                    out = Some(self.head_locked(
                        repo,
                        cfg,
                        git,
                        false,
                        None,
                        &mut fetched_at,
                        &mut warning,
                    )?);
                    Ok(())
                });
                match tried {
                    Ok(r) => {
                        r?;
                        self.note_fetch(repo, fetched_at);
                        out
                    }
                    Err(e) if is_lock_wait(&e) => {
                        let tip = self.snapshot_tip(repo, cfg, git)?;
                        if tip.is_some() {
                            warning = Some(self.fetch_skipped(repo, &e));
                        }
                        tip.map(Some)
                    }
                    Err(e) => return Err(e),
                }
            }
        };
        let head = match unlocked {
            Some(head) => head,
            None => {
                let mut fetched_at = None;
                let head = self.with_lock(repo, || {
                    self.head_locked(repo, cfg, git, fresh, rev, &mut fetched_at, &mut warning)
                })?;
                self.note_fetch(repo, fetched_at);
                head
            }
        };
        let Some(head) = head else {
            return Err(StrataError::new(
                Code::NoSuchBranch,
                format!(
                    "repo {repo} has no main tip for origin/{}",
                    cfg.default_branch
                ),
            )
            .with_detail(
                json!({ "repo": repo.as_str(), "remote": "origin", "branch": cfg.default_branch }),
            ));
        };
        let tree = git.tree_of(&head)?;
        Ok((head, tree, warning))
    }

    /// new-lock §2.2: `repo`'s main tip from its release-point snapshot,
    /// read without the lock. `None` when there is no valid snapshot or
    /// origin was never fetched (the caller takes the lock as before). The
    /// shutdown and fence checks of the skipped take run first (§2.4a).
    fn snapshot_tip(
        &self,
        repo: &RepoName,
        cfg: &strata_types::RepoConfig,
        git: &strata_gitio::Git,
    ) -> Result<Option<CommitOid>> {
        let Some(snap) = self.locks.ref_snapshot(repo) else {
            return Ok(None);
        };
        if !snap.valid || snap.origin.is_none() {
            return Ok(None);
        }
        self.refuse_if_shut_down()?;
        self.locks.check_fence(std::slice::from_ref(repo))?;
        strata_deps::main_tip_of(cfg, git, &snap)
    }

    /// The `FetchSkipped` warning for `repo`, from the try's `lock_wait`.
    fn fetch_skipped(&self, repo: &RepoName, busy: &StrataError) -> NewWarning {
        let text = |k: &str| {
            busy.detail
                .as_ref()
                .and_then(|d| d.get(k))
                .and_then(|v| v.as_str())
                .map(str::to_owned)
        };
        NewWarning::FetchSkipped {
            repo: repo.clone(),
            holder: text("holder"),
            holder_session: text("holder_session").and_then(|s| SessionId::try_from(s).ok()),
            last_fetch_at: self
                .store
                .repo_fetch(repo)
                .ok()
                .flatten()
                .and_then(|f| f.ok_at),
        }
    }

    /// D53: when `new`/`add` last fetched `repo` successfully.
    fn note_fetch(&self, repo: &RepoName, fetched_at: Option<std::time::Instant>) {
        if let Some(t) = fetched_at {
            self.fetched
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(repo.clone(), t);
        }
    }

    /// The head step's critical section under `repo`'s write lock, as
    /// before new-lock: the fetch unless `fresh`, the main tip, and an
    /// explicit `rev` judged against that tip.
    #[allow(clippy::too_many_arguments)]
    fn head_locked(
        &self,
        repo: &RepoName,
        cfg: &strata_types::RepoConfig,
        git: &strata_gitio::Git,
        fresh: bool,
        rev: Option<&str>,
        fetched_at: &mut Option<std::time::Instant>,
        warning: &mut Option<NewWarning>,
    ) -> Result<Option<CommitOid>> {
        if !fresh {
            let t = std::time::Instant::now();
            let fetched = git.fetch("origin", &cfg.default_branch);
            let _ = self.store.record_fetch(
                repo,
                fetched.is_ok(),
                fetched.as_ref().err().map(|e| e.message.as_str()),
                SystemTime::now(),
            );
            fetched?;
            *fetched_at = Some(t);
        }
        let tip = strata_deps::main_tip(cfg, git)?;
        let (Some(rev), Some(tip)) = (rev, tip.as_ref()) else {
            return Ok(tip);
        };
        let oid = git.resolve_rev(rev)?.ok_or_else(|| {
            StrataError::new(Code::NoSuchCommit, format!("no local commit {rev}"))
                .with_detail(json!({"reason":"base_rev", "repo":repo, "rev":rev}))
        })?;
        if !git.is_ancestor(tip, &oid)? {
            let behind = git.is_ancestor(&oid, tip)?;
            let commits = git.history_between(tip, &oid, 20)?;
            let chain = strata_deps::publish_chain(git, &cfg.publish.branch)?;
            let chain_tip = cfg.pin_unpushed
                && cfg.publish.branch == cfg.default_branch
                && chain.as_ref().is_some_and(|c| {
                    c.state == strata_deps::ChainState::Leads && c.top.as_ref() == Some(tip)
                });
            let tip_ref = if chain_tip {
                format!("refs/strata/publish/{}", cfg.publish.branch)
            } else {
                format!("origin/{}", cfg.default_branch)
            };
            let fix = if behind {
                format!("git-strata new --repo {repo}")
            } else {
                format!(
                    "ask the human: {}rebase {rev} onto main_tip {tip} ({tip_ref}) in the main checkout, then rerun new --base",
                    if chain_tip {
                        format!("push the publish chain with git-strata push {repo} first; ")
                    } else {
                        String::new()
                    }
                )
            };
            return Err(StrataError::new(Code::InvalidInput, format!("base {rev} does not descend from main_tip {tip} ({tip_ref})"))
                    .with_detail(json!({"reason":if behind {"base_behind_main"} else {"base_diverged_from_main"}, "repo":repo, "rev":rev,
                        "main":tip,"main_ref":tip_ref,"base_only":commits.iter().map(|c| json!({"head":c.oid,"subject":c.subject})).collect::<Vec<_>>(),"fix":fix})));
        }
        let ahead = git.count_between(tip, &oid, 1000)?;
        if ahead > 0 {
            *warning = Some(NewWarning::BaseAheadOfMain {
                repo: repo.clone(),
                rev: rev.to_string(),
                head: oid.clone(),
                main: tip.clone(),
                ahead,
                commits: git
                    .history_between(tip, &oid, 20)?
                    .iter()
                    .map(|c| json!({"head":c.oid,"subject":c.subject}))
                    .collect(),
            });
        }
        Ok(Some(oid))
    }
}

/// One repo's result of the head step: the head, its tree, and the warning
/// the step raised (a skipped fetch, new-lock §2.2).
pub(crate) type Head = (CommitOid, TreeOid, Option<NewWarning>);

/// new-lock §4.1 (ii): `errors` of the head phase, in repo order. When
/// every one is `Busy` `lock_wait` the first is returned with
/// `detail.retry_safe: true`; otherwise the first other error, as it is.
pub(crate) fn certify_head(errors: Vec<StrataError>) -> StrataError {
    let terminal = errors.iter().position(|e| !is_lock_wait(e));
    let mut errors = errors.into_iter();
    match terminal {
        Some(i) => errors.nth(i).expect("a failed repo"),
        None => {
            let mut e = errors.next().expect("a failed repo");
            if let Some(serde_json::Value::Object(m)) = &mut e.detail {
                m.insert("retry_safe".into(), json!(true));
            }
            e
        }
    }
}

/// `Busy` with `detail.reason` `lock_wait`: a bounded wait for a lock or
/// a session queue that expired before its callback ran.
pub(crate) fn is_lock_wait(e: &StrataError) -> bool {
    e.code == Code::Busy
        && e.detail
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(|v| v.as_str())
            == Some("lock_wait")
}

/// This release accepts local revisions only, not per-session publish lines.
pub fn validate_base_rev(rev: &str) -> Result<()> {
    if rev.is_empty()
        || rev.len() > 256
        || rev.starts_with('-')
        || rev.contains(['\0', '\n', '\r'])
        || rev.starts_with("origin/")
        || rev.starts_with("refs/remotes/")
        || rev.starts_with("refs/strata/remotes/")
    {
        return Err(StrataError::new(Code::InvalidInput, "--base needs a local revision of 1..=256 bytes without control characters or a leading '-'")
            .with_detail(json!({"reason":"base_rev"})));
    }
    Ok(())
}

/// D56: the error of a `new` or `fork` that failed and was rolled back. Nothing of
/// the session is left, so the code is the cause's, not `Unknown`, except:
/// a git timeout is `Busy` (`git_timeout`: the volume stalled, or a macOS
/// permission prompt is waiting) and a refused access is `ReadOnly`
/// (`tcc_denied`).
fn rolled_back_error(
    op: SceneOp,
    m: &SessionManifest,
    phase: &str,
    repo: Option<&RepoName>,
    e: &StrataError,
    not_owned: &[PathBuf],
) -> StrataError {
    let cause = crate::scene::cause_of(e);
    let (code, reason, hint) = if has_reason(&cause, "timeout") {
        (
            Code::Busy,
            "git_timeout".to_string(),
            Some(
                "git timed out: the data volume stalled (a large clone, Time Machine, Spotlight) or a macOS \
                 permission prompt for git-stratad is waiting (System Settings > Privacy & Security); retry",
            ),
        )
    } else if denied(&cause) {
        (
            Code::ReadOnly,
            "tcc_denied".to_string(),
            Some(
                "macOS refused access (TCC): allow git-stratad under Privacy & Security \
                 (Files and Folders > Removable Volumes, or Full Disk Access); retry",
            ),
        )
    } else {
        let r = e
            .detail
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(|v| v.as_str())
            .unwrap_or("rolled_back");
        (e.code, r.to_string(), None)
    };
    let mut d = serde_json::Map::new();
    d.insert("reason".into(), json!(reason));
    d.insert("op".into(), json!(op.as_str()));
    d.insert("session".into(), json!(m.id.as_str()));
    d.insert("phase".into(), json!(phase));
    if let Some(r) = repo {
        d.insert("repo".into(), json!(r.as_str()));
    }
    d.insert("rolled_back".into(), json!(true));
    if let Some(h) = hint {
        d.insert("hint".into(), json!(h));
    }
    d.insert("cause".into(), cause);
    if !not_owned.is_empty() {
        d.insert("not_owned".into(), json!(not_owned));
    }
    let at = match repo {
        Some(r) => format!("{phase} of {r}"),
        None => phase.to_string(),
    };
    let kept = if not_owned.is_empty() {
        "nothing kept".to_string()
    } else {
        format!(
            "left in place (not created by this {}; the orphan sweep takes it): {}",
            op.as_str(),
            not_owned
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    StrataError::new(
        code,
        format!(
            "{} {}: {at} failed: {}; rolled back, {kept}",
            op.as_str(),
            m.id,
            e.message
        ),
    )
    .with_detail(serde_json::Value::Object(d))
}

/// Whether `v` or any error nested in it carries `"reason": want`.
fn has_reason(v: &serde_json::Value, want: &str) -> bool {
    match v {
        serde_json::Value::Object(m) => {
            m.get("reason").and_then(|r| r.as_str()) == Some(want)
                || m.values().any(|x| has_reason(x, want))
        }
        serde_json::Value::Array(a) => a.iter().any(|x| has_reason(x, want)),
        _ => false,
    }
}

/// EPERM anywhere in the cause, or git's "Operation not permitted": what a
/// TCC refusal looks like from here.
fn denied(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Object(m) => {
            m.get("errno").and_then(|e| e.as_i64()) == Some(i64::from(libc::EPERM))
                || m.get("stderr")
                    .and_then(|s| s.as_str())
                    .is_some_and(|s| s.contains("Operation not permitted"))
                || m.values().any(denied)
        }
        serde_json::Value::Array(a) => a.iter().any(denied),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shapes gitio gives: a timeout (`reason: timeout`), possibly
    /// wrapped by `as_unknown`, and git's EPERM stderr.
    #[test]
    fn rolled_back_cause_classification() {
        let timeout = StrataError::new(Code::Unknown, "git init timed out")
            .with_detail(json!({ "reason": "timeout", "args": ["init", "--bare"], "stderr": "" }));
        let wrapped = StrataError::new(Code::Unknown, "shadow")
            .with_detail(json!({ "code": "Unknown", "message": "git init timed out", "detail": { "reason": "timeout" } }));
        let tcc = StrataError::new(Code::Unknown, "git init failed")
            .with_detail(json!({ "stderr": "fatal: cannot mkdir x: Operation not permitted" }));
        let eperm =
            StrataError::new(Code::ReadOnly, "clone").with_detail(json!({ "errno": libc::EPERM }));
        let other =
            StrataError::new(Code::Unknown, "full").with_detail(json!({ "errno": libc::ENOSPC }));
        assert!(has_reason(&cause_of(&timeout), "timeout"));
        assert!(has_reason(&cause_of(&wrapped), "timeout"));
        assert!(!has_reason(&cause_of(&tcc), "timeout"));
        assert!(denied(&cause_of(&tcc)));
        assert!(denied(&cause_of(&eperm)));
        assert!(!denied(&cause_of(&other)));
        assert!(!denied(&cause_of(&timeout)));
    }
}
