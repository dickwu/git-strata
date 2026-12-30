use super::*;
use crate::test_support::wait_for_flock_release;
use std::fs;
use std::os::unix::fs::{MetadataExt, symlink};
use tempfile::tempdir;

const DIR: &str = ".agents/skills/git-strata";
const LOCK: &str = ".agents/.skill-lock.json";

fn run(home: &Path, request: Request<'_>) -> Changes {
    // Tests also call set_auto_update or inject faults directly into sync
    // on either side of a successful setup step.
    let writer = home.join(files::WRITER);
    wait_for_flock_release(&writer);
    let changes = sync(home, None, request, &|| Ok(())).unwrap();
    wait_for_flock_release(&writer);
    changes
}

fn copy(home: &Path, agent: &str) -> CopyStatus {
    status(home)
        .unwrap()
        .locations
        .into_iter()
        .find(|l| l.agent == agent)
        .unwrap()
        .status
}

fn legacy(home: &Path, parent: &str) -> PathBuf {
    let dir = home.join(parent).join("git-strata");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("SKILL.md"), "local").unwrap();
    dir
}

fn assert_embedded(dir: &Path) {
    assert_eq!(fs::read_dir(dir).unwrap().count(), FILES.len());
    for &(name, text) in FILES {
        assert_eq!(fs::read(dir.join(name)).unwrap(), text.as_bytes(), "{name}");
    }
}

#[test]
fn every_shipped_file_is_embedded_exactly_once() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../skills/git-strata");
    let mut disk = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            assert!(
                entry.file_type().unwrap().is_file(),
                "unembedded tree: {:?}",
                entry.path()
            );
            entry.file_name().into_string().unwrap()
        })
        .collect::<Vec<_>>();
    disk.sort();
    let mut embedded = FILES.iter().map(|&(name, _)| name).collect::<Vec<_>>();
    embedded.sort();
    assert_eq!(disk, embedded);
    // Adding an edition or note to both the source tree and FILES must fail too.
    assert_eq!(
        embedded,
        [
            "SKILL.md",
            "dev-ports.md",
            "errors.md",
            "hooks.md",
            "publish.md",
            "reference.md",
            "sync.md",
        ]
    );
    assert_embedded(&dir);
    for &(name, text) in FILES {
        for marker in [
            "memory/v1",
            "/editions/",
            "wiki/sources/",
            "okf_version:",
            "urn:git-strata:memory:",
            "x-strata-changed-paths:",
        ] {
            assert!(!text.contains(marker), "memory data in {name}: {marker}");
        }
    }
    assert_eq!(
        ROOTS.iter().map(|r| r.0).collect::<BTreeSet<_>>().len(),
        ROOTS.len()
    );
    assert_eq!(
        ROOTS.iter().map(|r| r.1).collect::<BTreeSet<_>>().len(),
        ROOTS.len()
    );
}

#[test]
fn the_shipped_loop_discovers_project_memory_once_and_only_reads_it() {
    let guide = FILES
        .iter()
        .find(|(name, _)| *name == "SKILL.md")
        .unwrap()
        .1;
    let (_, start) = guide.split_once("## The loop\n").unwrap();
    let (instructions, _) = start.split_once("\n## ").unwrap();
    let instructions = instructions
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(instructions.matches("`git-strata memory path`").count(), 1);
    for required in [
        "enter or resume",
        "`data.repos`",
        "`ready`",
        "`index.md`",
        "relative note path",
        "UTC date",
        "past evidence",
        "workspace move",
        "session switch",
        "missing edition",
        "keep working",
        "never search for another vault",
        "reference.md#project-memory",
        "errors.md#project-memory",
    ] {
        assert!(instructions.contains(required), "missing {required}");
    }
}

#[test]
fn no_installation_means_no_writes_even_for_a_forced_update() {
    let t = tempdir().unwrap();
    let home = t.path();
    assert_eq!(copy(home, "agents"), CopyStatus::Missing);
    assert!(status(home).unwrap().auto_update);
    for request in [
        Request::Cli,
        Request::Daemon,
        Request::Update { force: true },
    ] {
        assert_eq!(run(home, request).installed, 0);
        assert_eq!(home.read_dir().unwrap().count(), 0);
    }
}

#[test]
fn known_old_hashes_are_outdated_and_local_edits_are_backed_up_before_refresh() {
    let t = tempdir().unwrap();
    let home = t.path();
    assert_eq!(run(home, Request::Install(&[])).updated, ["agents"]);
    let dir = home.join(DIR);
    assert_embedded(&dir);
    assert_eq!(copy(home, "agents"), CopyStatus::Current);
    assert!(!home.join(LOCK).exists());
    let (mut state, before) = State::load(home).unwrap();
    assert_eq!(state.hashes["agents"].len(), FILES.len());
    state.version = Some("0.3.11".into());
    state
        .hashes
        .get_mut("agents")
        .unwrap()
        .insert("SKILL.md".into(), content_hash(b"old"));
    fs::write(dir.join("SKILL.md"), "old").unwrap();
    state.save(home, before.as_ref(), &|| Ok(())).unwrap();
    assert_eq!(copy(home, "agents"), CopyStatus::Outdated);
    let result = run(home, Request::Cli);
    assert_eq!(result.updated, ["agents"]);
    assert!(result.backups.is_empty());
    assert_embedded(&dir);
    let ino = fs::metadata(&dir).unwrap().ino();
    fs::write(dir.join("reference.md"), "edited locally").unwrap();
    fs::create_dir(dir.join("notes")).unwrap();
    fs::write(dir.join("notes/custom"), "mine").unwrap();
    assert_eq!(copy(home, "agents"), CopyStatus::Modified);
    assert!(
        run(home, Request::Cli).updated.is_empty(),
        "once per release"
    );
    let result = run(home, Request::Daemon);
    assert_eq!(result.updated, ["agents"]);
    assert_eq!(result.backups.len(), 1);
    let backup = home.join(result.backups[0].strip_prefix("~/").unwrap());
    assert_eq!(fs::read(backup.join("notes/custom")).unwrap(), b"mine");
    assert_eq!(
        fs::read(backup.join("reference.md")).unwrap(),
        b"edited locally"
    );
    assert_ne!(fs::metadata(&dir).unwrap().ino(), ino);
    assert_embedded(&dir);
    assert!(run(home, Request::Daemon).updated.is_empty());
    assert_eq!(
        run(home, Request::Update { force: true }).updated,
        ["agents"]
    );
}

