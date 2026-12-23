//! Merges that do not go through (session.md, "Merging a fork"): what is
//! written meanwhile is never lost, a failure before the first swap leaves the
//! parent as it was, and one between two swaps says how far it came. The same
//! merge run again does the rest.

mod support;

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime};

use strata_session::cwd::{MoveCwd, with_move_cwd};
use strata_session::{MoveResolution, SessionSeam, Sessions, StatusWarning, WorkspaceHealth};
use strata_store::{MergeProgress, SnapshotState};
use strata_types::{Code, StrataError};
use support::fork::files;
use support::merge::{Pair, advance, names, project, restore, seen, text};
use support::snap::{self, while_paused};
use support::*;

const REPOS: [&str; 2] = ["front", "tool"];

/// A fork that did something in every repo of `tracked`.
fn worked(fx: &Fx, s: &Sessions<'_>, tracked: &[&str]) -> Pair {
    let pair = Pair::new(fx, s, tracked);
    for repo in tracked {
        let theirs = pair.both(fx, repo).1;
        fs::write(theirs.join("src/new.ts"), "new\n").unwrap();
        let edited = text(&[(2, "so far"), (15, "by the fork")]);
        fs::write(theirs.join("src/a.txt"), edited).unwrap();
        fs::remove_file(theirs.join("src/gone.ts")).unwrap();
    }
    pair
}

/// Whether the work of the fork is in the parent's workspace. It is there as
/// a whole or not at all.
fn is_merged(fx: &Fx, pair: &Pair, repo: &str) -> bool {
    let (ours, theirs) = pair.both(fx, repo);
    let there = ours.join("src/new.ts").exists();
    let (now, work) = (files(&ours), files(&theirs));
    assert_eq!(now["src/a.txt"] == work["src/a.txt"], there, "{repo}");
    assert_eq!(!now.contains_key("src/gone.ts"), there, "{repo}");
    there
}

/// A refusal. What it leaves behind can go.
const CERTAIN: i32 = libc::ENOTDIR;
/// Nobody knows how far a write came, so everything stays.
const UNCERTAIN: i32 = libc::ENOSPC;

fn fail_at(s: &Sessions<'_>, phase: &str, errno: i32) {
    s.arm(SessionSeam::FailAt {
        phase: phase.into(),
        errno,
    });
}

/// What an error says about a merge that was under way: the repos that have
/// it, and those that do not.
fn stopped(e: &StrataError) -> (Vec<String>, Vec<String>) {
    let merge = &e.detail.as_ref().unwrap()["merge"];
    let list = |key: &str| serde_json::from_value(merge[key].clone()).unwrap();
    (list("merged"), list("not_merged"))
}

fn owned(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| (*n).to_owned()).collect()
}

/// A child process that holds something open; killed on drop.
struct Holder(Child);

