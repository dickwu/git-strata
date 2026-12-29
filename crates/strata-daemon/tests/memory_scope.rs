//! Project memory selects only live, tracked participants. The lookup
//! callback stands in for a vault read, before any storage format exists.
mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use serde_json::json;
use strata_daemon::Result;
use strata_daemon::fetch_after::shadow_dir;
use strata_daemon::memory::{self, Binding};
use strata_daemon::startup::{self, Core, Daemon};
use strata_gitio::Git;
use strata_session::{Layout, catalog::content_hash};
use strata_store::Lifecycle;
use strata_types::{Code, CommitOid, RepoName, SessionId, StrataError};
use support::*;

fn prepare_with_opener(
    fx: &Dfx,
    after_open: impl Fn(&Path, &Git) + Clone + Send + Sync + 'static,
) -> Core {
    fx.seed_pins();
    let opts = fx.options();
    let fixture = opts.fixture.clone().unwrap();
    startup::prepare(opts, fx.confirmer(vec![]).0, &move |path| {
        let git = fixture.open_git(path)?;
        after_open(path, &git);
        Ok(git)
    })
    .unwrap()
}

fn session(d: &Daemon<'_>, ticket: &str, names: &[&str], layout: Layout) -> SessionId {
    let _pin = d.core.admit();
    let repos: Vec<_> = names.iter().map(|name| repo_name(name)).collect();
    d.sessions
        .new_with(Some(ticket), &repos, layout)
        .unwrap()
        .manifest
        .id
}

fn bindings(core: &Core, id: &SessionId) -> BTreeMap<RepoName, Result<Binding>> {
    memory::read(core, id, None, None, |_, binding| binding.clone()).unwrap()
}

fn refused(error: &StrataError, code: Code, why: &str) {
    assert_eq!((error.code, reason(error)), (code, Some(why)));
    assert_eq!(error.detail, Some(json!({"reason": why})));
}

fn no_lookup(
    core: &Core,
    id: &SessionId,
    cwd: Option<&Path>,
    repo: Option<&RepoName>,
) -> StrataError {
    memory::read(core, id, cwd, repo, |_, _| panic!("out-of-scope lookup")).unwrap_err()
}

#[test]
fn same_origin_has_independent_keys_and_remote_changes_leave_them_alone() {
    let mut fx = Dfx::new();
    let clone = fx.sb.path("other");
    fx.sb
        .git(&fx.sb.root, &["clone", "-q", "tool-origin.git", "other"]);
    fx.config
        .repos
        .insert(repo_name("other"), fx.sb.config(&clone));
    fx.write_config();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let id = session(&d, "both", &["tool", "other"], Layout::Only);
    let before = bindings(&core, &id);
    let tool = repo_name("tool");
    let other = repo_name("other");
    let key = before[&tool].as_ref().unwrap().key();
    assert_ne!(key, before[&other].as_ref().unwrap().key());
    let path = core.gits[&tool].repo_id();
    let raw = path.get().as_os_str().as_bytes();
    let mut framed = b"\0\0\0\0\0\0\0\x0ememory.repo.v1".to_vec();
    framed.extend_from_slice(&(raw.len() as u64).to_be_bytes());
    framed.extend_from_slice(raw);
    assert_eq!(key, content_hash(&framed));
    assert_eq!(key.len(), 64);
    fx.sb.git(
        &fx.main("tool"),
        &["remote", "set-url", "origin", "local-marker"],
    );
    assert_eq!(bindings(&core, &id), before);
    assert!(!fx.config.paths.root.join("memory").exists());
}