#[test]
fn agent_links_are_never_replaced_and_deleting_the_canonical_copy_is_sticky() {
    let t = tempdir().unwrap();
    let home = t.path();
    let canonical = legacy(home, ".agents/skills");
    let gemini = legacy(home, ".gemini/config/skills");
    let cc = legacy(home, ".cc-switch/skills");
    let link = home.join(".claude/skills/git-strata");
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    let target = "../../.agents/skills/git-strata";
    symlink(target, &link).unwrap();
    let outside = legacy(home, "unlisted");
    fs::create_dir_all(home.join(".cursor/skills")).unwrap();
    symlink(&outside, home.join(".cursor/skills/git-strata")).unwrap();
    symlink(home.join("unlisted"), home.join(".codex")).unwrap();
    assert_eq!(copy(home, "cc-switch"), CopyStatus::Unmanaged);
    assert_eq!(copy(home, "claude-code"), CopyStatus::Symlink);
    assert_eq!(copy(home, "codex"), CopyStatus::Symlink);
    let result = run(home, Request::Daemon);
    assert_eq!(result.backups.len(), 3);
    assert_eq!(result.installed, 3);
    for dir in [&canonical, &cc, &gemini, &link] {
        assert_embedded(dir);
    }
    assert!(!home.join(".kiro").exists());
    assert_eq!(fs::read_link(&link).unwrap(), Path::new(target));
    assert_eq!(fs::read(outside.join("SKILL.md")).unwrap(), b"local");
    fs::remove_dir_all(&canonical).unwrap();
    fs::write(cc.join("SKILL.md"), "local").unwrap();
    assert_eq!(run(home, Request::Daemon).updated, ["cc-switch"]);
    assert!(!canonical.exists());
    assert_eq!(copy(home, "agents"), CopyStatus::Deleted);
    assert!(link.is_symlink());
    run(home, Request::Update { force: true });
    assert!(!canonical.exists());
    run(home, Request::Install(&[]));
    assert_embedded(&link);
    assert_eq!(fs::read_link(&link).unwrap(), Path::new(target));
}

#[test]
fn an_independent_copy_does_not_create_the_shared_skill_and_opt_out_is_durable() {
    let t = tempdir().unwrap();
    let home = t.path();
    let cc = legacy(home, ".cc-switch/skills");
    set_auto_update(home, false).unwrap();
    for request in [Request::Cli, Request::Daemon] {
        assert!(run(home, request).updated.is_empty());
        assert_eq!(fs::read(cc.join("SKILL.md")).unwrap(), b"local");
    }
    assert!(!run(home, Request::Update { force: false }).auto_update);
    assert_embedded(&cc);
    assert!(!home.join(".agents/skills").exists());
    fs::write(cc.join("SKILL.md"), "edited").unwrap();
    set_auto_update(home, true).unwrap();
    assert_eq!(run(home, Request::Cli).updated, ["cc-switch"]);
    assert_embedded(&cc);
}

