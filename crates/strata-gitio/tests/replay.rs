//! `Git::replay_commits` (daemon.md D18).

mod common;

use std::fs;

use common::*;
use strata_gitio::LANDED_COPY_LIMIT;
use strata_types::{Code, CommitOid, RepoName, SessionId};

fn oid(s: &str) -> CommitOid {
    CommitOid::try_from(s.to_string()).unwrap()
}

fn rn(s: &str) -> RepoName {
    RepoName::try_from(s.to_string()).unwrap()
}

fn sid(s: &str) -> SessionId {
    SessionId::try_from(s.to_string()).unwrap()
}

/// Auto-close §2.1: `r` with main at `a`, `chain` = a → C with `message`,
/// and the copy of C replayed onto `origin` = a → o. Returns (repo, c, copy).
fn replayed_with(sb: &Sandbox, message: &str) -> (std::path::PathBuf, CommitOid, CommitOid) {
    let repo = sb.init_repo("r");
    let a = sb.head(&repo);
    sb.git(&repo, &["checkout", "-q", "-b", "chain"]);
    let c = sb.commit_file(&repo, "x.txt", b"x\n", message);
    sb.git(&repo, &["checkout", "-q", "-b", "origin", &a]);
    let o = sb.commit_file(&repo, "README.md", b"hello\nfrom origin\n", "o1");
    let copy = sb
        .open(&repo)
        .replay_commits(&oid(&a), &oid(&c), &oid(&o))
        .unwrap();
    assert_ne!(copy, oid(&c));
    (repo, oid(&c), copy)
}

const GROUP_MESSAGE: &str =
    "fix\n\nsessions: s-aaaaaaaa, s-bbbbbbbb\npaths: 1\nStrata-Publish: 41 (r)\n";

#[test]
fn landed_copy_finds_a_replayed_commit() {
    let sb = Sandbox::new();
    let (repo, c, copy) = replayed_with(&sb, GROUP_MESSAGE);
    let g = sb.open(&repo);
    // A group's `sessions: s-a, s-b`: found for either.
    for s in ["s-aaaaaaaa", "s-bbbbbbbb"] {
        assert_eq!(
            g.landed_copy(41, &rn("r"), &sid(s), &c, &copy).unwrap(),
            Some(copy.clone())
        );
    }
    assert_eq!(
        g.landed_copy(42, &rn("r"), &sid("s-aaaaaaaa"), &c, &copy)
            .unwrap(),
        None,
        "another publish"
    );
    assert_eq!(
        g.landed_copy(41, &rn("q"), &sid("s-aaaaaaaa"), &c, &copy)
            .unwrap(),
        None,
        "another repo"
    );
    assert_eq!(
        g.landed_copy(41, &rn("r"), &sid("s-aaaaaaaa"), &c, &c)
            .unwrap(),
        None,
        "the commit itself is no copy"
    );
}

#[test]
fn landed_copy_needs_the_session_trailer() {
    // Another store's publish with the same id names another session.
    let sb = Sandbox::new();
    let msg = "fix\n\nsessions: s-otherxxx\npaths: 1\nStrata-Publish: 41 (r)\n";
    let (repo, c, copy) = replayed_with(&sb, msg);
    let g = sb.open(&repo);
    assert_eq!(
        g.landed_copy(41, &rn("r"), &sid("s-aaaaaaaa"), &c, &copy)
            .unwrap(),
        None
    );

    // A subject-only commit, older than the trailer, names no session.
    let sb = Sandbox::new();
    let (repo, c, copy) = replayed_with(&sb, "strata publish 41 (r)");
    let g = sb.open(&repo);
    assert_eq!(
        g.landed_copy(41, &rn("r"), &sid("s-aaaaaaaa"), &c, &copy)
            .unwrap(),
        None
    );
}

#[test]
fn landed_copy_none_when_the_commit_is_pruned() {
    let sb = Sandbox::new();
    let (repo, _c, copy) = replayed_with(&sb, GROUP_MESSAGE);
    let g = sb.open(&repo);
    let gone = oid(&"1".repeat(40));
    assert_eq!(
        g.merge_base(&gone, &copy).unwrap_err().code,
        Code::NoSuchCommit
    );
    assert_eq!(
        g.landed_copy(41, &rn("r"), &sid("s-aaaaaaaa"), &gone, &copy)
            .unwrap(),
        None
    );
}

