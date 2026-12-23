//! What a fork did since it was made (session.md, "Comparing forks"). Which
//! checks run on it is the daemon's part.

mod support;

use std::collections::BTreeMap;
use std::fs;

use strata_deps::ChangeKind;
use strata_session::{FileChange, RepoWork, Sessions, WorkedFile};
use strata_types::{RepoName, SessionId};
use support::merge::{Pair, project, text};
use support::snap::{ask, session, take, ws};
use support::*;

/// What the fork did in every repo, as a comparison reads it.
fn work(fx: &Fx, s: &Sessions<'_>, fork: &SessionId) -> BTreeMap<RepoName, RepoWork> {
    let made = fx.store().fork_of(fork).unwrap().unwrap();
    let start = s.fork_start(&made).unwrap();
    let now = take(s, &ask(fork)).unwrap();
    let now = s.fork_now(&start, &now).unwrap();
    s.work_since(&start, &now.state).unwrap()
}

fn row(f: &WorkedFile) -> (String, FileChange, Option<(u64, u64)>) {
    let path = match &f.file.from {
        Some(from) => format!("{from} -> {}", f.file.path),
        None => f.file.path.to_string(),
    };
    (path, f.file.change, f.added.zip(f.removed))
}

#[test]
fn a_fork_is_measured_from_its_own_start() {
    let fx = project();
    let s = fx.sessions();
    let pair = Pair::new(&fx, &s, &["tool"]);
    let (ours, theirs) = pair.both(&fx, "tool");
    let none = work(&fx, &s, &pair.fork);
    assert_eq!(
        none[&fx.rn("tool")].files,
        [],
        "what the parent had is no work"
    );

    fs::write(ours.join("src/index.ts"), "the parent went on\n").unwrap();
    let edited = text(&[(2, "so far"), (15, "by the fork"), (16, "and here")]);
    fs::write(theirs.join("src/a.txt"), edited).unwrap();
    fs::write(theirs.join("src/new.ts"), "one\ntwo\n").unwrap();
    fs::write(theirs.join("logo.bin"), [0u8, 159, 146, 150]).unwrap();
    fs::remove_file(theirs.join("src/gone.ts")).unwrap();
    // The parent's own untracked file, back to nothing.
    fs::remove_file(theirs.join("src/so_far.ts")).unwrap();
    let renamed = theirs.join("src/new_name.ts");
    fs::rename(theirs.join("src/old_name.ts"), renamed).unwrap();
    fs::write(theirs.join(".env"), "IGNORED=1\n").unwrap();
    // An untracked sibling is no part of what a fork does.
    let front = ws(&fx, &pair.fork, "front");
    fs::write(front.join("src/index.ts"), "by hand\n").unwrap();
    // Nor does it matter what the user's own checkout is in.
    fs::remove_file(fx.main("tool").join(".git/index")).unwrap();

    let done = work(&fx, &s, &pair.fork);
    assert_eq!(done[&fx.rn("front")].files, []);
    let tool = &done[&fx.rn("tool")];
    let rows: Vec<_> = tool.files.iter().map(row).collect();
    let (added, modified) = (FileChange::Added, FileChange::Modified);
    let want = [
        ("logo.bin".to_owned(), added, None),
        ("src/a.txt".into(), modified, Some((2, 2))),
        ("src/gone.ts".into(), FileChange::Deleted, Some((0, 1))),
        ("src/new.ts".into(), added, Some((2, 0))),
        (
            "src/old_name.ts -> src/new_name.ts".into(),
            FileChange::Renamed,
            Some((0, 0)),
        ),
        ("src/so_far.ts".into(), FileChange::Deleted, Some((0, 1))),
    ];
    assert_eq!(rows, want);
    assert_eq!((&tool.install_inputs, &tool.packages), (&Vec::new(), &None));
}

#[test]
fn changed_packages_are_named() {
    let fx = project();
    let s = fx.sessions();
    let parent = session(&fx, &s, &["tool"]);
    let manifest = |x: &str| format!(r#"{{ "name": "tool", "dependencies": {{ "x": "{x}" }} }}"#);
    let file = ws(&fx, &parent, "tool").join("package.json");
    fs::write(file, manifest("1.0.0")).unwrap();
    let pair = Pair::of(&s, parent);
    let (_, theirs) = pair.both(&fx, "tool");
    fs::write(theirs.join("package.json"), manifest("2.0.0")).unwrap();

    let done = work(&fx, &s, &pair.fork);
    let tool = &done[&fx.rn("tool")];
    assert_eq!(tool.install_inputs, rps(&["package.json"]));
    let packages = tool.packages.as_ref().unwrap();
    let [changed] = packages.packages.as_slice() else {
        panic!("{packages:?}");
    };
    assert_eq!(
        (changed.name.as_str(), changed.kind),
        ("x", ChangeKind::Changed)
    );
    let versions = (changed.from.as_deref(), changed.to.as_deref());
    assert_eq!(versions, (Some("1.0.0"), Some("2.0.0")));
}