#[test]
fn exclusive_writer_and_fail_closed_state() {
    let t = tempdir().unwrap();
    let home = t.path();
    let _held = files::writer(home).unwrap();
    assert_eq!(set_auto_update(home, false).unwrap_err().code, Code::Busy);
    assert_eq!(
        sync(home, None, Request::Install(&[]), &|| Ok(()))
            .unwrap_err()
            .code,
        Code::Busy
    );
    assert!(!home.join(DIR).exists());
    drop(_held);
    let dir = legacy(home, ".agents/skills");
    fs::write(home.join(STATE), "{broken").unwrap();
    assert!(sync(home, None, Request::Daemon, &|| Ok(())).is_err());
    assert_eq!(fs::read(dir.join("SKILL.md")).unwrap(), b"local");
    assert_eq!(fs::read(home.join(STATE)).unwrap(), b"{broken");
    fs::write(home.join(STATE), r#"{"version":"0.3.11"}"#).unwrap();
    assert_eq!(
        sync(home, None, Request::Cli, &|| Ok(())).unwrap_err().code,
        Code::Corrupt
    );
    assert_eq!(fs::read(dir.join("SKILL.md")).unwrap(), b"local");
}

#[test]
fn failed_guard_cleans_staging_and_leaves_the_original() {
    let t = tempdir().unwrap();
    let home = t.path();
    let dir = legacy(home, ".agents/skills");
    let name = path(DIR);
    let before = attrs(home, &name).unwrap();
    let result = files::publish(
        home,
        "agents",
        &name,
        before.as_ref(),
        Some(&embedded_hashes()),
        &mut Changes::new(true),
        &|| {
            if dir.parent().unwrap().read_dir().unwrap().count() == 1 {
                Ok(())
            } else {
                Err(error(Code::Busy, "skill_bundle_changed", "changed"))
            }
        },
    );
    assert_eq!(result.unwrap_err().code, Code::Busy);
    assert_eq!(fs::read(dir.join("SKILL.md")).unwrap(), b"local");
    assert_eq!(dir.parent().unwrap().read_dir().unwrap().count(), 1);
}

#[test]
fn staged_markdown_edited_during_the_last_guard_is_never_installed() {
    let t = tempdir().unwrap();
    let home = t.path();
    run(home, Request::Install(&[]));
    let dir = home.join(DIR);
    let original = fs::metadata(&dir).unwrap().ino();
    let result = sync(home, None, Request::Update { force: true }, &|| {
        if fs::metadata(&dir).unwrap().ino() == original
            && let Some(stage) = dir
                .parent()
                .unwrap()
                .read_dir()
                .unwrap()
                .flatten()
                .find(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with(".git-strata.stage-")
                })
        {
            fs::write(stage.path().join("SKILL.md"), "changed while verifying").unwrap();
        }
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(fs::metadata(&dir).unwrap().ino(), original);
    assert_embedded(&dir);
}

#[test]
fn a_file_in_place_of_a_skill_is_reported_without_blocking_real_copies() {
    let t = tempdir().unwrap();
    let home = t.path();
    let blocked = home.join(".claude/skills/git-strata");
    fs::create_dir_all(blocked.parent().unwrap()).unwrap();
    fs::write(&blocked, "mine").unwrap();
    assert_eq!(copy(home, "claude-code"), CopyStatus::Blocked);
    let error = sync(home, None, Request::Update { force: false }, &|| Ok(())).unwrap_err();
    assert_eq!(error.code, Code::NotDirectory);
    assert!(!home.join(".agents").exists());
    let cc = legacy(home, ".cc-switch/skills");
    let error = sync(home, None, Request::Daemon, &|| Ok(())).unwrap_err();
    let detail = error.detail.unwrap();
    assert_eq!(detail["reason"], "skill_blocked");
    assert_eq!(detail["updated"], json!(["cc-switch"]));
    assert_eq!(status(home).unwrap().last_error, Some(Code::NotDirectory));
    assert_eq!(fs::read(blocked).unwrap(), b"mine");
    assert_embedded(&cc);
}

#[test]
fn a_non_directory_parent_blocks_the_scan_but_not_independent_copies() {
    let t = tempdir().unwrap();
    let home = t.path();
    fs::create_dir(home.join(".claude")).unwrap();
    let file = home.join(".claude/skills");
    fs::write(&file, "local").unwrap();
    assert_eq!(copy(home, "claude-code"), CopyStatus::Blocked);
    let err = sync(home, None, Request::Update { force: false }, &|| Ok(())).unwrap_err();
    assert_eq!(err.detail.unwrap()["reason"], "skill_blocked");
    assert!(!home.join(".agents").exists());
    let cc = legacy(home, ".cc-switch/skills");
    let err = sync(home, None, Request::Cli, &|| Ok(())).unwrap_err();
    assert_eq!(err.detail.unwrap()["updated"], json!(["cc-switch"]));
    assert_embedded(&cc);
    assert_eq!(fs::read(file).unwrap(), b"local");
    assert!(!State::load(home).unwrap().0.checked_all);
}

#[test]
fn a_concurrent_opt_out_stops_automatic_copy_and_lock_publication() {
    for (step, leaf) in [(4, "git-strata"), (2, ".skill-lock.json")] {
        let t = tempdir().unwrap();
        let home = t.path();
        let dir = legacy(home, ".agents/skills");
        let lock = br#"{"skills":{"git-strata":{},"keep":{}}}"#;
        fs::write(home.join(LOCK), lock).unwrap();
        let state = home.join(STATE);
        fs::write(&state, r#"{"auto_update":true}"#).unwrap();
        at_rename(step, leaf, move || {
            let next = state.with_extension("new");
            fs::write(&next, r#"{"auto_update":false}"#).unwrap();
            fs::rename(next, &state).unwrap();
        });
        let result = sync(home, None, Request::Daemon, &|| Ok(()));
        strata_apfs::seams::set_before_open(None);
        assert_eq!(result.unwrap_err().code, Code::Busy);
        if leaf == "git-strata" {
            assert_eq!(fs::read(dir.join("SKILL.md")).unwrap(), b"local");
        } else {
            assert_embedded(&dir);
        }
        assert_eq!(fs::read(home.join(LOCK)).unwrap(), lock);
        assert!(!home.join(format!("{LOCK}.lock")).exists());
        assert!(!status(home).unwrap().auto_update);
    }
}

#[test]
fn a_bundle_replaced_at_the_exchange_cannot_publish_stale_content() {
    let t = tempdir().unwrap();
    let home = t.path();
    let dir = legacy(home, ".agents/skills");
    let info = home.join("Info.plist");
    fs::write(&info, VERSION).unwrap();
    let changed = info.clone();
    at_rename(4, "git-strata", move || {
        fs::write(&changed, "0.0.0").unwrap()
    });
    let result = sync(home, None, Request::Cli, &|| {
        if fs::read_to_string(&info).unwrap() == VERSION {
            Ok(())
        } else {
            Err(error(Code::Busy, "skill_bundle_changed", "changed"))
        }
    });
    strata_apfs::seams::set_before_open(None);
    let failure = result.unwrap_err();
    assert_eq!(failure.code, Code::Busy);
    assert_eq!(fs::read_to_string(dir.join("SKILL.md")).unwrap(), "local");
    assert!(!home.join(STATE).exists());
    let backup = failure.detail.unwrap()["backups"][0]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        fs::read(
            home.join(backup.strip_prefix("~/").unwrap())
                .join("SKILL.md")
        )
        .unwrap(),
        b"local"
    );
}

#[test]
fn a_failed_post_swap_guard_restores_the_exact_original_directory() {
    let t = tempdir().unwrap();
    let home = t.path();
    run(home, Request::Install(&[]));
    let dir = home.join(DIR);
    let name = path(DIR);
    let before = attrs(home, &name).unwrap().unwrap();
    let result = files::publish(
        home,
        "agents",
        &name,
        Some(&before),
        Some(&embedded_hashes()),
        &mut Changes::new(true),
        &|| {
            if fs::metadata(&dir).unwrap().ino() != before.inode {
                Err(error(Code::Busy, "skill_bundle_changed", "changed"))
            } else {
                Ok(())
            }
        },
    );
    assert_eq!(result.unwrap_err().code, Code::Busy);
    assert_eq!(fs::metadata(&dir).unwrap().ino(), before.inode);
    assert_embedded(&dir);
    assert_eq!(dir.parent().unwrap().read_dir().unwrap().count(), 1);
}

#[test]
fn losing_the_writer_lock_invalidates_publication() {
    let t = tempdir().unwrap();
    let home = t.path();
    let dir = legacy(home, ".agents/skills");
    let lock = home.join(files::WRITER);
    at_rename(4, "git-strata", move || {
        fs::rename(&lock, lock.with_extension("old")).unwrap();
        fs::write(&lock, "different lock").unwrap();
    });
    let result = sync(home, None, Request::Daemon, &|| Ok(()));
    strata_apfs::seams::set_before_open(None);
    assert_eq!(result.unwrap_err().code, Code::Busy);
    assert_eq!(fs::read(dir.join("SKILL.md")).unwrap(), b"local");
    assert!(!home.join(STATE).exists());
}

#[test]
fn rollback_does_not_displace_a_link_installed_after_the_exchange() {
    let t = tempdir().unwrap();
    let home = t.path();
    let dir = legacy(home, ".agents/skills");
    let old = fs::metadata(&dir).unwrap().ino();
    let outside = legacy(home, "outside");
    let live = dir.clone();
    let target = outside.clone();
    let moved = home.join("moved");
    strata_apfs::seams::set_before_open(Some(Box::new(move |step, name| {
        if step == 2 && name == "git-strata" && fs::symlink_metadata(&live).unwrap().ino() != old {
            strata_apfs::seams::set_before_open(None);
            fs::rename(&live, &moved).unwrap();
            symlink(&target, &live).unwrap();
        }
    })));
    let result = sync(home, None, Request::Daemon, &|| Ok(()));
    strata_apfs::seams::set_before_open(None);
    assert_eq!(result.unwrap_err().code, Code::Busy);
    assert_eq!(fs::read_link(&dir).unwrap(), outside);
    assert_embedded(&home.join("moved"));
    assert_eq!(fs::read(outside.join("SKILL.md")).unwrap(), b"local");
    assert!(
        dir.parent()
            .unwrap()
            .read_dir()
            .unwrap()
            .flatten()
            .any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".git-strata.backup-")
                    && fs::read(e.path().join("SKILL.md")).unwrap() == b"local"
            })
    );
}

