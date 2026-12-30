//! Atomic per-repo project memory. All observations and stores are synthetic.
mod support;

use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::json;
use strata_daemon::Result;
use strata_daemon::memory::{
    self, Binding,
    format::{self, Edition, Evidence, Outcome, Projection},
    retention,
    vault::{self, Step},
};
use strata_daemon::startup::{Core, Daemon};
use strata_session::Layout;
use strata_types::{Code, PlanId, RepoName, StrataError};
use support::*;

struct Member {
    name: RepoName,
    binding: Binding,
    path: PathBuf,
}

fn members(core: &Core, repos: &[&str]) -> Vec<Member> {
    let daemon = Daemon::start(core).unwrap();
    let _pin = core.admit();
    let names: Vec<_> = repos.iter().map(|name| repo_name(name)).collect();
    let id = daemon
        .sessions
        .new_with(Some("vault"), &names, Layout::Only)
        .unwrap()
        .manifest
        .id;
    let bindings = memory::read(core, &id, None, None, |_, b| b.clone()).unwrap();
    names
        .into_iter()
        .map(|name| {
            let binding = bindings[&name].as_ref().unwrap().clone();
            let path = core
                .store
                .root()
                .join("memory/v1/repos")
                .join(binding.key());
            Member {
                name,
                binding,
                path,
            }
        })
        .collect()
}

fn fixture() -> (Dfx, Core, Member) {
    let fx = Dfx::new();
    let core = fx.prepare().unwrap();
    let repo = members(&core, &["tool"]).pop().unwrap();
    (fx, core, repo)
}

impl Member {
    fn entry(&self, n: u16) -> Projection {
        self.at(n, n.into())
    }

    fn at(&self, n: u16, seconds: u64) -> Projection {
        let letter = |i: u16| char::from(b'a' + (i % 26) as u8);
        let plan: PlanId = format!("plan-aaaaaa{}{}", letter(n / 26), letter(n))
            .try_into()
            .unwrap();
        let input = serde_json::from_value(json!({
            "repo":self.name,"batches":[],
            "target":{"branch":"main","base":"1".repeat(40),"base_tree":"d".repeat(40),"origin":"2".repeat(40)},
            "tree":"c".repeat(40),"diff":[{"path":"excluded-private-path"}],
            "message":{"source":"flag","text":"excluded-private-message"},"rules":{}
        })).unwrap();
        format::project(
            &self.binding,
            &input,
            &Evidence {
                run: &"r-abcdefghij".to_owned().try_into().unwrap(),
                plan: &plan,
                round: 1,
                scope: "excluded-private-scope",
                inputs: &"b".repeat(64).try_into().unwrap(),
                commit: &"e".repeat(40).try_into().unwrap(),
                outcome: Outcome::Pushed,
                completed_at: SystemTime::UNIX_EPOCH + Duration::from_secs(seconds),
            },
        )
        .unwrap()
    }

    fn get(&self, core: &Core) -> Result<Option<Edition>> {
        vault::read(core, &self.name, &self.binding)
    }

    fn revision(&self, core: &Core) -> Option<String> {
        self.get(core).unwrap().map(|e| e.revision().to_owned())
    }

    fn put(&self, core: &Core, n: u16) -> Result<bool> {
        vault::publish_for_test(core, &self.name, self.entry(n), |_| Ok(()))
    }

    fn seed(&self, core: &Core) {
        assert!(self.put(core, 1).unwrap());
        self.wait_for_writer();
    }

    // Only after a writer has returned. Keep put() itself nonblocking
    // for the tests that deliberately race writers.
    fn wait_for_writer(&self) {
        wait_for_flock_release(&self.path);
        wait_for_flock_release(&self.path.join(".lock"));
    }

    fn expected(&self, numbers: &[u16]) -> Edition {
        let mut current = None;
        for n in numbers {
            current = retention::insert(current.as_ref(), self.entry(*n)).unwrap();
        }
        current.unwrap()
    }

    fn assert_clean(&self, core: &Core, value: &Edition) {
        assert_eq!(self.revision(core).as_deref(), Some(value.revision()));
        assert_eq!(names(&self.path), [".lock", "CURRENT", "editions"]);
        let editions = self.path.join("editions");
        assert_eq!(names(&editions), [value.revision()]);
        let dir = editions.join(value.revision());
        assert_eq!(names(&dir), ["bundle", "manifest.json"]);
        assert_eq!(
            fs::read(self.path.join("CURRENT")).unwrap(),
            value.revision().as_bytes()
        );
        assert_eq!(
            fs::read(dir.join("manifest.json")).unwrap(),
            value.manifest()
        );
        for (path, bytes) in value.bundle() {
            assert_eq!(fs::read(dir.join("bundle").join(path)).unwrap(), *bytes);
        }
    }
}

fn names(dir: &Path) -> Vec<String> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    entries.sort();
    entries
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn refused(e: StrataError, code: Code, why: &str) {
    assert_eq!((e.code, e.detail), (code, Some(json!({"reason":why}))));
}