#[test]
fn cwd_selects_all_tracked_repos_and_filters_before_lookup() {
    let mut fx = Dfx::with(&["web", "api", "docs"]);
    let api = repo_name("api");
    let web = repo_name("web");
    let docs = repo_name("docs");
    fx.config
        .repos
        .get_mut(&web)
        .unwrap()
        .check_siblings
        .push(docs.clone());
    fx.write_config();
    let probes = Arc::new(Mutex::new(BTreeSet::new()));
    let observed = probes.clone();
    let core = prepare_with_opener(&fx, move |path, _| {
        observed.lock().unwrap().insert(path.to_owned());
    });
    let take_probes = || std::mem::take(&mut *probes.lock().unwrap());
    let d = Daemon::start(&core).unwrap();
    let id = session(&d, "one", &["web", "api"], Layout::Siblings);
    let root = &fx.config.paths.root;
    let cwd = ws(&core, &id, "web").join("src");
    let dirs = directories(root);
    take_probes();
    let selected = memory::select(&core.store, &cwd, None).unwrap();
    assert_eq!(selected.session, id);
    assert_eq!(selected.cwd.as_deref(), Some(cwd.as_path()));
    let mut opened = Vec::new();
    let rows = memory::read(&core, &id, Some(&cwd), None, |name, _| {
        opened.push(name.clone())
    })
    .unwrap();
    assert_eq!(opened, [api.clone(), web.clone()]);
    assert_eq!(rows.len(), 2);
    assert_eq!(
        take_probes(),
        BTreeSet::from([fx.main("api"), fx.main("web")])
    );
    opened.clear();
    let rows = memory::read(&core, &id, Some(&cwd), Some(&api), |name, _| {
        opened.push(name.clone())
    })
    .unwrap();
    assert_eq!(opened, [api]);
    assert_eq!(rows.len(), 1);
    assert_eq!(take_probes(), BTreeSet::from([fx.main("api")]));
    let denied = no_lookup(&core, &id, None, Some(&docs));
    refused(&denied, Code::InvalidInput, "memory_scope");
    assert_eq!(
        denied,
        no_lookup(&core, &id, None, Some(&repo_name("absent")))
    );
    let untracked = ws(&core, &id, "docs");
    assert_eq!(denied, no_lookup(&core, &id, Some(&untracked), Some(&web)));
    assert_eq!(
        denied,
        memory::select(&core.store, &untracked, Some("one")).unwrap_err()
    );
    assert!(take_probes().is_empty());
    assert_eq!(directories(root), dirs);
    assert!(!root.join("memory").exists());
}

#[test]
fn only_an_unambiguous_live_session_can_supply_the_id() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let first = session(&d, "same-ticket", &["tool"], Layout::Only);
    let cwd = ws(&core, &first, "tool");
    let outside = fx.main("tool");
    let select = |path: &Path, selector: Option<&str>| memory::select(&core.store, path, selector);
    refused(
        &select(&outside, None).unwrap_err(),
        Code::NoSuchSession,
        "memory_session",
    );
    let named = select(&outside, Some("same-ticket")).unwrap();
    assert_eq!(named.session, first);
    assert_eq!(named.cwd, None);
    assert_eq!(select(&cwd, Some("same-ticket")).unwrap().session, first);
    let second = session(&d, "same-ticket", &["tool"], Layout::Only);
    let err = select(&outside, Some("same-ticket")).unwrap_err();
    refused(&err, Code::AmbiguousMatch, "memory_session");
    assert!(!err.message.contains("same-ticket"));
    assert_eq!(
        select(&outside, Some(first.as_str())).unwrap().session,
        first
    );
    assert_eq!(select(&cwd, None).unwrap().session, first);
    let conflicting = select(&cwd, Some(second.as_str())).unwrap_err();
    refused(&conflicting, Code::InvalidInput, "memory_scope");
    assert_eq!(no_lookup(&core, &second, Some(&cwd), None), conflicting);
    assert_eq!(no_lookup(&core, &first, Some(&outside), None), conflicting);
    assert_eq!(
        select(cwd.parent().unwrap(), Some(first.as_str())).unwrap_err(),
        conflicting
    );
    let stale = cwd.with_file_name(".strata-tmp-move-tool-2");
    fs::create_dir(&stale).unwrap();
    let err = select(&stale, Some(second.as_str())).unwrap_err();
    refused(&err, Code::NoSuchSession, "stale_cwd");
    assert_eq!(no_lookup(&core, &first, Some(&stale), None), err);
    assert!(!err.message.contains(first.as_str()));
    symlink(ws(&core, &second, "tool"), cwd.join("other")).unwrap();
    assert_eq!(select(&cwd.join("other"), None).unwrap_err(), conflicting);
    let alias = fx.sb.path("caller");
    symlink(&cwd, &alias).unwrap();
    let err = memory::read(&core, &first, Some(&alias), None, |_, _| {
        fs::remove_file(&alias).unwrap();
        symlink(ws(&core, &second, "tool"), &alias).unwrap();
    })
    .unwrap_err();
    refused(&err, Code::Drift, "memory_changed");
    assert!(!fx.config.paths.root.join("memory").exists());
}