#[test]
fn a_substituted_nonempty_stage_is_never_recursively_deleted() {
    let t = tempdir().unwrap();
    let home = t.path();
    run(home, Request::Install(&[]));
    let parent = home.join(".agents/skills");
    let root = parent.clone();
    strata_apfs::seams::set_before_open(Some(Box::new(move |step, name| {
        let stage = root.join(name);
        if step == 2 && name.to_string_lossy().starts_with(".git-strata.stage-") && stage.exists() {
            strata_apfs::seams::set_before_open(None);
            fs::rename(&stage, root.join("moved")).unwrap();
            fs::create_dir(&stage).unwrap();
            fs::write(stage.join("SKILL.md"), "not my stage").unwrap();
        }
    })));
    let result = sync(home, None, Request::Update { force: true }, &|| Ok(()));
    strata_apfs::seams::set_before_open(None);
    assert!(result.is_err());
    assert!(
        parent.join("moved").is_dir(),
        "stage substitution did not run: {result:?}"
    );
    assert_embedded(&home.join(DIR));
    assert!(parent.read_dir().unwrap().flatten().any(|e| {
        e.file_name()
            .to_string_lossy()
            .starts_with(".git-strata.stage-")
            && fs::read(e.path().join("SKILL.md")).unwrap() == b"not my stage"
    }));
}

#[test]
fn migration_never_publishes_tampered_staged_json() {
    let t = tempdir().unwrap();
    let home = t.path();
    legacy(home, ".agents/skills");
    let original = br#"{"skills":{"git-strata":{},"keep":{}}}"#;
    fs::write(home.join(LOCK), original).unwrap();
    let parent = home.join(".agents");
    at_rename(2, ".skill-lock.json", move || {
        let staged = parent
            .read_dir()
            .unwrap()
            .flatten()
            .find(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".skill-lock.json.tmp-")
            })
            .unwrap();
        fs::write(staged.path(), br#"{"skills":{}}"#).unwrap();
    });
    let result = sync(home, None, Request::Daemon, &|| Ok(()));
    strata_apfs::seams::set_before_open(None);
    assert!(result.is_err());
    assert_eq!(fs::read(home.join(LOCK)).unwrap(), original);
    assert!(!home.join(format!("{LOCK}.lock")).exists());
}

#[test]
fn migration_does_not_proceed_if_its_backup_disappears() {
    let t = tempdir().unwrap();
    let home = t.path();
    legacy(home, ".agents/skills");
    let original = br#"{"skills":{"git-strata":{},"keep":{}}}"#;
    fs::write(home.join(LOCK), original).unwrap();
    let parent = home.join(".agents");
    at_rename(2, ".skill-lock.json", move || {
        let backup = parent
            .read_dir()
            .unwrap()
            .flatten()
            .find(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".skill-lock.json.git-strata-backup-")
            })
            .unwrap();
        fs::remove_file(backup.path()).unwrap();
    });
    let result = sync(home, None, Request::Daemon, &|| Ok(()));
    strata_apfs::seams::set_before_open(None);
    assert!(result.is_err());
    assert_eq!(fs::read(home.join(LOCK)).unwrap(), original);
    assert!(!home.join(format!("{LOCK}.lock")).exists());
}