#[test]
fn landed_copy_ignores_a_copy_past_the_limit() {
    let sb = Sandbox::new();
    let (repo, c, copy) = replayed_with(&sb, GROUP_MESSAGE);
    let g = sb.open(&repo);
    let tree = sb.tree_of(&repo, copy.as_str());
    let mut tip = copy.as_str().to_string();
    for i in 0..LANDED_COPY_LIMIT - 1 {
        tip = sb.git(
            &repo,
            &[
                "commit-tree",
                &tree,
                "-p",
                &tip,
                "-m",
                &format!("later {i}"),
            ],
        );
    }
    let s = sid("s-aaaaaaaa");
    assert_eq!(
        g.landed_copy(41, &rn("r"), &s, &c, &oid(&tip)).unwrap(),
        Some(copy.clone()),
        "the last one in range"
    );
    tip = sb.git(&repo, &["commit-tree", &tree, "-p", &tip, "-m", "one more"]);
    assert_eq!(
        g.landed_copy(41, &rn("r"), &s, &c, &oid(&tip)).unwrap(),
        None
    );
}

/// Unlike `landed_copy`, an empty answer is a proof: the whole history is
/// read, over every parent, and the user's git configuration does not hide a
/// commit.
#[test]
fn publish_commits_finds_every_copy_and_nothing_else() {
    let sb = Sandbox::new();
    let (repo, c, copy) = replayed_with(&sb, GROUP_MESSAGE);
    for (k, v) in [
        ("trailer.separators", "="),
        ("grep.patternType", "perl"),
        ("log.showSignature", "true"),
    ] {
        sb.git(&repo, &["config", k, v]);
    }
    let g = sb.open(&repo);
    let tree = sb.tree_of(&repo, copy.as_str());
    // The copy sits on a merged side branch, past `landed_copy`'s limit.
    let mut tip = sb.git(&repo, &["rev-parse", &format!("{}^", copy.as_str())]);
    tip = sb.git(
        &repo,
        &[
            "commit-tree",
            &tree,
            "-p",
            &tip,
            "-p",
            copy.as_str(),
            "-m",
            "merge",
        ],
    );
    for i in 0..LANDED_COPY_LIMIT {
        tip = sb.git(
            &repo,
            &[
                "commit-tree",
                &tree,
                "-p",
                &tip,
                "-m",
                &format!("later {i}"),
            ],
        );
    }
    let tip = oid(&tip);
    let s = sid("s-aaaaaaaa");
    assert_eq!(g.landed_copy(41, &rn("r"), &s, &c, &tip).unwrap(), None);
    assert_eq!(
        g.publish_commits(41, &rn("r"), &s, &[&tip]).unwrap(),
        Some(vec![copy.clone()])
    );
    assert_eq!(
        g.publish_commits(41, &rn("r"), &s, &[&c]).unwrap(),
        Some(vec![c.clone()]),
        "the commit itself"
    );
    let mut both = g
        .publish_commits(41, &rn("r"), &s, &[&tip, &c])
        .unwrap()
        .unwrap();
    both.sort();
    let mut want = vec![c.clone(), copy];
    want.sort();
    assert_eq!(both, want);
    for (id, repo, session) in [
        (1, "r", "s-aaaaaaaa"),
        (41, "q", "s-aaaaaaaa"),
        (41, "r", "s-cccccccc"),
    ] {
        assert_eq!(
            g.publish_commits(id, &rn(repo), &sid(session), &[&tip, &c])
                .unwrap(),
            Some(vec![]),
            "{id} {repo} {session}"
        );
    }
    assert_eq!(
        g.publish_commits(41, &rn("r"), &s, &[]).unwrap(),
        Some(vec![]),
        "no tip, not HEAD"
    );
    let gone = oid(&"1".repeat(40));
    assert_eq!(
        g.publish_commits(41, &rn("r"), &s, &[&gone])
            .unwrap_err()
            .code,
        Code::NoSuchCommit
    );
}