#[test]
fn adding_to_the_parent_invalidates_the_read_and_does_not_expand_a_fork() {
    let fx = Dfx::with(&["tool", "front"]);
    let core = fx.prepare().unwrap();
    snap::with_server(&core, |d, _, server| {
        let parent = session(d, "parent", &["tool"], Layout::Only);
        let before = bindings(&core, &parent);
        let snapshot = snap::create(server, &parent);
        let made = snap::ok(snap::call(server, "fork", snap::one(&snapshot)));
        let fork: SessionId = serde_json::from_value(made["manifest"]["id"].clone()).unwrap();
        assert_eq!(bindings(&core, &fork), before);
        let tool = repo_name("tool");
        let front = repo_name("front");
        let err = memory::read(&core, &parent, None, Some(&tool), |_, _| {
            snap::ok(snap::call(
                server,
                "add",
                json!({"session":parent, "repos":["front"]}),
            ));
        })
        .unwrap_err();
        refused(&err, Code::Drift, "memory_changed");
        let after = bindings(&core, &parent);
        assert_eq!(after.len(), 2);
        assert!(after[&front].is_ok());
        assert_eq!(after[&tool], before[&tool]);
        assert_eq!(bindings(&core, &fork), before);
        refused(
            &no_lookup(&core, &fork, None, Some(&front)),
            Code::InvalidInput,
            "memory_scope",
        );
        assert!(!fx.config.paths.root.join("memory").exists());
    });
}

#[test]
fn a_session_leaving_active_discards_the_read_even_while_the_workspace_exists() {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let id = session(&d, "closing", &["tool"], Layout::Only);
    let cwd = ws(&core, &id, "tool");
    let transition = |from, to| {
        assert!(
            core.store
                .set_lifecycle(&id, from, to, None, SystemTime::now())
                .unwrap()
        );
    };
    let err = memory::read(&core, &id, Some(&cwd), None, |_, _| {
        transition(Lifecycle::Active, Lifecycle::Removing);
    })
    .unwrap_err();
    refused(&err, Code::Drift, "memory_changed");
    assert!(cwd.is_dir());
    refused(
        &no_lookup(&core, &id, None, None),
        Code::NoSuchSession,
        "memory_session",
    );
    transition(Lifecycle::Removing, Lifecycle::Removed);
    refused(
        &no_lookup(&core, &id, None, None),
        Code::NoSuchSession,
        "memory_session",
    );
    let other = session(&d, "other", &["tool"], Layout::Only);
    let err = memory::select(&core.store, &cwd, Some(other.as_str())).unwrap_err();
    refused(&err, Code::InvalidInput, "memory_scope");
}

#[test]
fn a_workspace_move_discards_a_read_even_when_the_moved_repo_is_filtered_out() {
    let fx = Dfx::with(&["tool", "api"]);
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let id = session(&d, "moving", &["tool", "api"], Layout::Only);
    let before = bindings(&core, &id);
    let tool = repo_name("tool");
    let cwd = ws(&core, &id, "tool");
    let head =
        CommitOid::try_from(fx.sb.commit(&fx.main("tool"), &[("next", b"next")], "next")).unwrap();
    let err = memory::read(
        &core,
        &id,
        Some(&cwd),
        Some(&repo_name("api")),
        |name, _| {
            assert_eq!(name.as_str(), "api");
            let base = d.sessions.ensure_base(&tool, &head).unwrap();
            core.locks
                .with_repo(&tool, || {
                    d.sessions
                        .move_workspace(&id, &core.gits[&tool].repo_id(), base, head.clone())
                })
                .unwrap();
        },
    )
    .unwrap_err();
    refused(&err, Code::Drift, "memory_changed");
    assert_eq!(bindings(&core, &id), before);
}