#[test]
fn a_lock_removed_at_publication_stays_absent() {
    let t = tempdir().unwrap();
    let home = t.path();
    legacy(home, ".agents/skills");
    let file = home.join(LOCK);
    fs::write(&file, br#"{"skills":{"git-strata":{}}}"#).unwrap();
    at_rename(2, ".skill-lock.json", move || {
        fs::remove_file(&file).unwrap()
    });
    let result = sync(home, None, Request::Daemon, &|| Ok(()));
    strata_apfs::seams::set_before_open(None);
    assert!(result.is_err());
    assert!(!home.join(LOCK).exists());
    assert!(!home.join(format!("{LOCK}.lock")).exists());
    assert!(
        !home.join(".agents").read_dir().unwrap().flatten().any(|e| e
            .file_name()
            .to_string_lossy()
            .starts_with(".skill-lock.json.tmp-"))
    );
}

#[test]
fn a_new_edit_to_the_live_lock_after_exchange_survives_rollback() {
    let t = tempdir().unwrap();
    let home = t.path();
    legacy(home, ".agents/skills");
    let lock = home.join(LOCK);
    let original = br#"{"skills":{"git-strata":{},"keep":{}}}"#;
    let newer = br#"{"skills":{"keep":{},"new":{}}}"#;
    fs::write(&lock, original).unwrap();
    let old = fs::metadata(&lock).unwrap().ino();
    let live = lock.clone();
    strata_apfs::seams::set_before_open(Some(Box::new(move |n, name| {
        if n == 1 && name == ".skill-lock.json" && fs::metadata(&live).unwrap().ino() != old {
            strata_apfs::seams::set_before_open(None);
            fs::write(&live, newer).unwrap();
        }
    })));
    let result = sync(home, None, Request::Daemon, &|| Ok(()));
    strata_apfs::seams::set_before_open(None);
    let detail = result.unwrap_err().detail.unwrap();
    assert!(
        detail["backups"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|p| p.as_str())
            .any(|p| {
                p.contains(".skill-lock.json.git-strata-backup-")
                    && fs::read(p).unwrap() == original
            })
    );
    assert_eq!(fs::read(lock).unwrap(), newer);
    assert!(!home.join(format!("{LOCK}.lock")).exists());
    assert!(
        !home.join(".agents").read_dir().unwrap().flatten().any(|e| e
            .file_name()
            .to_string_lossy()
            .starts_with(".skill-lock.json.tmp-"))
    );
}

#[test]
fn a_substituted_safety_clone_is_never_discarded() {
    let t = tempdir().unwrap();
    let home = t.path();
    let dir = legacy(home, ".agents/skills");
    let parent = home.join(".agents/skills");
    let root = parent.clone();
    strata_apfs::seams::set_before_open(Some(Box::new(move |n, name| {
        if n == 2
            && name
                .to_string_lossy()
                .starts_with(".git-strata.backup-initial-")
        {
            strata_apfs::seams::set_before_open(None);
            let snapshot = root.join(name);
            fs::rename(&snapshot, root.join("moved")).unwrap();
            fs::create_dir(&snapshot).unwrap();
            fs::write(snapshot.join("notes"), "new owner").unwrap();
        }
    })));
    let result = sync(home, None, Request::Daemon, &|| Ok(()));
    strata_apfs::seams::set_before_open(None);
    assert!(result.is_err());
    assert_eq!(fs::read(dir.join("SKILL.md")).unwrap(), b"local");
    assert!(parent.read_dir().unwrap().flatten().any(|e| {
        e.file_name()
            .to_string_lossy()
            .starts_with(".git-strata.backup-initial-")
            && fs::read(e.path().join("notes")).unwrap() == b"new owner"
    }));
}

#[test]
fn a_late_edit_inside_a_safety_clone_survives_cleanup() {
    let t = tempdir().unwrap();
    let home = t.path();
    let dir = legacy(home, ".agents/skills");
    fs::create_dir(dir.join("notes")).unwrap();
    fs::write(dir.join("notes/local"), "before").unwrap();
    let parent = dir.parent().unwrap().to_owned();
    at_rename(4, "git-strata", move || {
        let clone = parent
            .read_dir()
            .unwrap()
            .flatten()
            .find(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".git-strata.backup-initial-")
            })
            .unwrap();
        fs::write(clone.path().join("notes/local"), "other writer").unwrap();
    });
    let result = sync(home, None, Request::Daemon, &|| Ok(()));
    strata_apfs::seams::set_before_open(None);
    let saved = dir
        .parent()
        .unwrap()
        .read_dir()
        .unwrap()
        .flatten()
        .find(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".git-strata.backup-initial-")
                && fs::read(e.path().join("notes/local")).unwrap() == b"other writer"
        })
        .expect("the other writer's file must survive");
    let detail = result.unwrap_err().detail.unwrap();
    assert!(detail["backups"].as_array().unwrap().iter().any(|path| {
        path.as_str()
            .and_then(|s| s.strip_prefix("~/"))
            .is_some_and(|s| home.join(s) == saved.path())
    }));
    assert_eq!(fs::read(dir.join("notes/local")).unwrap(), b"before");
}