/// Before v0.2.0 the subject named the publish and there was no
/// `Strata-Publish` trailer.
#[test]
fn publish_commits_reads_the_old_message() {
    let sb = Sandbox::new();
    let (repo, _c, copy) = replayed_with(
        &sb,
        "strata publish 41 (r)\n\nsessions: s-aaaaaaaa\npaths: 1\n",
    );
    let g = sb.open(&repo);
    let s = sid("s-aaaaaaaa");
    assert_eq!(
        g.publish_commits(41, &rn("r"), &s, &[&copy]).unwrap(),
        Some(vec![copy.clone()])
    );
    // A trailer that names another publish wins over the subject.
    let msg = "strata publish 41 (r)\n\nsessions: s-aaaaaaaa\npaths: 1\nStrata-Publish: 140 (r)\n";
    let other = oid(&sb.git(
        &repo,
        &["commit-tree", &sb.tree_of(&repo, copy.as_str()), "-m", msg],
    ));
    assert_eq!(
        g.publish_commits(41, &rn("r"), &s, &[&other]).unwrap(),
        Some(vec![])
    );
}

/// The history of a shallow repository ends early: not finding a commit in
/// it proves nothing.
#[test]
fn publish_commits_has_no_answer_in_a_shallow_repository() {
    let sb = Sandbox::new();
    let (repo, _c, copy) = replayed_with(&sb, GROUP_MESSAGE);
    let g = sb.open(&repo);
    fs::write(repo.join(".git/shallow"), format!("{}\n", copy.as_str())).unwrap();
    assert_eq!(
        g.publish_commits(41, &rn("r"), &sid("s-aaaaaaaa"), &[&copy])
            .unwrap(),
        None
    );
}

#[test]
fn commit_paths_lists_what_a_commit_changed() {
    let sb = Sandbox::new();
    let repo = sb.init_repo("r");
    sb.commit_file(&repo, "gone.txt", b"g\n", "one");
    fs::remove_file(repo.join("gone.txt")).unwrap();
    sb.git(&repo, &["rm", "-q", "--cached", "gone.txt"]);
    fs::create_dir_all(repo.join("dir")).unwrap();
    fs::write(repo.join("dir/caf\u{e9} b.txt"), b"n\n").unwrap();
    sb.git(&repo, &["add", "dir"]);
    let c = sb.commit_file(&repo, "README.md", b"changed\n", "two");
    let g = sb.open(&repo);
    let got: Vec<String> = g
        .commit_paths(&oid(&c))
        .unwrap()
        .iter()
        .map(|p| p.as_str().to_string())
        .collect();
    assert_eq!(got, ["README.md", "dir/caf\u{e9} b.txt", "gone.txt"]);
    assert_eq!(
        g.commit_paths(&oid(&"1".repeat(40))).unwrap_err().code,
        Code::NoSuchCommit
    );
}

/// A first commit changed all its files; a merge, what it brought to its
/// first parent.
#[test]
fn commit_paths_of_a_root_and_of_a_merge() {
    let sb = Sandbox::new();
    let repo = sb.init_repo("r");
    let root = sb
        .git(&repo, &["rev-list", "--max-parents=0", "HEAD"])
        .trim()
        .to_string();
    let files = sb.git(&repo, &["ls-tree", "-r", "--name-only", &root]);
    let line = sb
        .git(&repo, &["symbolic-ref", "--short", "HEAD"])
        .trim()
        .to_string();
    sb.git(&repo, &["checkout", "-q", "-b", "side"]);
    sb.commit_file(&repo, "side.txt", b"s\n", "side");
    sb.git(&repo, &["checkout", "-q", &line]);
    sb.commit_file(&repo, "line.txt", b"l\n", "line");
    sb.git(&repo, &["merge", "-q", "--no-ff", "-m", "merge", "side"]);
    let merge = sb.git(&repo, &["rev-parse", "HEAD"]).trim().to_string();
    let g = sb.open(&repo);
    let paths = |c: &str| -> Vec<String> {
        g.commit_paths(&oid(c))
            .unwrap()
            .iter()
            .map(|p| p.as_str().to_string())
            .collect()
    };
    assert_eq!(paths(&merge), ["side.txt"]);
    assert_eq!(paths(&root), files.lines().collect::<Vec<_>>());
    assert!(!paths(&root).is_empty());
}