#[test]
fn first_use_seals_the_exact_bundle_and_noop_or_conflict_preserves_every_byte() {
    let (_fx, core, repo) = fixture();
    assert!(repo.get(&core).unwrap().is_none());
    assert!(!core.store.root().join("memory").exists());
    let first = repo.expected(&[1]);
    assert!(repo.put(&core, 1).unwrap());
    repo.assert_clean(&core, &first);
    let current = repo.path.join("CURRENT");
    let lock = repo.path.join(".lock");
    let lock_id = fs::metadata(&lock).unwrap().ino();
    let pointer_id = fs::metadata(&current).unwrap().ino();
    let editions = repo.path.join("editions");
    let dir = editions.join(first.revision());
    for name in ["memory", "memory/v1", "memory/v1/repos"] {
        assert_eq!(mode(&core.store.root().join(name)), 0o700);
    }
    for path in [&repo.path, &editions, &dir] {
        assert_eq!(mode(path), 0o700);
    }
    for path in [&current, &lock, &dir.join("manifest.json")] {
        assert_eq!(mode(path), 0o600);
    }
    for name in ["bundle", "bundle/wiki", "bundle/wiki/sources"] {
        assert_eq!(mode(&dir.join(name)), 0o500);
    }
    for path in first.bundle().keys() {
        assert_eq!(mode(&dir.join("bundle").join(path)), 0o400);
    }
    assert!(!repo.put(&core, 1).unwrap());
    let conflict =
        vault::publish_for_test(&core, &repo.name, repo.at(1, 99), |_| Ok(())).unwrap_err();
    refused(conflict, Code::Corrupt, "memory_duplicate");
    assert_eq!(fs::metadata(&current).unwrap().ino(), pointer_id);
    repo.assert_clean(&core, &first);
    assert!(repo.put(&core, 2).unwrap());
    assert_eq!(fs::metadata(&lock).unwrap().ino(), lock_id);
    assert!(!dir.exists());
    repo.assert_clean(&core, &repo.expected(&[1, 2]));
}

fn fault_matrix(first: bool) {
    let (fx, mut core, repo) = fixture();
    let initial = repo.expected(&[1]);
    let final_edition = if first {
        repo.expected(&[2])
    } else {
        repo.expected(&[1, 2])
    };
    let prepare = |core: &Core| {
        if !first {
            repo.seed(core);
        }
    };
    let reset = |index: usize| {
        fs::rename(core_path(&fx), fx.sb.path(&format!("completed-{index}"))).unwrap();
    };
    // Record the actual syscall sequence so new barriers are covered too.
    prepare(&core);
    let mut trace = Vec::new();
    vault::publish_for_test(&core, &repo.name, repo.entry(2), |step| {
        trace.push(step);
        Ok(())
    })
    .unwrap();
    reset(trace.len());
    let switch = if first {
        Step::InstallRepo
    } else {
        Step::Switch
    };
    let visible = trace.iter().position(|s| *s == switch).unwrap();
    assert!(
        trace.contains(&Step::Space)
            && trace.contains(&Step::Write)
            && trace.contains(&Step::InstallEdition)
    );
    assert_eq!(trace[visible + 1], Step::Sync);
    if !first {
        assert!(trace.contains(&Step::Retire) && trace.contains(&Step::Unlink));
    }
    for (index, fail) in trace.iter().enumerate() {
        prepare(&core);
        let mut calls = 0;
        let err = vault::publish_for_test(&core, &repo.name, repo.entry(2), |step| {
            // An ENOSPC after exclusive creation removes only that inode.
            if calls == index + 1 && *fail == Step::Write {
                assert_eq!(step, Step::Unlink);
                calls += 1;
                return Ok(());
            }
            assert_eq!(step, trace[calls]);
            calls += 1;
            if calls == index + 1 {
                let errno = match step {
                    Step::Space | Step::Write => libc::ENOSPC,
                    _ => libc::EIO,
                };
                return Err(io::Error::from_raw_os_error(errno));
            }
            Ok(())
        })
        .unwrap_err();
        assert_eq!(
            calls,
            index + 1 + usize::from(*fail == Step::Write),
            "{index} {fail:?} returned {err:?}"
        );
        let why = if index == visible + 1 {
            "memory_outcome_unknown"
        } else if index > visible + 1 {
            "memory_cleanup"
        } else {
            "memory_io"
        };
        refused(err, Code::Unknown, why);
        let expected = if index > visible {
            Some(final_edition.revision())
        } else if first {
            None
        } else {
            Some(initial.revision())
        };
        assert_eq!(
            repo.revision(&core).as_deref(),
            expected,
            "{index} {fail:?}"
        );
        assert_bounded(&repo);
        core.close().unwrap();
        core = fx.prepare().unwrap();
        assert_eq!(
            repo.revision(&core).as_deref(),
            expected,
            "restart {index} {fail:?}"
        );
        assert_eq!(
            repo.put(&core, 2).unwrap(),
            index <= visible,
            "retry {index} {fail:?}"
        );
        repo.assert_clean(&core, &final_edition);
        assert_eq!(names(repo.path.parent().unwrap()), [repo.binding.key()]);
        reset(index);
    }
}

fn core_path(fx: &Dfx) -> PathBuf {
    fx.config.paths.root.join("memory")
}

