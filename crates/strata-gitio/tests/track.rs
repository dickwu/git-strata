//! `Git::track` (§5.7): files of a workspace put into its own index.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::*;
use strata_gitio::Git;
use strata_types::{Code, CommitOid, RepoPath, TreeOid};

fn rp(s: &str) -> RepoPath {
    RepoPath::try_from(s.to_owned()).unwrap()
}

/// A workspace attached to a shadow repository of `main`.
struct Ws {
    sb: Sandbox,
    main: PathBuf,
    git: Git,
    ws: PathBuf,
}

impl Ws {
    fn new(prepare: impl FnOnce(&Sandbox, &Path)) -> Ws {
        let sb = Sandbox::new();
        let main = sb.init_repo("main");
        prepare(&sb, &main);
        let git = sb.open(&main);
        let shadow = git.ensure_shadow(&sb.path("s.git")).unwrap();
        let tree = TreeOid::try_from(sb.tree_of(&main, "HEAD")).unwrap();
        let head = CommitOid::try_from(sb.head(&main)).unwrap();
        let (tmp, ws) = (sb.path("tmp"), sb.path("ws"));
        git.export_tree(&tree, &tmp).unwrap();
        git.attach_worktree(&shadow, 1, &head, &tmp, &ws).unwrap();
        fs::rename(&tmp, &ws).unwrap();
        Ws { sb, main, git, ws }
    }

    fn staged(&self) -> String {
        self.sb
            .git(&self.ws, &["diff", "--cached", "--name-status"])
    }
}

/// Ignored files as well: that is what a plain `git add` would refuse.
#[test]
fn named_files_go_into_the_index_and_nothing_else_changes() {
    let w = Ws::new(|sb, main| {
        sb.commit_file(main, ".gitignore", b"*.gen\n", "ignore");
    });
    for (path, bytes) in [
        ("new.txt", "new\n"),
        ("out/a.gen", "generated\n"),
        ("odd \n name", "odd\n"),
        ("left.txt", "not named\n"),
    ] {
        w.sb.write(&w.ws, path, bytes.as_bytes());
    }
    w.sb.write(&w.ws, "README.md", b"changed, not staged\n");
    let index = fs::read(w.main.join(".git/index")).unwrap();

    w.git.track(&w.ws, &[]).unwrap();
    assert_eq!(w.staged(), "", "no paths, no change");
    let paths = ["new.txt", "out/a.gen", "odd \n name"].map(rp);
    w.git.track(&w.ws, &paths).unwrap();

    assert_eq!(w.staged(), "A\tnew.txt\nA\t\"odd \\n name\"\nA\tout/a.gen");
    let status = w.sb.git(&w.ws, &["status", "--porcelain", "-uall"]);
    assert!(status.contains("?? left.txt"), "{status}");
    let oid = w.sb.git(&w.ws, &["rev-parse", ":out/a.gen"]);
    let there = |repo: &Path| {
        let out = w.sb.git_output(repo, &["cat-file", "-e", &oid]);
        out.status.success()
    };
    assert!(there(&w.ws) && !there(&w.main), "only the shadow has it");
    assert_eq!(fs::read(w.main.join(".git/index")).unwrap(), index);
}

/// A directory where the commit has a file: the file's entry has to go.
#[test]
fn a_path_below_a_tracked_file_replaces_it() {
    let w = Ws::new(|sb, main| {
        sb.commit_file(main, "a", b"file\n", "a");
    });
    fs::remove_file(w.ws.join("a")).unwrap();
    w.sb.write(&w.ws, "a/b", b"below\n");
    w.git.track(&w.ws, &[rp("a/b")]).unwrap();
    assert_eq!(w.staged(), "D\ta\nA\ta/b");
}

#[test]
fn a_checkout_of_a_person_is_refused_and_a_missing_file_is_an_error() {
    let w = Ws::new(|_, _| {});
    w.sb.write(&w.main, "new.txt", b"new\n");
    let index = fs::read(w.main.join(".git/index")).unwrap();
    let e = w.git.track(&w.main, &[rp("new.txt")]).unwrap_err();
    assert_eq!(
        (e.code, reason(&e).as_deref()),
        (Code::InvalidInput, Some("human-worktree"))
    );
    assert_eq!(fs::read(w.main.join(".git/index")).unwrap(), index);
    assert!(w.git.track(&w.ws, &[rp("none.txt")]).is_err());
    assert_eq!(w.staged(), "");
}