fn directories(root: &Path) -> BTreeSet<PathBuf> {
    let mut dirs = BTreeSet::new();
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            dirs.insert(entry.path());
            dirs.extend(directories(&entry.path()));
        }
    }
    dirs
}

#[test]
fn missing_or_foreign_shadows_and_wrong_generation_gitfiles_are_never_repaired() {
    let fx = Dfx::with(&["api", "tool"]);
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let id = session(&d, "damaged", &["api", "tool"], Layout::Only);
    let root = &fx.config.paths.root;
    let api = repo_name("api");
    let tool = repo_name("tool");
    let check = || {
        let dirs = directories(root);
        let mut opened = Vec::new();
        let rows =
            memory::read(&core, &id, None, None, |name, _| opened.push(name.clone())).unwrap();
        assert_eq!(opened, [api.clone()]);
        assert_eq!(rows.len(), 2);
        assert!(rows[&api].is_ok());
        refused(
            rows[&tool].as_ref().unwrap_err(),
            Code::Drift,
            "memory_identity",
        );
        assert_eq!(directories(root), dirs);
        assert!(!root.join("memory").exists());
    };
    let shadow = shadow_dir(root, &id, &tool);
    let saved = fx.sb.path("saved");
    fs::rename(&shadow, &saved).unwrap();
    check();
    assert!(!shadow.exists());
    symlink(&saved, &shadow).unwrap();
    check();
    fs::remove_file(&shadow).unwrap();
    fs::rename(&saved, &shadow).unwrap();
    let alternates = shadow.join("objects/info/alternates");
    let original = fs::read(&alternates).unwrap();
    let foreign = format!("{}/objects\n", core.gits[&api].common_dir().display());
    fs::write(&alternates, &foreign).unwrap();
    check();
    assert_eq!(fs::read_to_string(&alternates).unwrap(), foreign);
    fs::write(&alternates, original).unwrap();
    let gitfile = ws(&core, &id, "tool").join(".git");
    let wrong = format!("gitdir: {}/worktrees/2\n", shadow.display());
    fs::write(&gitfile, &wrong).unwrap();
    check();
    assert_eq!(fs::read_to_string(&gitfile).unwrap(), wrong);
    fs::remove_file(&gitfile).unwrap();
    check();
    assert!(!gitfile.exists());
}

fn point_at(checkout: &Path, common: &Path) {
    fs::write(
        checkout.join(".git"),
        format!("gitdir: {}\n", common.display()),
    )
    .unwrap();
}

#[test]
fn aliases_of_one_common_directory_are_refused_at_startup_and_hot_add() {
    let mut fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let alias = fx.sb.path("alias");
    fs::create_dir(&alias).unwrap();
    let tool = &core.gits[&repo_name("tool")];
    point_at(&alias, tool.common_dir());
    assert_eq!(fx.sb.open(&alias).repo_id(), tool.repo_id());
    fx.config
        .repos
        .insert(repo_name("alias"), fx.sb.config(&alias));
    fx.write_config();
    let report = core.reload_for_test();
    assert_eq!(report.outcome, "rejected");
    assert_eq!(report.reasons[0]["detail"]["reason"], "repo_id");
    assert_eq!(core.catalog.current().gits.len(), 1);
    core.close().unwrap();
    let error = fx
        .prepare()
        .err()
        .expect("two names for one common directory");
    assert_eq!(error.code, Code::NameTaken);
    assert_eq!(reason(&error), Some("repo_id"));
    assert!(!fx.config.paths.root.join("memory").exists());
}

