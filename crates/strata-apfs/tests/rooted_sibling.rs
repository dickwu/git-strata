//! Both ends of a backup or a guarded exchange stay under the resolved parent.
use std::fs;
use std::os::unix::fs::{MetadataExt, symlink};

use strata_apfs::{
    RenameMode, attrs_of, clone_sibling_rooted, remove_rooted_checked, rename_rooted_guarded,
    seams::set_before_open,
};
use strata_types::{Code, RepoPath, StrataError};

fn path(name: &str) -> RepoPath {
    RepoPath::try_from(name.to_owned()).unwrap()
}

#[test]
fn a_sibling_backup_pins_the_source_and_destination_before_a_parent_change() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    for parent in ["skills", "outside"] {
        fs::create_dir_all(root.join(parent).join("original")).unwrap();
        fs::write(root.join(parent).join("original/file"), parent).unwrap();
    }
    let src = path("skills/original");
    let dst = path("skills/backup");
    assert_eq!(
        clone_sibling_rooted(root, &src, &path("outside/backup"))
            .unwrap_err()
            .code,
        Code::InvalidInput
    );
    let home = root.to_path_buf();
    set_before_open(Some(Box::new(move |_, leaf| {
        if leaf == "backup" {
            set_before_open(None);
            fs::rename(home.join("skills"), home.join("moved")).unwrap();
            symlink(home.join("outside"), home.join("skills")).unwrap();
        }
    })));
    let inode = clone_sibling_rooted(root, &src, &dst).unwrap();
    set_before_open(None);
    assert_eq!(
        inode,
        fs::metadata(root.join("moved/backup")).unwrap().ino()
    );
    assert_eq!(fs::read(root.join("moved/backup/file")).unwrap(), b"skills");
    assert!(!root.join("outside/backup").exists());
    assert!(clone_sibling_rooted(root, &src, &dst).is_err());
    assert!(!root.join("outside/backup").exists());
}

#[test]
fn a_failed_landing_check_leaves_both_names_untouched() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    fs::write(root.join("staged"), "new").unwrap();
    for mode in [RenameMode::Excl, RenameMode::Swap] {
        if mode == RenameMode::Swap {
            fs::write(root.join("live"), "old").unwrap();
        }
        let err = rename_rooted_guarded(root, &path("staged"), &path("live"), mode, || {
            Err(StrataError::new(Code::Busy, "operation cancelled"))
        })
        .unwrap_err();
        assert_eq!(err.code, Code::Busy);
        assert_eq!(fs::read(root.join("staged")).unwrap(), b"new");
        if mode == RenameMode::Swap {
            assert_eq!(fs::read(root.join("live")).unwrap(), b"old");
        } else {
            assert!(!root.join("live").exists());
        }
    }
}

#[test]
fn cleanup_checks_the_actual_entry_in_the_pinned_parent_at_unlink() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let leaf = path("stage/file");
    let stage = path("stage");
    fs::create_dir(root.join("stage")).unwrap();
    let dir = attrs_of(root, &stage).unwrap();
    for edit in [true, false] {
        let file = root.join("stage/file");
        fs::write(&file, "mine").unwrap();
        let before = attrs_of(root, &leaf).unwrap();
        let target = file.clone();
        set_before_open(Some(Box::new(move |_, name| {
            if name == "file" {
                set_before_open(None);
                if !edit {
                    fs::rename(&target, target.with_extension("old")).unwrap();
                }
                fs::write(&target, "new content").unwrap();
            }
        })));
        let e = remove_rooted_checked(root, &leaf, &before).unwrap_err();
        set_before_open(None);
        assert_eq!(e.code, Code::Busy);
        assert_eq!(fs::read(&file).unwrap(), b"new content");
        remove_rooted_checked(root, &leaf, &attrs_of(root, &leaf).unwrap()).unwrap();
    }
    assert_eq!(
        remove_rooted_checked(root, &stage, &dir).unwrap_err().code,
        Code::NotEmpty
    );
    fs::remove_file(root.join("stage/file.old")).unwrap();
    remove_rooted_checked(root, &stage, &dir).unwrap();
    assert!(!root.join("stage").exists());
}