#[test]
fn strata_refs_under_lists_one_prefix() {
    let sb = Sandbox::new();
    let (repo, c, copy) = replayed_with(&sb, GROUP_MESSAGE);
    for (name, at) in [
        ("publish/main", &c),
        ("publish/release/1.0", &copy),
        ("publisher/x", &c),
    ] {
        sb.git(
            &repo,
            &["update-ref", &format!("refs/strata/{name}"), at.as_str()],
        );
    }
    let g = sb.open(&repo);
    assert_eq!(
        g.strata_refs_under("refs/strata/publish/").unwrap(),
        vec![("main".to_string(), c), ("release/1.0".to_string(), copy)]
    );
    assert_eq!(g.strata_refs_under("refs/strata/none/").unwrap(), vec![]);
    assert_eq!(
        g.strata_refs_under("refs/heads/").unwrap_err().code,
        Code::InvalidInput
    );
}

/// main: base a; branch "chain": a → c1 (x.txt) → c2 (y.txt); branch
/// "origin": a → o1 (README.md changed). Returns (repo, a, c, o).
fn diverged(sb: &Sandbox) -> (std::path::PathBuf, String, String, String) {
    let repo = sb.init_repo("r");
    let a = sb.head(&repo);
    sb.git(&repo, &["checkout", "-q", "-b", "chain"]);
    sb.commit_file(&repo, "x.txt", b"x\n", "c1 adds x");
    let c = sb.commit_file(&repo, "y.txt", b"y\n", "c2 adds y\n\nbody line");
    sb.git(&repo, &["checkout", "-q", "-b", "origin", &a]);
    let o = sb.commit_file(&repo, "README.md", b"hello\nfrom origin\n", "o1");
    (repo, a, c, o)
}

fn refs(sb: &Sandbox, repo: &std::path::Path) -> String {
    sb.git(repo, &["for-each-ref", "--format=%(refname) %(objectname)"])
}

#[test]
fn replays_range_oldest_first_onto_onto() {
    let sb = Sandbox::new();
    let (repo, a, c, o) = diverged(&sb);
    let g = sb.open(&repo);
    let before = refs(&sb, &repo);
    let tip = g.replay_commits(&oid(&a), &oid(&c), &oid(&o)).unwrap();
    assert_eq!(refs(&sb, &repo), before, "no ref moved");
    let log = sb.git(
        &repo,
        &["log", "--format=%s", &format!("{o}..{}", tip.as_str())],
    );
    assert_eq!(log, "c2 adds y\nc1 adds x");
    assert_eq!(
        sb.git(&repo, &["rev-parse", &format!("{}~2", tip.as_str())]),
        o
    );
    assert_eq!(
        sb.git(&repo, &["log", "-1", "--format=%B", tip.as_str()]),
        "c2 adds y\n\nbody line"
    );
    let dir = sb.path("out");
    sb.archive_tree_into(&repo, tip.as_str(), &dir);
    assert_eq!(
        fs::read(dir.join("README.md")).unwrap(),
        b"hello\nfrom origin\n"
    );
    assert_eq!(fs::read(dir.join("x.txt")).unwrap(), b"x\n");
    assert_eq!(fs::read(dir.join("y.txt")).unwrap(), b"y\n");
}

#[test]
fn range_excludes_base_and_empty_range_is_onto() {
    let sb = Sandbox::new();
    let (repo, a, c, o) = diverged(&sb);
    let g = sb.open(&repo);
    // exclusive_base = c1: only c2 is replayed.
    let c1 = sb.git(&repo, &["rev-parse", &format!("{c}~1")]);
    let tip = g.replay_commits(&oid(&c1), &oid(&c), &oid(&o)).unwrap();
    assert_eq!(
        sb.git(
            &repo,
            &["log", "--format=%s", &format!("{o}..{}", tip.as_str())]
        ),
        "c2 adds y"
    );
    assert_eq!(
        g.replay_commits(&oid(&c), &oid(&c), &oid(&o)).unwrap(),
        oid(&o)
    );
    let _ = a;
}