fn assert_bounded(repo: &Member) {
    let repos = repo.path.parent().unwrap();
    if !repos.exists() {
        return;
    }
    let roots = names(repos);
    assert!(roots.len() <= 1);
    for root in roots {
        let dir = repos.join(root);
        let stages = names(&dir)
            .iter()
            .filter(|n| n.starts_with(".stage-"))
            .count();
        let editions = dir.join("editions");
        let count = if editions.exists() {
            names(&editions).len()
        } else {
            0
        };
        assert!(stages <= 1 && stages + count <= if repo.path.exists() { 2 } else { 1 });
    }
}

#[test]
fn first_use_faults_leave_nothing_visible_or_the_entire_new_repo() {
    fault_matrix(true);
}

#[test]
fn every_update_and_retirement_fault_is_restartable_without_mixed_editions() {
    fault_matrix(false);
}

#[test]
fn simultaneous_creators_and_equal_or_distinct_writers_converge() {
    let (_fx, core, repo) = fixture();
    let race = |a, b| {
        repo.wait_for_writer();
        let ready = std::sync::Barrier::new(2);
        let (left, right) = std::thread::scope(|scope| {
            let run = |n| {
                ready.wait();
                repo.put(&core, n)
            };
            let left = scope.spawn(move || run(a));
            let right = run(b);
            (left.join().unwrap(), right)
        });
        // One writer must have made progress. Give a refused peer exactly
        // one retry after the winner finishes, regardless of scheduler speed.
        assert!(left.is_ok() || right.is_ok(), "{left:?} {right:?}");
        let finish = |n, result: Result<bool>| match result {
            Err(e) if e.code == Code::Busy && reason(&e) == Some("memory_locked") => {
                repo.wait_for_writer();
                repo.put(&core, n).unwrap()
            }
            result => result.unwrap(),
        };
        (finish(a, left), finish(b, right))
    };
    assert_eq!(race(1, 2), (true, true));
    repo.assert_clean(&core, &repo.expected(&[1, 2]));
    let (left, right) = race(3, 3);
    assert_ne!(left, right);
    repo.assert_clean(&core, &repo.expected(&[1, 2, 3]));
    assert_eq!(race(3, 3), (false, false));
}

#[test]
fn readers_see_whole_editions_while_another_repo_can_finish() {
    use std::sync::mpsc;
    let fx = Dfx::with(&["api", "web"]);
    let core = fx.prepare().unwrap();
    let repos = members(&core, &["api", "web"]);
    let (api, web) = (&repos[0], &repos[1]);
    api.seed(&core);
    let before = api.expected(&[1]);
    let after = api.expected(&[1, 2]);
    let (observe, observed) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let deadline = Duration::from_secs(30);
    std::thread::scope(|scope| {
        let core_ref = &core;
        let worker = scope.spawn(move || {
            vault::publish_for_test(core_ref, &api.name, api.entry(2), |point| {
                if matches!(point, Step::Switch | Step::Retire) {
                    observe.send(point).unwrap();
                    wait.recv_timeout(deadline).unwrap();
                }
                Ok(())
            })
        });
        assert_eq!(observed.recv_timeout(deadline).unwrap(), Step::Switch);
        assert_eq!(api.revision(&core).as_deref(), Some(before.revision()));
        refused(api.put(&core, 2).unwrap_err(), Code::Busy, "memory_locked");
        assert!(web.put(&core, 2).unwrap());
        web.assert_clean(&core, &web.expected(&[2]));
        release.send(()).unwrap();
        assert_eq!(observed.recv_timeout(deadline).unwrap(), Step::Retire);
        assert_eq!(api.revision(&core).as_deref(), Some(after.revision()));
        assert!(api.path.join("editions").join(before.revision()).exists());
        release.send(()).unwrap();
        assert!(worker.join().unwrap().unwrap());
    });
    api.assert_clean(&core, &after);
    web.assert_clean(&core, &web.expected(&[2]));
    assert_ne!(api.binding.key(), web.binding.key());
    refused(
        vault::publish_for_test(&core, &web.name, api.entry(9), |_| Ok(())).unwrap_err(),
        Code::Drift,
        "memory_identity",
    );
}

fn private_file(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    set_mode(path, 0o600);
}

#[test]
fn stable_lock_is_nonblocking_and_replacement_vetoes_the_switch() {
    let (fx, core, repo) = fixture();
    repo.seed(&core);
    let lock = repo.path.join(".lock");
    let held = fs::File::open(&lock).unwrap();
    held.try_lock().unwrap();
    refused(repo.put(&core, 2).unwrap_err(), Code::Busy, "memory_locked");
    repo.assert_clean(&core, &repo.expected(&[1]));
    held.unlock().unwrap();
    let saved = fx.sb.path("old-lock");
    let result = vault::publish_for_test(&core, &repo.name, repo.entry(2), |step| {
        if step == Step::Switch {
            fs::rename(&lock, &saved)?;
            private_file(&lock, &[]);
            refused(repo.put(&core, 3).unwrap_err(), Code::Busy, "memory_locked");
        }
        Ok(())
    });
    refused(result.unwrap_err(), Code::Drift, "memory_changed");
    assert_eq!(
        repo.revision(&core).as_deref(),
        Some(repo.expected(&[1]).revision())
    );
    fs::rename(&saved, lock).unwrap();
    repo.put(&core, 3).unwrap();
    repo.assert_clean(&core, &repo.expected(&[1, 3]));
}