#[test]
fn a_pending_external_lock_creation_cannot_consume_the_migration() {
    for body in [None, Some(r#"{"skills":{"other":{}}}"#)] {
        let t = tempdir().unwrap();
        let home = t.path();
        legacy(home, ".agents/skills");
        let mutex = home.join(format!("{LOCK}.lock"));
        fs::write(&mutex, "external").unwrap();
        if let Some(text) = body {
            fs::write(home.join(LOCK), text).unwrap();
        }
        let result = sync(home, None, Request::Cli, &|| Ok(()));
        assert_eq!(result.unwrap_err().code, Code::Busy);
        assert_eq!(fs::read(&mutex).unwrap(), b"external");
        assert_eq!(fs::read_to_string(home.join(LOCK)).ok().as_deref(), body);
        assert!(State::load(home).unwrap().0.migrated_locks.is_empty());
        fs::write(
            home.join(LOCK),
            br#"{"skills":{"git-strata":{},"other":{}}}"#,
        )
        .unwrap();
        fs::remove_file(mutex).unwrap();
        assert_eq!(run(home, Request::Cli).backups.len(), 1);
        assert_eq!(
            fs::read(home.join(LOCK)).unwrap(),
            br#"{"skills":{"other":{}}}"#
        );
    }
}

#[test]
fn a_writer_starting_during_a_no_op_lock_read_is_retryable() {
    let t = tempdir().unwrap();
    let home = t.path();
    legacy(home, ".agents/skills");
    let lock = home.join(LOCK);
    fs::write(&lock, br#"{"skills":{"keep":{}}}"#).unwrap();
    let mutex = home.join(format!("{LOCK}.lock"));
    let pending = mutex.clone();
    at_rename(1, ".skill-lock.json", move || {
        fs::write(&pending, "external").unwrap()
    });
    let result = sync(home, None, Request::Cli, &|| Ok(()));
    strata_apfs::seams::set_before_open(None);
    assert_eq!(result.unwrap_err().code, Code::Busy);
    assert_eq!(fs::read(&mutex).unwrap(), b"external");
    assert!(State::load(home).unwrap().0.migrated_locks.is_empty());
}

#[test]
fn losing_the_safety_clone_at_the_exchange_cancels_the_update() {
    let t = tempdir().unwrap();
    let home = t.path();
    let dir = legacy(home, ".agents/skills");
    let parent = home.join(".agents/skills");
    at_rename(4, "git-strata", move || {
        let clone = parent
            .read_dir()
            .unwrap()
            .flatten()
            .find(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".git-strata.backup-initial-")
            })
            .unwrap();
        fs::remove_dir_all(clone.path()).unwrap();
    });
    let result = sync(home, None, Request::Daemon, &|| Ok(()));
    strata_apfs::seams::set_before_open(None);
    let detail = result.unwrap_err().detail.unwrap();
    assert!(detail["backups"].as_array().is_none_or(Vec::is_empty));
    assert_eq!(fs::read(dir.join("SKILL.md")).unwrap(), b"local");
    assert_eq!(dir.parent().unwrap().read_dir().unwrap().count(), 1);
}

#[test]
fn an_earlier_blocked_copy_does_not_hide_another_agents_recovery_path() {
    let t = tempdir().unwrap();
    let home = t.path();
    run(home, Request::Install(&["cc-switch".into()]));
    fs::create_dir_all(home.join(".claude/skills")).unwrap();
    fs::write(home.join(".claude/skills/git-strata"), "blocked").unwrap();
    let parent = home.join(".cc-switch/skills");
    // Between the unlink hook and the final attribute read of the displaced file.
    at_rename(4, "SKILL.md", move || {
        let stage = parent
            .read_dir()
            .unwrap()
            .flatten()
            .find(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".git-strata.stage-")
            })
            .unwrap();
        fs::write(stage.path().join("SKILL.md"), "late change").unwrap();
    });
    let result = sync(home, None, Request::Update { force: true }, &|| Ok(()));
    strata_apfs::seams::set_before_open(None);
    let detail = result.unwrap_err().detail.unwrap();
    assert_eq!(detail["reason"], "skill_blocked");
    assert_eq!(detail["updated"], json!(["cc-switch"]));
    let backup = detail["backups"][0].as_str().unwrap();
    let saved = home.join(backup.strip_prefix("~/").unwrap_or(backup));
    assert_eq!(fs::read(saved.join("SKILL.md")).unwrap(), b"late change");
    assert_embedded(&home.join(".cc-switch/skills/git-strata"));
}