#[test]
fn checkout_must_still_resolve_to_the_applied_common_directory() {
    let mut fx = Dfx::new();
    let tool = repo_name("tool");
    let original = fx.main("tool").join(".git");
    let other = fx.sb.init_project("other").join(".git");
    let checkout = fx.sb.path("separate/tool");
    fs::create_dir_all(&checkout).unwrap();
    point_at(&checkout, &original);
    fx.config.repos.get_mut(&tool).unwrap().path = checkout.clone();
    fx.write_config();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let id = session(&d, "checkout", &["tool"], Layout::Only);
    let before = bindings(&core, &id);
    assert!(before[&tool].is_ok());
    let err = memory::read(&core, &id, None, None, |_, _| point_at(&checkout, &other)).unwrap_err();
    refused(&err, Code::Drift, "memory_identity");
    assert!(original.is_dir());
    let rows = memory::read(&core, &id, None, None, |_, _| panic!("retargeted checkout")).unwrap();
    refused(
        rows[&tool].as_ref().unwrap_err(),
        Code::Drift,
        "memory_identity",
    );
    point_at(&checkout, &original);
    assert_eq!(bindings(&core, &id), before);
    drop(d);
    core.close().unwrap();

    // Switch back to the original checkout. The common directory never moved.
    fx.config.repos.get_mut(&tool).unwrap().path = fx.sb.path("tool");
    fx.write_config();
    let core = fx.prepare().unwrap();
    let _d = Daemon::start(&core).unwrap();
    assert_eq!(bindings(&core, &id), before);
}

#[test]
fn reusing_a_name_for_another_clone_cannot_retarget_the_old_session() {
    let mut fx = Dfx::new();
    let tool = repo_name("tool");
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let id = session(&d, "old", &["tool"], Layout::Only);
    let old = bindings(&core, &id);
    drop(d);
    core.close().unwrap();

    fx.sb
        .git(&fx.sb.root, &["clone", "-q", "tool-origin.git", "new/tool"]);
    fx.config.repos.get_mut(&tool).unwrap().path = fx.sb.path("new/tool");
    fx.write_config();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let stale = memory::read(&core, &id, None, None, |_, _| panic!("substitute clone")).unwrap();
    refused(
        stale[&tool].as_ref().unwrap_err(),
        Code::Drift,
        "memory_identity",
    );
    let fresh = session(&d, "fresh", &["tool"], Layout::Only);
    let new = bindings(&core, &fresh);
    assert_ne!(
        old[&tool].as_ref().unwrap().key(),
        new[&tool].as_ref().unwrap().key()
    );
}

#[test]
fn a_missing_initial_guard_affects_only_one_member_and_is_not_relearned_on_reload() {
    let mut fx = Dfx::with(&["api", "tool"]);
    let checkout = fx.main("tool");
    let saved = fx.sb.path("parked");
    let once = Arc::new(AtomicBool::new(true));
    let core = prepare_with_opener(&fx, move |path, git| {
        if path == checkout && once.swap(false, Ordering::SeqCst) {
            fs::rename(git.common_dir(), &saved).unwrap();
        }
    });
    fs::rename(fx.sb.path("parked"), fx.main("tool").join(".git")).unwrap();
    let d = Daemon::start(&core).unwrap();
    let id = session(&d, "partial", &["api", "tool"], Layout::Only);
    let check = || {
        let rows = memory::read(&core, &id, None, None, |name, _| {
            assert_eq!(name.as_str(), "api")
        })
        .unwrap();
        assert!(rows[&repo_name("api")].is_ok());
        refused(
            rows[&repo_name("tool")].as_ref().unwrap_err(),
            Code::Drift,
            "memory_identity",
        );
    };
    check();
    fx.config
        .repos
        .get_mut(&repo_name("api"))
        .unwrap()
        .deploy_on_push = true;
    fx.write_config();
    assert_eq!(core.reload_for_test().outcome, "applied");
    check();
    assert!(!fx.config.paths.root.join("memory").exists());
}