#[test]
fn merge_commit_becomes_single_parent() {
    let sb = Sandbox::new();
    let (repo, a, _c, o) = diverged(&sb);
    sb.git(&repo, &["checkout", "-q", "-b", "side", &a]);
    sb.commit_file(&repo, "side.txt", b"s\n", "side");
    sb.git(&repo, &["checkout", "-q", "chain"]);
    sb.git(
        &repo,
        &["merge", "-q", "--no-ff", "-m", "merge side", "side"],
    );
    let m = sb.head(&repo);
    let g = sb.open(&repo);
    let tip = g.replay_commits(&oid(&a), &oid(&m), &oid(&o)).unwrap();
    let log = sb.git(
        &repo,
        &["log", "--format=%s %P", &format!("{o}..{}", tip.as_str())],
    );
    assert_eq!(
        log.lines().count(),
        3,
        "first-parent only: c1, c2, merge: {log}"
    );
    for l in log.lines() {
        assert_eq!(
            l.rsplit(' ').next().unwrap().len(),
            40,
            "single parent: {l}"
        );
    }
    let dir = sb.path("out");
    sb.archive_tree_into(&repo, tip.as_str(), &dir);
    assert_eq!(fs::read(dir.join("side.txt")).unwrap(), b"s\n");
}

#[test]
fn conflict_writes_no_ref() {
    let sb = Sandbox::new();
    let repo = sb.init_repo("r");
    let a = sb.head(&repo);
    sb.git(&repo, &["checkout", "-q", "-b", "chain"]);
    let c = sb.commit_file(&repo, "README.md", b"chain\n", "chain edit");
    sb.git(&repo, &["checkout", "-q", "-b", "origin", &a]);
    let o = sb.commit_file(&repo, "README.md", b"origin\n", "origin edit");
    let g = sb.open(&repo);
    let before = refs(&sb, &repo);
    let e = g.replay_commits(&oid(&a), &oid(&c), &oid(&o)).unwrap_err();
    assert_eq!(e.code, Code::Conflict, "{e:?}");
    assert_eq!(refs(&sb, &repo), before);
}

#[test]
fn identity_from_config_only() {
    let sb = Sandbox::new();
    let (repo, a, c, o) = diverged(&sb);
    fs::write(
        sb.home.join(".gitconfig"),
        "[init]\n\tdefaultBranch = main\n",
    )
    .unwrap();
    let g = sb.open(&repo);
    let e = g.replay_commits(&oid(&a), &oid(&c), &oid(&o)).unwrap_err();
    assert_eq!(e.code, Code::InvalidInput, "{e:?}");
    assert_eq!(reason(&e).as_deref(), Some("git-identity"));
}

#[test]
fn never_pushes_or_writes_refs() {
    let sb = Sandbox::new();
    let (repo, a, c, o) = diverged(&sb);
    let g = sb.open(&repo);
    g.take_git_calls();
    g.replay_commits(&oid(&a), &oid(&c), &oid(&o)).unwrap();
    for call in g.take_git_calls() {
        let args = args_of(&call);
        for bad in ["push", "update-ref", "send-pack", "symbolic-ref", "--force"] {
            assert!(!args.iter().any(|x| x == bad), "{args:?}");
        }
    }
}

#[test]
fn commits_between_lists_the_range_newest_first() {
    let sb = Sandbox::new();
    let (repo, a, c, o) = diverged(&sb);
    let g = sb.open(&repo);
    let before = refs(&sb, &repo);
    let (v, more) = g.commits_between(&oid(&a), &oid(&c), 10).unwrap();
    assert!(!more);
    assert_eq!(
        v.iter().map(|(_, s)| s.as_str()).collect::<Vec<_>>(),
        vec!["c2 adds y", "c1 adds x"]
    );
    assert_eq!(v[0].0, oid(&c));
    let (v, more) = g.commits_between(&oid(&a), &oid(&c), 1).unwrap();
    assert!(more);
    assert_eq!(v.len(), 1);
    assert!(
        g.commits_between(&oid(&c), &oid(&c), 10)
            .unwrap()
            .0
            .is_empty()
    );
    // o is not in a..c: only what c adds over o.
    assert_eq!(
        g.commits_between(&oid(&o), &oid(&c), 10).unwrap().0.len(),
        2
    );
    assert_eq!(refs(&sb, &repo), before, "read-only");
}
