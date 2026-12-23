//! `Git::tree_changes`: the difference of two trees, path by path.
mod common;

use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

use common::*;
use strata_gitio::{TreeChange, TreeSide};
use strata_types::{Code, TreeOid};

fn tree(sb: &Sandbox, repo: &Path) -> TreeOid {
    sb.git(repo, &["add", "-A"]);
    TreeOid::try_from(sb.git(repo, &["write-tree"]).trim().to_owned()).unwrap()
}

/// `path old-mode new-mode`, with `-` for "not there".
fn shown(changes: &[TreeChange]) -> Vec<String> {
    let mode = |s: &Option<TreeSide>| s.as_ref().map_or("-".into(), |s| format!("{:o}", s.mode));
    let row = |c: &TreeChange| format!("{} {} {}", c.path, mode(&c.old), mode(&c.new));
    changes.iter().map(row).collect()
}

#[test]
fn every_kind_of_change_is_named_with_mode_and_object() {
    let sb = Sandbox::new();
    let repo = sb.init_repo("r");
    for (path, content) in [
        ("edit", "1\n"),
        ("exec", "2\n"),
        ("gone", "3\n"),
        ("link", "4\n"),
        ("old name", "a file that only moves\n"),
        ("turns", "5\n"),
        ("same", "6\n"),
    ] {
        sb.write(&repo, path, content.as_bytes());
    }
    let before = tree(&sb, &repo);

    sb.write(&repo, "edit", b"changed\n");
    let exec = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(repo.join("exec"), exec).unwrap();
    std::fs::remove_file(repo.join("gone")).unwrap();
    std::fs::remove_file(repo.join("link")).unwrap();
    symlink("edit", repo.join("link")).unwrap();
    std::fs::rename(repo.join("old name"), repo.join("neuer näme")).unwrap();
    std::fs::remove_file(repo.join("turns")).unwrap();
    sb.write(&repo, "turns/into a dir", b"7\n");
    let after = tree(&sb, &repo);

    let git = sb.open(&repo);
    let changes = git.tree_changes(&before, &after).unwrap();
    assert_eq!(
        shown(&changes),
        [
            "edit 100644 100644",
            "exec 100644 100755",
            "gone 100644 -",
            "link 100644 120000",
            "neuer näme - 100644",
            "old name 100644 -",
            "turns 100644 -",
            "turns/into a dir - 100644",
        ]
    );
    let blob = |rev: &str| sb.git(&repo, &["rev-parse", rev]).trim().to_owned();
    let edit = &changes[0];
    assert_eq!(
        edit.old.as_ref().unwrap().oid,
        blob(&format!("{before}:edit"))
    );
    assert_eq!(
        edit.new.as_ref().unwrap().oid,
        blob(&format!("{after}:edit"))
    );
}

#[test]
fn equal_trees_have_no_change_and_a_missing_tree_is_an_error() {
    let sb = Sandbox::new();
    let repo = sb.init_repo("r");
    sb.write(&repo, "a", b"1\n");
    let t = tree(&sb, &repo);
    let git = sb.open(&repo);
    assert_eq!(git.tree_changes(&t, &t).unwrap(), []);
    let missing = TreeOid::try_from("0".repeat(39) + "1").unwrap();
    assert_eq!(
        git.tree_changes(&t, &missing).unwrap_err().code,
        Code::Unknown
    );
}