#[test]
fn moving_the_common_directory_changes_the_key_even_with_the_same_registration() {
    let mut fx = Dfx::new();
    let tool = repo_name("tool");
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let id = session(&d, "first", &["tool"], Layout::Only);
    let before = bindings(&core, &id);
    fs::create_dir(fx.sb.path("moved")).unwrap();
    let moved = fx.sb.path("moved/tool");
    fs::rename(fx.main("tool"), &moved).unwrap();
    refused(
        bindings(&core, &id)[&tool].as_ref().unwrap_err(),
        Code::Drift,
        "memory_identity",
    );
    fx.config.repos.get_mut(&tool).unwrap().path = moved;
    fx.write_config();
    assert_eq!(core.reload_for_test().outcome, "rejected");
    drop(d);
    core.close().unwrap();

    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let new = session(&d, "new", &["tool"], Layout::Only);
    let after = bindings(&core, &new);
    assert_ne!(
        before[&tool].as_ref().unwrap().key(),
        after[&tool].as_ref().unwrap().key()
    );
    refused(
        bindings(&core, &id)[&tool].as_ref().unwrap_err(),
        Code::Drift,
        "memory_identity",
    );
    assert!(!fx.config.paths.root.join("memory").exists());
}

#[test]
fn replacement_at_the_same_path_is_not_adopted_by_reload() {
    let mut fx = Dfx::new();
    let tool = repo_name("tool");
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let id = session(&d, "first", &["tool"], Layout::Only);
    let before = bindings(&core, &id);
    let old = before[&tool].as_ref().unwrap();
    fs::rename(fx.main("tool"), fx.sb.path("saved")).unwrap();
    fx.sb
        .git(&fx.sb.root, &["clone", "-q", "tool-origin.git", "tool"]);
    assert_eq!(
        fx.sb.open(&fx.main("tool")).repo_id(),
        core.gits[&tool].repo_id()
    );
    let check = || {
        let rows = memory::read(&core, &id, None, None, |_, _| {
            panic!("replacement reached lookup")
        })
        .unwrap();
        refused(
            rows[&tool].as_ref().unwrap_err(),
            Code::Drift,
            "memory_identity",
        );
    };
    check();
    fx.config.repos.get_mut(&tool).unwrap().deploy_on_push = true;
    fx.write_config();
    assert_eq!(core.reload_for_test().outcome, "applied");
    check();
    drop(d);
    core.close().unwrap();

    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let fresh = session(&d, "second", &["tool"], Layout::Only);
    let after = bindings(&core, &fresh);
    let new = after[&tool].as_ref().unwrap();
    assert_eq!(old.key(), new.key());
    assert_ne!(old, new, "the same key needs a different directory guard");
    assert!(!fx.config.paths.root.join("memory").exists());
}

#[test]
fn a_catalog_change_discards_rows_and_a_hot_add_gets_its_own_binding() {
    let mut fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let d = Daemon::start(&core).unwrap();
    let id = session(&d, "initial", &["tool"], Layout::Only);
    let before = bindings(&core, &id);
    let pin = core.admit();
    let front = fx.sb.init_project("front");
    fx.sb.bare_origin(&front);
    fx.config
        .repos
        .insert(repo_name("front"), fx.sb.config(&front));
    fx.write_config();
    let error = memory::read(&core, &id, None, None, |_, _| {
        assert_eq!(core.reload_for_test().outcome, "applied");
    })
    .unwrap_err();
    refused(&error, Code::Drift, "memory_changed");
    assert_eq!(error, no_lookup(&core, &id, None, None));
    drop(pin);
    assert_eq!(bindings(&core, &id), before);
    let added = session(&d, "later", &["front"], Layout::Only);
    let rows = bindings(&core, &added);
    assert_eq!(rows.len(), 1);
    assert!(rows[&repo_name("front")].is_ok());
    assert!(!fx.config.paths.root.join("memory").exists());
}