#[test]
fn a_lost_first_install_is_discarded_and_cannot_publish_an_unrelated_projection() {
    let (fx, core, repo) = fixture();
    let err = vault::publish_for_test(&core, &repo.name, repo.entry(1), |step| {
        if step == Step::InstallRepo {
            assert!(repo.revision(&core).is_none());
            refused(repo.put(&core, 2).unwrap_err(), Code::Busy, "memory_locked");
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        Ok(())
    })
    .unwrap_err();
    refused(err, Code::Unknown, "memory_io");
    core.close().unwrap();
    let core = fx.prepare().unwrap();
    assert!(repo.revision(&core).is_none());
    assert!(repo.put(&core, 2).unwrap());
    repo.assert_clean(&core, &repo.expected(&[2]));
}

fn reject_unsafe(core: &Core, repo: &Member) {
    for e in [repo.get(core).unwrap_err(), repo.put(core, 2).unwrap_err()] {
        refused(e, Code::InvalidInput, "memory_root");
    }
}

#[test]
fn memory_ancestors_require_exact_spelling_private_modes_and_no_links() {
    use std::os::unix::fs::symlink;
    let (fx, core, repo) = fixture();
    let root = core_path(&fx);
    let other = fx.sb.path("outside");
    fs::create_dir(&other).unwrap();
    set_mode(&other, 0o700);
    symlink(&other, &root).unwrap();
    reject_unsafe(&core, &repo);
    assert!(names(&other).is_empty());
    fs::remove_file(&root).unwrap();
    fs::create_dir(&root).unwrap();
    set_mode(&root, 0o755);
    reject_unsafe(&core, &repo);
    set_mode(&root, 0o700);
    let alias = root.with_file_name("Memory");
    fs::rename(&root, &alias).unwrap();
    if root.exists() {
        reject_unsafe(&core, &repo);
        assert!(names(&alias).is_empty());
    }
    fs::rename(&alias, &root).unwrap();
    let v1 = root.join("v1");
    symlink(&other, &v1).unwrap();
    reject_unsafe(&core, &repo);
    assert!(names(&other).is_empty());
    fs::remove_file(&v1).unwrap();
    repo.seed(&core);
    let real = fx.sb.path("real");
    for dir in [
        repo.path.clone(),
        repo.path.join("editions"),
        repo.path
            .join("editions")
            .join(repo.expected(&[1]).revision())
            .join("bundle/wiki"),
    ] {
        let parent = dir.parent().unwrap();
        let parent_mode = mode(parent);
        let original = mode(&dir);
        set_mode(parent, 0o700);
        set_mode(&dir, 0o700);
        fs::rename(&dir, &real).unwrap();
        set_mode(&real, original);
        symlink(&real, &dir).unwrap();
        set_mode(parent, parent_mode);
        reject_unsafe(&core, &repo);
        set_mode(parent, 0o700);
        fs::remove_file(&dir).unwrap();
        set_mode(&real, 0o700);
        fs::rename(&real, &dir).unwrap();
        set_mode(&dir, original);
        set_mode(parent, parent_mode);
    }
    repo.assert_clean(&core, &repo.expected(&[1]));
}

#[test]
fn every_private_leaf_and_sealed_note_rejects_links_acl_grants_aliases_and_special_files() {
    use std::os::unix::fs::symlink;
    use std::process::Command;
    let (fx, core, repo) = fixture();
    repo.seed(&core);
    let first = repo.expected(&[1]);
    let dir = repo.path.join("editions").join(first.revision());
    let note = first
        .bundle()
        .keys()
        .find(|n| !n.ends_with("index.md"))
        .unwrap();
    let outside = fx.sb.path("outside");
    for file in [
        repo.path.join("CURRENT"),
        repo.path.join(".lock"),
        dir.join("manifest.json"),
        dir.join("bundle").join(note),
    ] {
        let before = fs::read(&file).unwrap();
        let parent = file.parent().unwrap();
        let perm = mode(parent);
        fs::hard_link(&file, &outside).unwrap();
        reject_unsafe(&core, &repo);
        assert_eq!(fs::read(&outside).unwrap(), before);
        fs::remove_file(&outside).unwrap();
        set_mode(parent, 0o700);
        fs::rename(&file, &outside).unwrap();
        symlink(&outside, &file).unwrap();
        set_mode(parent, perm);
        reject_unsafe(&core, &repo);
        set_mode(parent, 0o700);
        fs::remove_file(&file).unwrap();
        fs::rename(&outside, &file).unwrap();
        set_mode(parent, perm);
        assert_eq!(fs::read(&file).unwrap(), before);
    }
    let current = repo.path.join("CURRENT");
    let alias = repo.path.join("current");
    fs::rename(&current, &alias).unwrap();
    assert!(repo.get(&core).is_err());
    assert!(repo.put(&core, 2).is_err());
    fs::rename(&alias, &current).unwrap();
    assert!(
        Command::new("/bin/chmod")
            .args(["+a", "everyone allow read"])
            .arg(&current)
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(mode(&current), 0o600);
    reject_unsafe(&core, &repo);
    assert!(
        Command::new("/bin/chmod")
            .arg("-N")
            .arg(&current)
            .status()
            .unwrap()
            .success()
    );
    fs::rename(&current, &outside).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(&current)
            .status()
            .unwrap()
            .success()
    );
    set_mode(&current, 0o600);
    reject_unsafe(&core, &repo);
    fs::remove_file(&current).unwrap();
    fs::rename(&outside, &current).unwrap();
    repo.assert_clean(&core, &first);
}

#[test]
fn a_damaged_head_is_never_reinitialized_or_repaired_from_another_directory() {
    let (_fx, core, repo) = fixture();
    repo.seed(&core);
    let first = repo.expected(&[1]);
    let current = repo.path.join("CURRENT");
    fs::remove_file(&current).unwrap();
    for e in [
        repo.get(&core).unwrap_err(),
        repo.put(&core, 2).unwrap_err(),
    ] {
        refused(e, Code::Corrupt, "memory_manifest");
    }
    assert!(!current.exists());
    for bad in [
        "".to_owned(),
        "../outside".to_owned(),
        "é".repeat(32),
        "F".repeat(64),
        "f".repeat(64),
        format!("{}\n", first.revision()),
    ] {
        private_file(&current, bad.as_bytes());
        refused(
            repo.get(&core).unwrap_err(),
            Code::Corrupt,
            "memory_manifest",
        );
        refused(
            repo.put(&core, 2).unwrap_err(),
            Code::Corrupt,
            "memory_manifest",
        );
        assert_eq!(fs::read(&current).unwrap(), bad.as_bytes());
    }
    private_file(&current, first.revision().as_bytes());
    let edition = repo.path.join("editions").join(first.revision());
    let manifest = edition.join("manifest.json");
    private_file(&manifest, b"bad bytes");
    for e in [
        repo.get(&core).unwrap_err(),
        repo.put(&core, 2).unwrap_err(),
    ] {
        refused(e, Code::Corrupt, "memory_manifest");
    }
    assert_eq!(fs::read(&manifest).unwrap(), b"bad bytes");
    private_file(&manifest, first.manifest());
    let index = edition.join("bundle/index.md");
    set_mode(&index, 0o600);
    fs::write(&index, b"other text").unwrap();
    set_mode(&index, 0o400);
    refused(
        repo.get(&core).unwrap_err(),
        Code::Corrupt,
        "memory_manifest",
    );
    refused(
        repo.put(&core, 2).unwrap_err(),
        Code::Corrupt,
        "memory_manifest",
    );
    assert_eq!(fs::read(&index).unwrap(), b"other text");
    set_mode(&index, 0o600);
    fs::write(&index, &first.bundle()["index.md"]).unwrap();
    set_mode(&index, 0o400);
    repo.assert_clean(&core, &first);
}

#[test]
fn foreign_content_and_unrecognized_editions_survive_without_another_build() {
    let (_fx, core, repo) = fixture();
    repo.seed(&core);
    let first = repo.expected(&[1]);
    let editions = repo.path.join("editions");
    let dir = editions.join(first.revision());
    for parent in [&repo.path, &dir, &dir.join("bundle/wiki/sources")] {
        let file = parent.join("foreign");
        let previous = mode(parent);
        set_mode(parent, 0o700);
        private_file(&file, b"keep");
        set_mode(parent, previous);
        assert!(repo.get(&core).is_err());
        assert!(repo.put(&core, 2).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"keep");
        set_mode(parent, 0o700);
        fs::remove_file(&file).unwrap();
        set_mode(parent, previous);
    }
    let extra = editions.join("f".repeat(64));
    fs::create_dir(&extra).unwrap();
    set_mode(&extra, 0o700);
    private_file(&extra.join("manifest.json"), b"unrelated");
    for _ in 0..2 {
        assert!(repo.put(&core, 2).is_err());
        assert_eq!(fs::read(extra.join("manifest.json")).unwrap(), b"unrelated");
        assert_eq!(names(&editions).len(), 2);
        assert_eq!(repo.revision(&core).as_deref(), Some(first.revision()));
    }
    let unexpected = repo.path.join(".stage-foreign");
    fs::create_dir(&unexpected).unwrap();
    assert!(repo.put(&core, 2).is_err());
    assert!(unexpected.is_dir());
}

#[test]
fn a_staged_tree_with_unrecognized_bytes_is_quarantined_in_place() {
    let (_fx, core, repo) = fixture();
    repo.seed(&core);
    let first = repo.expected(&[1]);
    let _ = vault::publish_for_test(&core, &repo.name, repo.entry(2), |step| {
        if step == Step::InstallEdition {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        Ok(())
    })
    .unwrap_err();
    let stage = repo.path.join(
        names(&repo.path)
            .into_iter()
            .find(|n| n.starts_with(".stage-"))
            .unwrap(),
    );
    let index = stage.join("bundle/wiki/index.md");
    set_mode(&index, 0o600);
    fs::write(&index, b"preserve local data").unwrap();
    set_mode(&index, 0o400);
    for n in [2, 3] {
        assert!(repo.put(&core, n).is_err());
        assert_bounded(&repo);
        assert_eq!(mode(&stage.join("bundle")), 0o500);
        assert_eq!(fs::read(&index).unwrap(), b"preserve local data");
        assert_eq!(repo.revision(&core).as_deref(), Some(first.revision()));
    }
}

// Seed a complete, verified window without doing 256 quadratic disk builds.
// Publication of the 257th entry goes through the ordinary storage path.
fn seed_full(repo: &Member, value: &Edition) {
    let dir = repo.path.join("editions").join(value.revision());
    let bundle = dir.join("bundle");
    fs::create_dir_all(bundle.join("wiki/sources")).unwrap();
    for p in dir.ancestors().take(6) {
        set_mode(p, 0o700);
    }
    private_file(&repo.path.join(".lock"), &[]);
    private_file(&repo.path.join("CURRENT"), value.revision().as_bytes());
    private_file(&dir.join("manifest.json"), value.manifest());
    for (path, bytes) in value.bundle() {
        let file = bundle.join(path);
        fs::write(&file, bytes).unwrap();
        set_mode(&file, 0o400);
    }
    for name in ["wiki/sources", "wiki", ""] {
        set_mode(&bundle.join(name), 0o500);
    }
}

#[test]
fn eviction_reclaims_the_old_tree_and_replay_after_restart_cannot_resurrect_it() {
    let (fx, core, repo) = fixture();
    let first = repo.expected(&[1]);
    let evicted = first
        .bundle()
        .keys()
        .find(|n| !n.ends_with("index.md"))
        .unwrap();
    let full = repo.expected(&(1..=256).collect::<Vec<_>>());
    seed_full(&repo, &full);
    repo.assert_clean(&core, &full);
    let old = repo
        .path
        .join("editions")
        .join(full.revision())
        .join("bundle");
    let held = fs::File::open(old.join(evicted)).unwrap();
    let old_index = fs::File::open(old.join("index.md")).unwrap();
    let expected = retention::insert(Some(&full), repo.entry(257))
        .unwrap()
        .unwrap();
    assert!(repo.put(&core, 257).unwrap());
    assert_eq!(held.metadata().unwrap().nlink(), 0);
    assert_eq!(old_index.metadata().unwrap().nlink(), 0);
    assert!(!old.exists());
    let actual = repo.get(&core).unwrap().unwrap();
    assert_eq!(actual.bundle().len(), 259);
    assert_eq!(actual.bytes(), expected.bytes());
    assert!(!actual.bundle().contains_key(evicted));
    repo.assert_clean(&core, &expected);
    core.close().unwrap();
    let core = fx.prepare().unwrap();
    assert!(!repo.put(&core, 1).unwrap());
    repo.assert_clean(&core, &expected);
}

#[test]
fn catalog_publication_and_replacement_of_a_prior_pointer_abort_the_switch() {
    let (mut fx, core, repo) = fixture();
    repo.seed(&core);
    let first = repo.expected(&[1]);
    let current = repo.path.join("CURRENT");
    let saved = fx.sb.path("saved");
    let result = vault::publish_for_test(&core, &repo.name, repo.entry(2), |step| {
        if step == Step::Switch {
            fs::rename(&current, &saved)?;
            private_file(&current, first.revision().as_bytes());
        }
        Ok(())
    });
    refused(result.unwrap_err(), Code::Drift, "memory_changed");
    assert_eq!(repo.revision(&core).as_deref(), Some(first.revision()));
    let result = vault::publish_for_test(&core, &repo.name, repo.entry(3), |step| {
        if step == Step::Switch {
            fx.config.repos.get_mut(&repo.name).unwrap().deploy_on_push = true;
            fx.write_config();
            assert_eq!(core.reload_for_test().outcome, "applied");
        }
        Ok(())
    });
    refused(result.unwrap_err(), Code::Drift, "memory_changed");
    assert_eq!(repo.revision(&core).as_deref(), Some(first.revision()));
    assert!(repo.put(&core, 4).unwrap());
    repo.assert_clean(&core, &repo.expected(&[1, 4]));
}

#[test]
fn a_replaced_root_or_common_directory_cannot_redirect_a_commit() {
    let (fx, core, repo) = fixture();
    repo.seed(&core);
    let first = repo.expected(&[1]);
    let saved = fx.sb.path("saved");
    let root = core.store.root();
    let result = vault::publish_for_test(&core, &repo.name, repo.entry(2), |step| {
        if step == Step::Switch {
            fs::rename(root, &saved)?;
            fs::create_dir(root)?;
            set_mode(root, 0o700);
        }
        Ok(())
    });
    refused(result.unwrap_err(), Code::Drift, "memory_changed");
    assert!(names(root).is_empty());
    fs::remove_dir(root).unwrap();
    fs::rename(&saved, root).unwrap();
    assert_eq!(repo.revision(&core).as_deref(), Some(first.revision()));
    let checkout = fx.main("tool");
    let result = vault::publish_for_test(&core, &repo.name, repo.entry(3), |step| {
        if step == Step::Switch {
            fs::rename(&checkout, &saved)?;
            fx.sb
                .git(&fx.sb.root, &["clone", "-q", "tool-origin.git", "tool"]);
        }
        Ok(())
    });
    refused(result.unwrap_err(), Code::Drift, "memory_identity");
    refused(repo.get(&core).unwrap_err(), Code::Drift, "memory_identity");
    assert_eq!(
        fs::read(repo.path.join("CURRENT")).unwrap(),
        first.revision().as_bytes()
    );
    fs::rename(&checkout, fx.sb.path("replacement")).unwrap();
    fs::rename(saved, &checkout).unwrap();
    assert!(repo.put(&core, 4).unwrap());
    repo.assert_clean(&core, &repo.expected(&[1, 4]));
}

#[test]
fn future_formats_and_oversized_files_are_preserved_without_exporting_their_contents() {
    let (_fx, core, repo) = fixture();
    repo.seed(&core);
    let first = repo.expected(&[1]);
    let editions = repo.path.join("editions");
    let old = editions.join(first.revision());
    let manifest = old.join("manifest.json");
    let f = fs::OpenOptions::new().write(true).open(&manifest).unwrap();
    f.set_len(retention::MAX_METADATA_BYTES + 1).unwrap();
    refused(
        repo.get(&core).unwrap_err(),
        Code::TooLarge,
        "memory_read_limit",
    );
    refused(
        repo.put(&core, 2).unwrap_err(),
        Code::TooLarge,
        "memory_read_limit",
    );
    let future = br#"{"schema":2,"private":"excluded-future-content"}"#;
    private_file(&manifest, future);
    let hash = strata_session::catalog::content_hash(future);
    let next = editions.join(&hash);
    fs::rename(&old, &next).unwrap();
    private_file(&repo.path.join("CURRENT"), hash.as_bytes());
    for e in [
        repo.get(&core).unwrap_err(),
        repo.put(&core, 2).unwrap_err(),
    ] {
        assert!(!e.message.contains("excluded"));
        refused(e, Code::Unsupported, "memory_schema");
    }
    assert_eq!(fs::read(next.join("manifest.json")).unwrap(), future);
    assert_eq!(names(&editions), [hash]);
}

#[test]
fn replacement_of_a_child_directory_during_retirement_preserves_the_detached_tree() {
    let (fx, core, repo) = fixture();
    repo.seed(&core);
    let saved = fx.sb.path("saved-sources");
    let mut original = None;
    let result = vault::publish_for_test(&core, &repo.name, repo.entry(2), |step| {
        if step == Step::Unlink
            && original.is_none()
            && let Some(stage) = names(&repo.path)
                .into_iter()
                .find(|n| n.starts_with(".stage-"))
        {
            let sources = repo.path.join(stage).join("bundle/wiki/sources");
            original = Some(names(&sources));
            fs::rename(&sources, &saved)?;
            fs::create_dir(&sources)?;
            set_mode(&sources, 0o700);
        }
        Ok(())
    });
    refused(result.unwrap_err(), Code::Unknown, "memory_cleanup");
    assert_eq!(names(&saved), original.unwrap());
    assert_eq!(
        repo.revision(&core).as_deref(),
        Some(repo.expected(&[1, 2]).revision())
    );
}

#[test]
fn a_damaged_prior_edition_cannot_be_switched_out_during_the_build() {
    let (_fx, core, repo) = fixture();
    repo.seed(&core);
    let first = repo.expected(&[1]);
    let manifest = repo
        .path
        .join("editions")
        .join(first.revision())
        .join("manifest.json");
    let result = vault::publish_for_test(&core, &repo.name, repo.entry(2), |step| {
        if step == Step::Switch {
            fs::write(&manifest, b"keep this")?;
        }
        Ok(())
    });
    refused(result.unwrap_err(), Code::Corrupt, "memory_manifest");
    assert_eq!(
        fs::read(repo.path.join("CURRENT")).unwrap(),
        first.revision().as_bytes()
    );
    assert_eq!(fs::read(&manifest).unwrap(), b"keep this");
}

#[test]
fn a_rotation_while_rechecking_the_binding_discards_the_whole_read() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, mpsc};

    let fx = Dfx::new();
    fx.seed_pins();
    let opts = fx.options();
    let fixture = opts.fixture.clone().unwrap();
    let countdown = Arc::new(AtomicUsize::new(2));
    let count = countdown.clone();
    let (started, reached) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let wait = Arc::new(Mutex::new(wait));
    let timeout = Duration::from_secs(30);
    let core = strata_daemon::startup::prepare(opts, fx.confirmer(vec![]).0, &move |path| {
        let git = fixture.open_git(path)?;
        if count.fetch_add(1, Ordering::SeqCst) == 1 {
            started.send(()).unwrap();
            wait.lock().unwrap().recv_timeout(timeout).unwrap();
        }
        Ok(git)
    })
    .unwrap();
    let repo = members(&core, &["tool"]).pop().unwrap();
    repo.seed(&core);
    std::thread::scope(|scope| {
        // Pause at the second binding check, after validating all the files.
        countdown.store(0, Ordering::SeqCst);
        let reader = scope.spawn(|| repo.get(&core));
        reached.recv_timeout(timeout).unwrap();
        assert!(repo.put(&core, 2).unwrap());
        release.send(()).unwrap();
        refused(
            reader.join().unwrap().unwrap_err(),
            Code::Drift,
            "memory_changed",
        );
    });
    repo.assert_clean(&core, &repo.expected(&[1, 2]));
}