#[test]
fn a_partial_refresh_reports_backups_even_when_saving_state_fails() {
    let t = tempdir().unwrap();
    let home = t.path();
    legacy(home, ".agents/skills");
    let state = home.join(STATE);
    at_rename(2, ".git-strata-skill.json", move || {
        fs::write(&state, r#"{"auto_update":false}"#).unwrap()
    });
    let result = sync(home, None, Request::Update { force: false }, &|| Ok(()));
    strata_apfs::seams::set_before_open(None);
    let detail = result.unwrap_err().detail.unwrap();
    assert_eq!(detail["updated"], json!(["agents"]));
    let backup = detail["backups"][0].as_str().unwrap();
    assert_eq!(
        fs::read(
            home.join(backup.strip_prefix("~/").unwrap())
                .join("SKILL.md")
        )
        .unwrap(),
        b"local"
    );
    assert!(!status(home).unwrap().auto_update);
}

#[test]
fn lock_migration_preserves_unrelated_bytes_and_only_runs_once_per_path() {
    let t = tempdir().unwrap();
    let home = t.path();
    let original = "{\r\n  \"version\": 3,\r\n  \"skills\": {\r\n    \"z\": {\"n\":1.00},\r\n    \"git-strata\": {\"nested\":[\"},\",1]},\r\n    \"a\": {\"git-strata\":true}\r\n  },\r\n  \"extra\": true\r\n}\r\n";
    let expected = original.replace("    \"git-strata\": {\"nested\":[\"},\",1]},\r\n", "");
    legacy(home, ".cc-switch/skills");
    let xdg = home.join("custom");
    let external = xdg.join("skills/.skill-lock.json");
    fs::create_dir_all(external.parent().unwrap()).unwrap();
    fs::create_dir_all(home.join(".agents")).unwrap();
    fs::write(home.join(LOCK), original).unwrap();
    fs::write(&external, original).unwrap();
    let changes = sync(home, Some(&xdg), Request::Cli, &|| Ok(())).unwrap();
    assert_eq!(fs::read_to_string(&external).unwrap(), expected);
    assert_eq!(fs::read_to_string(&changes.backups[1]).unwrap(), original);
    assert_eq!(fs::read_to_string(home.join(LOCK)).unwrap(), original);
    let changes = run(home, Request::Cli);
    assert_eq!(fs::read_to_string(home.join(LOCK)).unwrap(), expected);
    assert_eq!(fs::read_to_string(&changes.backups[0]).unwrap(), original);
    fs::write(home.join(LOCK), original).unwrap();
    assert!(run(home, Request::Daemon).backups.is_empty());
    assert_eq!(fs::read_to_string(home.join(LOCK)).unwrap(), original);
}

#[test]
fn migration_failure_records_a_safe_warning_and_a_success_clears_it() {
    let t = tempdir().unwrap();
    let home = t.path();
    legacy(home, ".agents/skills");
    let file = home.join(LOCK);
    fs::write(&file, "{").unwrap();
    assert_eq!(
        sync(home, None, Request::Daemon, &|| Ok(()))
            .unwrap_err()
            .code,
        Code::Corrupt
    );
    assert_eq!(fs::read(&file).unwrap(), b"{");
    assert_eq!(status(home).unwrap().last_error, Some(Code::Corrupt));
    fs::write(&file, r#"{"skills":{"git-strata":{}}}"#).unwrap();
    fs::write(home.join(format!("{LOCK}.lock")), "external").unwrap();
    assert_eq!(
        sync(home, None, Request::Daemon, &|| Ok(()))
            .unwrap_err()
            .code,
        Code::Busy
    );
    assert_eq!(
        fs::read(home.join(format!("{LOCK}.lock"))).unwrap(),
        b"external"
    );
    fs::remove_file(home.join(format!("{LOCK}.lock"))).unwrap();
    run(home, Request::Daemon);
    assert_eq!(fs::read(&file).unwrap(), br#"{"skills":{}}"#);
    assert_eq!(status(home).unwrap().last_error, None);
}

#[test]
fn scoped_install_does_not_change_other_agents_or_consume_the_cli_fallback() {
    let t = tempdir().unwrap();
    let home = t.path();
    let cc = legacy(home, ".cc-switch/skills");
    set_auto_update(home, false).unwrap();
    let result = run(home, Request::Install(&["claude-code".into()]));
    assert_eq!(result.updated, ["claude-code"]);
    assert_eq!(fs::read(cc.join("SKILL.md")).unwrap(), b"local");
    assert_eq!(copy(home, "cc-switch"), CopyStatus::Unmanaged);
    set_auto_update(home, true).unwrap();
    assert_eq!(run(home, Request::Cli).updated, ["cc-switch"]);
    assert_embedded(&cc);
}

#[test]
fn an_unrelated_linked_parent_is_not_skill_drift_or_an_install_destination() {
    let t = tempdir().unwrap();
    let home = t.path();
    let other = home.join("other");
    fs::create_dir(&other).unwrap();
    symlink(&other, home.join(".config")).unwrap();
    assert!(!copy(home, "opencode").drift());
    let args = ["opencode".into()];
    assert!(sync(home, None, Request::Install(&args), &|| Ok(())).is_err());
    assert_eq!(fs::read_dir(other).unwrap().count(), 0);
}

#[test]
fn existing_unrelated_lock_is_byte_identical_even_when_migration_runs() {
    let t = tempdir().unwrap();
    let home = t.path();
    fs::create_dir(home.join(".agents")).unwrap();
    let file = home.join(LOCK);
    let body = br#"{ "skills": { "other": { "git-strata": "leave alone" } }, "version": 3 }"#;
    fs::write(&file, body).unwrap();
    let ino = fs::metadata(&file).unwrap().ino();
    let changes = run(home, Request::Install(&[]));
    assert!(changes.backups.is_empty());
    assert_eq!(fs::metadata(&file).unwrap().ino(), ino);
    assert_eq!(fs::read(file).unwrap(), body);
}

#[test]
fn in_place_edit_during_staging_is_never_discarded() {
    let t = tempdir().unwrap();
    let home = t.path();
    run(home, Request::Install(&[]));
    let dir = path(DIR);
    let before = attrs(home, &dir).unwrap();
    let file = home.join(DIR).join("SKILL.md");
    let result = files::publish(
        home,
        "agents",
        &dir,
        before.as_ref(),
        Some(&embedded_hashes()),
        &mut Changes::new(true),
        &|| {
            fs::write(&file, "late edit").unwrap();
            Ok(())
        },
    );
    assert_eq!(result.unwrap_err().code, Code::Busy);
    assert_eq!(fs::read(&file).unwrap(), b"late edit");
    assert_eq!(home.join(".agents/skills").read_dir().unwrap().count(), 1);
    assert_eq!(run(home, Request::Daemon).backups.len(), 1);
}

#[test]
fn a_link_swapped_in_at_the_last_rename_is_preserved() {
    let t = tempdir().unwrap();
    let home = t.path();
    run(home, Request::Install(&[]));
    let dir = home.join(DIR);
    let outside = legacy(home, "other");
    let original = home.join("moved");
    let late = dir.clone();
    let target = outside.clone();
    // rename_rooted resolves two two-component parents before the landing.
    strata_apfs::seams::set_before_open(Some(Box::new(move |step, name| {
        if step == 4 && name == "git-strata" && !original.exists() {
            fs::rename(&late, &original).unwrap();
            symlink(&target, &late).unwrap();
        }
    })));
    let result = sync(home, None, Request::Update { force: true }, &|| Ok(()));
    strata_apfs::seams::set_before_open(None);
    assert!(result.is_err());
    assert_eq!(fs::read_link(&dir).unwrap(), outside);
    assert_eq!(fs::read(outside.join("SKILL.md")).unwrap(), b"local");
    assert_embedded(&home.join("moved"));
    assert_eq!(dir.parent().unwrap().read_dir().unwrap().count(), 1);
}

#[test]
fn links_inside_a_modified_copy_are_backed_up_as_links() {
    let t = tempdir().unwrap();
    let home = t.path();
    run(home, Request::Install(&[]));
    let outside = home.join("outside");
    fs::write(&outside, "leave me alone").unwrap();
    let file = home.join(DIR).join("sync.md");
    fs::remove_file(&file).unwrap();
    symlink(&outside, &file).unwrap();
    assert_eq!(copy(home, "agents"), CopyStatus::Modified);
    let changes = run(home, Request::Daemon);
    let saved = home.join(changes.backups[0].strip_prefix("~/").unwrap());
    assert_eq!(fs::read_link(saved.join("sync.md")).unwrap(), outside);
    assert_eq!(fs::read(outside).unwrap(), b"leave me alone");
    assert_embedded(&home.join(DIR));
}

#[test]
fn migration_refuses_a_symlinked_lock_without_touching_its_target() {
    let t = tempdir().unwrap();
    let home = t.path();
    legacy(home, ".agents/skills");
    let other = home.join("other.json");
    let text = br#"{"skills":{"git-strata":{}}}"#;
    fs::write(&other, text).unwrap();
    symlink(&other, home.join(LOCK)).unwrap();
    let e = sync(home, None, Request::Daemon, &|| Ok(())).unwrap_err();
    assert_eq!(e.code, Code::NotFile);
    assert!(home.join(LOCK).is_symlink());
    assert_eq!(fs::read(&other).unwrap(), text);
    assert_eq!(status(home).unwrap().last_error, Some(Code::NotFile));
}

/// The transfer seam counts the parent components of both rooted paths.
fn at_rename(step: usize, leaf: &'static str, race: impl Fn() + 'static) {
    strata_apfs::seams::set_before_open(Some(Box::new(move |n, name| {
        if n == step && name == leaf {
            strata_apfs::seams::set_before_open(None);
            race();
        }
    })));
}

#[test]
fn substituting_the_staging_tree_cannot_discard_the_original() {
    let t = tempdir().unwrap();
    let home = t.path();
    run(home, Request::Install(&[]));
    let dir = home.join(DIR);
    let ino = fs::metadata(&dir).unwrap().ino();
    let parent = home.join(".agents/skills");
    let outside = legacy(home, "outside");
    let target = outside.clone();
    at_rename(4, "git-strata", move || {
        let stage = fs::read_dir(&parent)
            .unwrap()
            .flatten()
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".git-strata.stage-")
            })
            .unwrap()
            .path();
        fs::rename(&stage, parent.join("moved-by-another-writer")).unwrap();
        symlink(&target, &stage).unwrap();
    });
    let result = sync(home, None, Request::Update { force: true }, &|| Ok(()));
    strata_apfs::seams::set_before_open(None);
    assert!(result.is_err());
    assert!(!dir.is_symlink());
    assert_eq!(fs::metadata(&dir).unwrap().ino(), ino);
    assert_embedded(&dir);
    assert_eq!(fs::read(outside.join("SKILL.md")).unwrap(), b"local");
}