impl Holder {
    fn start(cwd: &Path, file: Option<&Path>) -> Holder {
        let stdin = file.map_or(Stdio::null(), |f| fs::File::open(f).unwrap().into());
        let mut sleep = Command::new("/bin/sleep");
        let child = sleep.arg("300").current_dir(cwd).stdin(stdin).spawn();
        // `lsof` has to see it.
        std::thread::sleep(Duration::from_millis(300));
        Holder(child.unwrap())
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// ------------------------------------------------- before the first swap

/// A merge that fails at each of `phases`, and then one that does not.
fn leaves_the_parent_as_it_was(phases: &[&str]) {
    let fx = project();
    let s = fx.sessions();
    let pair = worked(&fx, &s, &REPOS);
    let before = (seen(&fx, &pair.parent), seen(&fx, &pair.fork));
    let held = snap::open_snapshots(&fx);
    for phase in phases {
        fail_at(&s, phase, CERTAIN);
        let e = pair.merge(&s).unwrap_err();
        let detail = e.detail.as_ref().unwrap();
        assert!(detail["merge"].is_null(), "{phase}: {e:?}");
        let now = (seen(&fx, &pair.parent), seen(&fx, &pair.fork));
        assert_eq!(now, before, "{phase}");
        assert_eq!(s.status(&pair.parent).unwrap().half_merged, None, "{phase}");
        assert_eq!(snap::open_snapshots(&fx), held, "{phase}");
        for merge in pair.records(&fx) {
            assert_eq!(merge.state, MergeProgress::Stopped, "{phase}");
            assert!(merge.repos.values().all(|r| !r.merged), "{phase}");
        }
    }
    let done = pair.merge(&s).unwrap();
    assert!(done.clean && done.merge.is_some());
    assert!(REPOS.iter().all(|repo| is_merged(&fx, &pair, repo)));
}

#[test]
fn a_failure_while_both_sessions_are_read_changes_nothing() {
    leaves_the_parent_as_it_was(&["merge.baseline@tool", "snapshot.begin", "merge.plan@tool"]);
}

#[test]
fn a_failure_while_the_workspaces_are_built_changes_nothing() {
    leaves_the_parent_as_it_was(&["merge.begin", "merge.build@tool", "merge.prepare@front"]);
}

#[test]
fn a_failure_of_the_last_look_changes_nothing() {
    leaves_the_parent_as_it_was(&["merge.verify", "move.recheck@tool", "merge.swap@front"]);
}

/// As after any move, what was built stays then, for the next one to collect.
#[test]
fn an_uncertain_failure_keeps_what_was_built_until_the_next_run() {
    let fx = project();
    let s = fx.sessions();
    let pair = worked(&fx, &s, &REPOS);
    let root = pair.both(&fx, "tool").0.parent().unwrap().to_path_buf();
    fail_at(&s, "merge.swap@front", UNCERTAIN);

    let e = pair.merge(&s).unwrap_err();

    assert_eq!(e.code, Code::Unknown, "{e:?}");
    assert!(e.detail.as_ref().unwrap()["merge"].is_null(), "{e:?}");
    assert!(REPOS.iter().all(|repo| !is_merged(&fx, &pair, repo)));
    assert_eq!(s.status(&pair.parent).unwrap().half_merged, None);
    let mut left = names(&root);
    left.retain(|n| !REPOS.contains(&n.as_str()));
    let of_front = format!("{}front-", strata_session::MOVE_STAGING_PREFIX);
    assert!(
        left.len() == 1 && left[0].starts_with(&of_front),
        "{left:?}"
    );

    pair.merge(&s).unwrap();
    assert!(REPOS.iter().all(|repo| is_merged(&fx, &pair, repo)));
    assert_eq!(names(&root), REPOS);
}

/// Content that is gone from the store is a refusal, never an empty file.
#[test]
fn work_that_cannot_be_read_is_not_merged() {
    let fx = project();
    let s = fx.sessions();
    let pair = worked(&fx, &s, &["tool"]);
    let before = seen(&fx, &pair.parent);
    let blobs = fx.root().join("store/blobs");
    let blob = blake3::hash(b"new\n").to_hex().to_string();
    let e = while_paused(
        &s,
        &["merge.build"],
        || pair.merge(&s).unwrap_err(),
        |_| fs::remove_file(blobs.join(&blob[..2]).join(&blob)).unwrap(),
    );
    assert!(e.message.contains(&blob[..8]), "{e:?}");
    assert_eq!(seen(&fx, &pair.parent), before);
}

// -------------------------------------------------- written meanwhile

/// Something in a workspace of `whose` session is written while the merge
/// waits at `phase`. The merge gives way, and the write stays.
fn gives_way_to(phase: &str, path: &str, in_fork: bool) {
    let fx = project();
    let s = fx.sessions();
    let pair = worked(&fx, &s, &["tool"]);
    let (ours, theirs) = pair.both(&fx, "tool");
    let (ws, whose) = if in_fork {
        (&theirs, &pair.fork)
    } else {
        (&ours, &pair.parent)
    };
    let inode = fs::metadata(&ours).unwrap().ino();
    let held = snap::open_snapshots(&fx);

    let e = while_paused(
        &s,
        &[phase],
        || pair.merge(&s).unwrap_err(),
        |_| fx.sb.write(ws, path, b"written meanwhile\n"),
    );

    let at = format!("{phase}: {path}");
    assert_eq!(e.code, Code::Busy, "{at}: {e:?}");
    assert_eq!(reason(&e), Some("workspace_changing"), "{at}: {e:?}");
    assert_eq!(detail_str(&e, "session"), Some(whose.as_str()), "{at}");
    let detail = e.detail.as_ref().unwrap();
    assert!(detail["repos"]["tool"]["count"].as_u64() >= Some(1), "{at}");
    assert!(detail["merge"].is_null(), "{at}: {e:?}");
    assert_eq!(fs::metadata(&ours).unwrap().ino(), inode, "not replaced");
    assert!(!is_merged(&fx, &pair, "tool"), "{at}");
    let there = fs::read_to_string(ws.join(path)).unwrap();
    assert_eq!(there, "written meanwhile\n", "{at}");
    assert_eq!(names(ours.parent().unwrap()), REPOS, "{at}");
    assert_eq!(snap::open_snapshots(&fx), held, "{at}");

    // With the writer gone the merge goes, and has what it wrote.
    let done = pair.merge(&s).unwrap();
    assert!(done.clean, "{at}: {done:?}");
    assert!(is_merged(&fx, &pair, "tool"), "{at}");
    let there = fs::read_to_string(ws.join(path)).unwrap();
    assert_eq!(there, "written meanwhile\n", "{at}");
}

#[test]
fn a_write_to_the_parent_before_it_is_cloned_stops_the_merge() {
    gives_way_to("merge.build", "src/index.ts", false);
}

/// The parent had changed the file before. The capture has what it was then.
#[test]
fn a_write_to_the_work_of_the_parent_stops_the_merge() {
    gives_way_to("merge.build", "src/so_far.ts", false);
}

#[test]
fn a_write_to_the_parent_after_it_was_cloned_stops_the_merge() {
    gives_way_to("merge.verify", "src/index.ts", false);
}

#[test]
fn a_write_git_ignores_stops_the_merge_too() {
    gives_way_to("merge.verify", "dist/app.js", false);
}

#[test]
fn a_write_to_installed_dependencies_stops_the_merge_too() {
    gives_way_to("move.recheck", "node_modules/x/patched.js", false);
}

#[test]
fn a_write_to_the_fork_stops_the_merge() {
    gives_way_to("merge.verify", "src/later.ts", true);
}

/// Git was told to add the file, so the new workspace would have to have it
/// staged.
#[test]
fn a_late_deletion_stops_the_merge() {
    for a_directory_comes in [false, true] {
        let fx = project();
        let s = fx.sessions();
        let pair = worked(&fx, &s, &["tool"]);
        let ours = pair.both(&fx, "tool").0;
        let added = ours.join("src/added.ts");
        fs::write(&added, "added\n").unwrap();
        fx.sb.git(&ours, &["add", "src/added.ts"]);

        let e = while_paused(
            &s,
            &["merge.prepare"],
            || pair.merge(&s).unwrap_err(),
            |_| {
                fs::remove_file(&added).unwrap();
                if a_directory_comes {
                    fx.sb.write(&added, "inside.ts", b"inside\n");
                }
            },
        );

        assert_eq!(e.code, Code::Busy, "{e:?}");
        assert_eq!(reason(&e), Some("workspace_changing"), "{e:?}");
        assert!(!is_merged(&fx, &pair, "tool") && !added.is_file());
        pair.merge(&s).unwrap();
        assert!(is_merged(&fx, &pair, "tool") && !added.is_file());
        assert_eq!(added.exists(), a_directory_comes);
    }
}

/// A write that comes even later is in the tree that was replaced, and that
/// tree stays.
#[test]
fn a_write_to_the_replaced_workspace_keeps_it() {
    let fx = project();
    let s = fx.sessions();
    let pair = worked(&fx, &s, &["tool"]);
    let root = pair.both(&fx, "tool").0.parent().unwrap().to_path_buf();
    let replaced = || -> PathBuf {
        let mut there = names(&root).into_iter();
        let found = there.find(|n| n.starts_with(strata_session::MOVE_STAGING_PREFIX));
        root.join(found.expect("the replaced workspace"))
    };

    let got = while_paused(
        &s,
        &["move.old_tree"],
        || pair.merge(&s).unwrap(),
        |_| fs::write(replaced().join("src/index.ts"), "too late\n").unwrap(),
    );

    assert!(is_merged(&fx, &pair, "tool"));
    let kept = got.repos[&fx.rn("tool")].old_tree.as_ref();
    let kept = kept.expect("the report names it");
    assert_eq!(*kept, replaced());
    let there = fs::read_to_string(kept.join("src/index.ts")).unwrap();
    assert_eq!(there, "too late\n");
    let status = s.status(&pair.parent).unwrap();
    let warnings = &status.workspaces[&fx.rn("tool")].warnings;
    let told = warnings.iter().any(|w| {
        matches!(w, StatusWarning::OldTreeKept { path, changed: Some(true), .. } if path == kept)
    });
    assert!(told, "{warnings:?}");
}

/// A dry run that reads a file while it changes says so. It is not a conflict.
#[test]
fn a_dry_run_gives_way_to_a_writer() {
    let fx = project();
    let s = fx.sessions();
    let pair = worked(&fx, &s, &["tool"]);
    let ours = pair.both(&fx, "tool").0;
    fs::write(ours.join("src/a.txt"), text(&[(2, "so far"), (6, "ours")])).unwrap();
    let e = while_paused(
        &s,
        &["merge.plan"],
        || pair.dry_run(&s).unwrap_err(),
        |_| fs::write(ours.join("src/a.txt"), "meanwhile\n").unwrap(),
    );
    assert_eq!(e.code, Code::Busy, "{e:?}");
    assert_eq!(reason(&e), Some("workspace_changing"), "{e:?}");
    assert!(pair.dry_run(&s).is_ok());
}

// ----------------------------------------------------- held by a process

#[test]
fn a_workspace_whose_dependencies_are_in_use_is_not_replaced() {
    let fx = project();
    let s = fx.sessions();
    let pair = worked(&fx, &s, &["tool"]);
    let ours = pair.both(&fx, "tool").0;
    let before = seen(&fx, &pair.parent);

    let holder = Holder::start(Path::new("/"), Some(&ours.join("node_modules/x/index.js")));
    let e = pair.merge(&s).unwrap_err();
    assert_eq!(e.code, Code::OpenFiles, "{e:?}");
    assert_eq!(seen(&fx, &pair.parent), before);
    drop(holder);

    // Nor is one that a process works in, unless the caller says so. The
    // replaced workspace stays for it then.
    let _holder = Holder::start(&ours, None);
    let e = pair.merge(&s).unwrap_err();
    assert_eq!(e.code, Code::OpenFiles, "{e:?}");
    assert_eq!(seen(&fx, &pair.parent), before);
    let allowed = MoveCwd {
        allow_cwd_holders: true,
        ..Default::default()
    };
    let got = with_move_cwd(allowed, || pair.merge(&s)).unwrap();
    assert!(is_merged(&fx, &pair, "tool"));
    assert!(got.repos[&fx.rn("tool")].old_tree.is_some());
    assert_eq!(got.warnings.len(), 1, "{got:?}");
    assert_eq!(got.warnings[0]["repo"], "tool");
}

// ------------------------------------------------------ between two swaps

#[test]
fn a_merge_that_stops_between_two_repos_goes_on_with_the_next_run() {
    let fx = project();
    let s = fx.sessions();
    let pair = worked(&fx, &s, &REPOS);
    let tool = pair.both(&fx, "tool").0;
    let before = files(&tool);
    fail_at(&s, "merge.swap@tool", CERTAIN);

    let e = pair.merge(&s).unwrap_err();

    assert_eq!(e.code, Code::NotDirectory, "{e:?}");
    assert_eq!(stopped(&e), (owned(&["front"]), owned(&["tool"])));
    assert!(is_merged(&fx, &pair, "front"));
    assert_eq!(files(&tool), before);
    assert_eq!(names(tool.parent().unwrap()), REPOS, "no staging is left");
    let records = pair.records(&fx);
    assert_eq!(records[0].state, MergeProgress::Stopped);
    let merged = |repo: &str| records[0].repos[&fx.rn(repo)].merged;
    assert_eq!((merged("front"), merged("tool")), (true, false));
    // The parent as it was before is still there to go back to.
    let kept = fx.store().snapshot(&records[0].snapshot).unwrap().unwrap();
    assert_eq!(kept.state, SnapshotState::Ready);
    let named = &e.detail.as_ref().unwrap()["merge"]["snapshot"];
    assert_eq!(*named, records[0].snapshot.as_str());
    let half = s.status(&pair.parent).unwrap().half_merged.unwrap();
    assert_eq!((&half.from, &half.snapshot), (&pair.fork, &kept.request.id));
    assert_eq!(half.merged, [fx.rn("front")]);
    assert_eq!(half.not_merged, [fx.rn("tool")]);
    let again = format!(
        "git-strata merge --from {} --into {}",
        pair.fork, pair.parent
    );
    assert_eq!(half.fix, again);

    let rest = pair.merge(&s).unwrap();
    assert_eq!(rest.repos[&fx.rn("front")].files, [], "not merged twice");
    assert_eq!(rest.repos[&fx.rn("tool")].files.len(), 3);
    assert!(REPOS.iter().all(|repo| is_merged(&fx, &pair, repo)));
    assert_eq!(pair.records(&fx)[1].state, MergeProgress::Done);
    assert_eq!(s.status(&pair.parent).unwrap().half_merged, None);
}

/// `status` tells of half a merge until the rest came or the first half went.
#[test]
fn half_a_merge_is_shown_for_as_long_as_it_is_one() {
    let fx = project();
    let s = fx.sessions();
    let pair = worked(&fx, &s, &REPOS);
    let half = || s.status(&pair.parent).unwrap().half_merged;
    let fails = |phase: &str| {
        fail_at(&s, phase, CERTAIN);
        pair.merge(&s).unwrap_err();
    };
    let front = [fx.rn("front")];
    fails("merge.swap@tool");
    let first = half().unwrap();
    // The next run does not come as far, and has nothing to bring in `front`.
    fails("merge.build@tool");
    assert_eq!(half().as_ref(), Some(&first));

    // The fork went on in `front`, which has the first part only.
    let more = pair.both(&fx, "front").1.join("src/more.ts");
    fs::write(more, "more\n").unwrap();
    fails("merge.swap@front");
    let now = half().unwrap();
    assert_eq!((&now.from, &now.snapshot), (&first.from, &first.snapshot));
    assert_eq!(now.merged, front);
    assert_eq!(now.not_merged, [fx.rn("front"), fx.rn("tool")]);

    let before = pair.records(&fx)[0].repos[&front[0]].step.ours;
    restore(&fx, &pair.parent, "front", before, None).unwrap();
    assert!(!is_merged(&fx, &pair, "front"));
    assert_eq!(half(), None);
}

/// The same merge is refused then, so nobody is sent to run it.
#[test]
fn half_a_merge_is_not_shown_on_another_base() {
    let fx = project();
    let s = fx.sessions();
    let pair = worked(&fx, &s, &REPOS);
    fail_at(&s, "merge.swap@tool", CERTAIN);
    pair.merge(&s).unwrap_err();
    assert!(s.status(&pair.parent).unwrap().half_merged.is_some());
    let (base, head) = advance(&fx, &s, "tool", &[("src/up.ts", b"upstream\n")]);
    let id = fx.gits[&fx.rn("tool")].repo_id();
    s.move_workspace(&pair.parent, &id, base, head).unwrap();
    assert_eq!(s.status(&pair.parent).unwrap().half_merged, None);
}

/// A failed swap is left as it is, for a human to say what is true, and the
/// repos after it are not touched.
fn fails_in_the_swap(phase: &str, choice: MoveResolution) {
    let fx = project();
    let s = fx.sessions();
    let pair = worked(&fx, &s, &REPOS);
    fail_at(&s, phase, UNCERTAIN);
    let e = pair.merge(&s).unwrap_err();
    assert_eq!(e.code, Code::Unknown, "{phase}: {e:?}");
    assert_eq!(stopped(&e), (vec![], owned(&["tool"])), "{phase}");
    let told = &e.detail.as_ref().unwrap()["merge"];
    assert_eq!(told["uncertain"], "front", "{phase}: {e:?}");
    let next = told["next"].as_str().unwrap();
    assert!(next.contains("git-strata resolve"), "{phase}: {next}");
    let health = |repo: &str| s.status(&pair.parent).unwrap().workspaces[&fx.rn(repo)].health;
    assert_eq!(health("front"), WorkspaceHealth::Unknown, "{phase}");
    assert_eq!(health("tool"), WorkspaceHealth::Ok, "{phase}");
    assert!(!is_merged(&fx, &pair, "tool"), "{phase}");
    let half = || s.status(&pair.parent).unwrap().half_merged;
    let now = half().unwrap();
    let not_yet = (vec![], vec![fx.rn("tool")], Some(fx.rn("front")));
    assert_eq!((now.merged, now.not_merged, now.uncertain), not_yet);
    assert_eq!(now.snapshot, pair.records(&fx)[0].snapshot, "{phase}");
    let resolve = "git-strata resolve --session";
    assert!(now.fix.starts_with("ask the human"), "{}", now.fix);
    assert!(now.fix.contains(resolve), "{}", now.fix);

    // Until then no merge touches it.
    let e = pair.merge(&s).unwrap_err();
    assert_eq!(e.code, Code::Unknown, "{phase}: {e:?}");
    assert_eq!(half().unwrap().uncertain, Some(fx.rn("front")), "{phase}");

    s.resolve_failed_move(&pair.parent, &fx.rn("front"), choice)
        .unwrap();
    let accepted = matches!(choice, MoveResolution::Accept);
    let record = &pair.records(&fx)[0];
    assert_eq!(record.repos[&fx.rn("front")].merged, accepted, "{phase}");
    let now = half().map(|h| (h.merged, h.not_merged, h.uncertain));
    let front_only = (vec![fx.rn("front")], vec![fx.rn("tool")], None);
    assert_eq!(now, accepted.then_some(front_only), "{phase}");
    let rest = pair.merge(&s).unwrap();
    let front = &rest.repos[&fx.rn("front")].files;
    assert_eq!(front.is_empty(), accepted, "{phase}: {front:?}");
    assert!(REPOS.iter().all(|repo| is_merged(&fx, &pair, repo)));
}

#[test]
fn a_swap_that_did_not_happen_is_made_by_the_next_run() {
    fails_in_the_swap("move.swap@front", MoveResolution::Abandon);
}

#[test]
fn a_swap_that_did_happen_counts() {
    fails_in_the_swap("move.record@front", MoveResolution::Accept);
}

// ---------------------------------------------------------------- crashes

/// The daemon dies at `phase`. What its next start finds is settled as after
/// any cut-off move, and the same merge then does what is missing.
fn is_cut_off_at(phase: &str, merged: &[&str], unknown: Option<MoveResolution>) {
    let mut fx = project();
    let pair = {
        let s = fx.sessions();
        let pair = worked(&fx, &s, &REPOS);
        s.arm(SessionSeam::StopAt {
            phase: phase.into(),
        });
        pair.merge(&s).unwrap_err();
        pair
    };
    fx.close_store();
    fx.reopen_store();
    let s = fx.sessions();
    let settled = s.recover().unwrap();
    assert_eq!(settled.errors, [], "{phase}");
    fx.store().end_cut_off_merges(SystemTime::now()).unwrap();

    if let Some(choice) = unknown {
        let front = fx.rn("front");
        assert_eq!(settled.failed.len(), 1, "{phase}: {settled:?}");
        assert_eq!(settled.failed[0].repo, front, "{phase}");
        s.resolve_failed_move(&pair.parent, &front, choice).unwrap();
    } else {
        assert_eq!(settled.failed, [], "{phase}");
    }
    let root = pair.both(&fx, "tool").0.parent().unwrap().to_path_buf();
    let whole = merged.len() == REPOS.len();
    for merge in pair.records(&fx) {
        let state = if whole {
            MergeProgress::Done
        } else {
            MergeProgress::Stopped
        };
        assert_eq!(merge.state, state, "{phase}");
        for repo in REPOS {
            let row = merge.repos[&fx.rn(repo)].merged;
            assert_eq!(row, merged.contains(&repo), "{phase}: {repo}");
        }
    }
    for repo in REPOS {
        let there = is_merged(&fx, &pair, repo);
        assert_eq!(there, merged.contains(&repo), "{phase}: {repo}");
    }

    let rest = pair.merge(&s).unwrap();
    for repo in REPOS {
        let files = &rest.repos[&fx.rn(repo)].files;
        assert_eq!(files.is_empty(), merged.contains(&repo), "{phase}: {repo}");
        assert!(is_merged(&fx, &pair, repo), "{phase}: {repo}");
    }
    let left: Vec<String> = names(&root)
        .into_iter()
        .filter(|n| !REPOS.contains(&n.as_str()))
        .collect();
    let accepted = matches!(unknown, Some(MoveResolution::Accept));
    assert_eq!(left.is_empty(), !accepted, "{phase}: {left:?}");
}

#[test]
fn a_crash_before_the_merge_is_recorded_changes_nothing() {
    is_cut_off_at("merge.plan@tool", &[], None);
}

#[test]
fn a_crash_while_a_workspace_is_built_changes_nothing() {
    is_cut_off_at("merge.prepare@tool", &[], None);
}

#[test]
fn a_crash_before_the_first_swap_changes_nothing() {
    is_cut_off_at("merge.swap@front", &[], None);
}

#[test]
fn a_crash_right_before_a_swap_is_settled_by_a_human() {
    is_cut_off_at("move.swap@front", &[], Some(MoveResolution::Abandon));
}

#[test]
fn a_crash_right_after_a_swap_is_settled_by_a_human() {
    is_cut_off_at("move.pin@front", &["front"], Some(MoveResolution::Accept));
}

#[test]
fn a_crash_between_two_swaps_keeps_the_first() {
    is_cut_off_at("merge.swap@tool", &["front"], None);
}

#[test]
fn a_crash_before_the_last_checkpoint_loses_nothing() {
    is_cut_off_at("merge.checkpoint@front", &REPOS, None);
}