#[test]
fn a_losing_creator_reopens_the_winner_and_reclaims_an_interrupted_reservation() {
    for stop in [false, true] {
        let (fx, core, repo) = fixture();
        let mut raced = false;
        let result = vault::publish_for_test(&core, &repo.name, repo.entry(2), |step| {
            if !raced && step == Step::Space {
                raced = true;
                // Win after the first absence check but before reservation.
                assert!(repo.put(&core, 1).unwrap());
            } else if stop && step == Step::Unlink {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            Ok(())
        });
        assert!(raced);
        if stop {
            assert!(result.is_err());
            repo.assert_clean(&core, &repo.expected(&[1]));
        } else {
            assert!(result.unwrap());
        }
        core.close().unwrap();
        let core = fx.prepare().unwrap();
        assert_eq!(repo.put(&core, 2).unwrap(), stop);
        repo.assert_clean(&core, &repo.expected(&[1, 2]));
        assert_eq!(names(repo.path.parent().unwrap()), [repo.binding.key()]);
    }
}

#[test]
fn a_replaced_repos_directory_cannot_inherit_a_switch_even_with_the_original_vault() {
    let (fx, core, repo) = fixture();
    repo.seed(&core);
    let repos = repo.path.parent().unwrap();
    let saved = fx.sb.path("original-repos");
    let result = vault::publish_for_test(&core, &repo.name, repo.entry(2), |step| {
        if step == Step::Switch {
            fs::rename(repos, &saved)?;
            fs::create_dir(repos)?;
            set_mode(repos, 0o700);
            fs::rename(saved.join(repo.binding.key()), &repo.path)?;
        }
        Ok(())
    });
    refused(result.unwrap_err(), Code::Drift, "memory_changed");
    assert_eq!(
        repo.revision(&core).as_deref(),
        Some(repo.expected(&[1]).revision())
    );
}

#[test]
fn an_unverified_switch_keeps_both_editions_and_refuses_repair() {
    let (_fx, core, repo) = fixture();
    repo.seed(&core);
    let first = repo.expected(&[1]);
    let second = repo.expected(&[1, 2]);
    let current = repo.path.join("CURRENT");
    let mut switched = false;
    let result = vault::publish_for_test(&core, &repo.name, repo.entry(2), |step| {
        if switched {
            assert_eq!(step, Step::Sync);
            assert_eq!(fs::read(&current)?, second.revision().as_bytes());
            fs::write(&current, b"damaged")?;
            switched = false;
        } else if step == Step::Switch {
            switched = true;
        }
        Ok(())
    });
    refused(result.unwrap_err(), Code::Unknown, "memory_outcome_unknown");
    refused(
        repo.get(&core).unwrap_err(),
        Code::Corrupt,
        "memory_manifest",
    );
    refused(
        repo.put(&core, 3).unwrap_err(),
        Code::Corrupt,
        "memory_manifest",
    );
    assert_eq!(fs::read(&current).unwrap(), b"damaged");
    assert_eq!(
        fs::read(repo.path.join(".next")).unwrap(),
        first.revision().as_bytes()
    );
    for e in [&first, &second] {
        let dir = repo.path.join("editions").join(e.revision());
        assert_eq!(fs::read(dir.join("manifest.json")).unwrap(), e.manifest());
        assert_eq!(mode(&dir.join("bundle")), 0o500);
    }
}

#[test]
fn missing_lock_is_damage_and_interrupted_first_cleanup_never_promotes_old_work() {
    let (fx, mut core, repo) = fixture();
    let result = vault::publish_for_test(&core, &repo.name, repo.entry(1), |step| {
        if step == Step::InstallRepo {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        Ok(())
    });
    assert!(result.is_err());
    // Interrupt the pointer removal, then a partial retirement, then the
    // final directory removal. Each restart must still see an empty repo.
    for stop in [1, 4, 7] {
        let mut calls = 0;
        let result = vault::publish_for_test(&core, &repo.name, repo.entry(2), |step| {
            if step == Step::Unlink {
                calls += 1;
                if calls == stop {
                    return Err(io::Error::from_raw_os_error(libc::EIO));
                }
            }
            Ok(())
        });
        assert!(result.is_err(), "{stop} {calls}");
        assert_eq!(calls, stop);
        core.close().unwrap();
        core = fx.prepare().unwrap();
        assert!(repo.revision(&core).is_none());
        assert_bounded(&repo);
    }
    repo.put(&core, 3).unwrap();
    repo.assert_clean(&core, &repo.expected(&[3]));
    let lock = repo.path.join(".lock");
    fs::remove_file(&lock).unwrap();
    refused(
        repo.get(&core).unwrap_err(),
        Code::Corrupt,
        "memory_manifest",
    );
    refused(
        repo.put(&core, 4).unwrap_err(),
        Code::Corrupt,
        "memory_manifest",
    );
    assert!(!lock.exists());
}