#[test]
fn the_permanent_backup_includes_an_edit_after_the_safety_clone() {
    let t = tempdir().unwrap();
    let home = t.path();
    let dir = legacy(home, ".agents/skills");
    let ino = fs::metadata(&dir).unwrap().ino();
    let local = dir.join("SKILL.md");
    at_rename(4, "git-strata", move || {
        fs::write(&local, "after clone").unwrap()
    });
    let changes = run(home, Request::Daemon);
    strata_apfs::seams::set_before_open(None);
    let saved = home.join(changes.backups[0].strip_prefix("~/").unwrap());
    assert_eq!(fs::metadata(&saved).unwrap().ino(), ino);
    assert_eq!(fs::read(saved.join("SKILL.md")).unwrap(), b"after clone");
    assert_embedded(&dir);
    assert_eq!(dir.parent().unwrap().read_dir().unwrap().count(), 2);
}

#[test]
fn a_concurrent_lock_edit_at_the_swap_preserves_unrelated_entries() {
    let t = tempdir().unwrap();
    let home = t.path();
    legacy(home, ".agents/skills");
    let file = home.join(LOCK);
    fs::write(&file, br#"{"skills":{"git-strata":{}}}"#).unwrap();
    let modified = br#"{"skills":{"git-strata":{},"keep":{}}}"#;
    let local = file.clone();
    at_rename(2, ".skill-lock.json", move || {
        fs::write(&local, modified).unwrap()
    });
    let result = sync(home, None, Request::Daemon, &|| Ok(()));
    strata_apfs::seams::set_before_open(None);
    assert_eq!(result.unwrap_err().code, Code::Busy);
    assert_eq!(fs::read(&file).unwrap(), modified);
    assert!(!home.join(format!("{LOCK}.lock")).exists());
    run(home, Request::Daemon);
    assert_eq!(fs::read(file).unwrap(), br#"{"skills":{"keep":{}}}"#);
}

#[test]
fn an_unreadable_agent_does_not_prevent_other_copies_from_updating() {
    let t = tempdir().unwrap();
    let home = t.path();
    let bad = legacy(home, ".claude/skills").join("SKILL.md");
    let cc = legacy(home, ".cc-switch/skills");
    let gemini = legacy(home, ".gemini/config/skills");
    fs::create_dir_all(home.join(".agents")).unwrap();
    fs::write(
        home.join(LOCK),
        br#"{"skills":{"git-strata":{},"other":{}}}"#,
    )
    .unwrap();
    let bad_file = bad.clone();
    strata_apfs::seams::set_before_open(Some(Box::new(move |n, name| {
        if n == 3 && name == "SKILL.md" {
            strata_apfs::seams::set_before_open(None);
            fs::remove_file(&bad_file).unwrap();
            symlink("missing", &bad_file).unwrap();
        }
    })));
    let result = sync(home, None, Request::Daemon, &|| Ok(()));
    strata_apfs::seams::set_before_open(None);
    assert_eq!(
        result.unwrap_err().detail.unwrap()["updated"],
        json!(["cc-switch", "gemini"])
    );
    assert!(bad.is_symlink());
    assert_embedded(&cc);
    assert_embedded(&gemini);
    let (state, _) = State::load(home).unwrap();
    assert!(state.last_error.is_some());
    assert!(!state.checked_all);
    assert!(state.hashes.contains_key("cc-switch"));
    assert!(state.hashes.contains_key("gemini"));
    assert!(!state.hashes.contains_key("claude-code"));
    assert_eq!(
        fs::read(home.join(LOCK)).unwrap(),
        br#"{"skills":{"other":{}}}"#
    );
    assert_eq!(run(home, Request::Cli).updated, ["claude-code"]);
    assert!(status(home).unwrap().last_error.is_none());
}
