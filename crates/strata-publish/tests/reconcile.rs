//! The ways out of an `Unknown` publish row (publish.md §6, D19). Each test
//! pins one proof of an outcome, or one state that proves nothing and has to
//! stay `Unknown`. Every remote is a local bare repository in the sandbox.

mod support;

use std::fs;
use std::path::PathBuf;
use std::time::SystemTime;

use serde_json::{Value, json};
use strata_publish::message::Source;
use strata_publish::seams::{self, FailPoint, PublishFault};
use strata_publish::{
    Place, Published, assign, assigned_to, place_of, publish, reconcile_unknown_from_tracking,
};
use strata_store::{PublishPhase, PublishRecord};
use strata_types::{Code, CommitOid, PushOutcome, ReleaseGroup, SessionId, StrataError};
use support::*;

const CHAIN: &str = "refs/strata/publish/main";
const ANCHOR: &str = "refs/strata/anchor/main";
const TRACK: &str = "refs/strata/remotes/origin/main";

fn fx() -> Fx {
    let mut fx = Fx::with(&["tool"]);
    // No test here needs the move after a publish: inside the quiet window it
    // is deferred, which skips the scan of every open file on the machine.
    fx.cfg_mut("tool").rebase.quiet_secs = 600;
    fx.git_of("tool").fetch("origin", "main").unwrap();
    fx
}

/// One new session with `files` written and checkpointed, as a group.
fn edit(fx: &Fx, files: &[(&str, &[u8])]) -> (SessionId, ReleaseGroup) {
    let s = fx.new_session(&["tool"]);
    fx.edit(&s, "tool", files);
    let c = fx.checkpoint(&s, "tool");
    let paths: Vec<&str> = files.iter().map(|(p, _)| *p).collect();
    (s.clone(), group(vec![batch(&s, "tool", c.id, &paths)]))
}

fn run(fx: &Fx, g: &ReleaseGroup) -> strata_publish::Result<Published> {
    let d = fx.deps_ctx("tool");
    let ss = fx.sessions();
    let ctx = fx.ctx(&d, &ss);
    publish(&ctx, g, None)
}

fn oid(s: &str) -> CommitOid {
    CommitOid::try_from(s.to_string()).unwrap()
}

fn commit_of(e: &StrataError) -> CommitOid {
    oid(detail_str(e, "commit").expect("detail.commit"))
}

fn last_row(fx: &Fx) -> PublishRecord {
    fx.store().publishes().unwrap().pop().expect("a row")
}

fn row(fx: &Fx, id: u64) -> PublishRecord {
    fx.store().publish_record(id).unwrap().expect("the row")
}

/// The outcome of a row that has left `Unknown`.
fn settled(fx: &Fx, id: u64) -> Value {
    let r = row(fx, id);
    assert_eq!(r.phase, PublishPhase::Done, "{:?}", r.outcome);
    r.outcome.expect("an outcome")
}

/// What a caller that only looks is told of the open row `r`.
fn place(fx: &Fx, r: &PublishRecord) -> Place {
    place_of(fx.store(), fx.git_of("tool"), &repo_name("tool"), r).unwrap()
}

fn git(fx: &Fx, args: &[&str]) -> String {
    fx.sb.git(&fx.main("tool"), args)
}

/// A publish of a new session that stopped once the chain held its commit:
/// the row a push that timed out without landing leaves, without the wait.
fn stuck(fx: &Fx, files: &[(&str, &[u8])]) -> (SessionId, ReleaseGroup, u64, CommitOid) {
    let (s, g) = edit(fx, files);
    let (id, c) = stuck_run(fx, &g);
    (s, g, id, c)
}

fn stuck_run(fx: &Fx, g: &ReleaseGroup) -> (u64, CommitOid) {
    seams::fail_once(fx.git_of("tool"), FailPoint::BeforePush);
    let e = run(fx, g).unwrap_err();
    assert_eq!(e.code, Code::Unknown, "{e:?}");
    let r = last_row(fx);
    assert_eq!(r.phase, PublishPhase::Unknown);
    (r.group.id, commit_of(&e))
}

/// The row a daemon that died during a publish leaves: startup moved it from
/// `Running` to `Unknown` with no outcome.
fn crashed(fx: &Fx, g: &ReleaseGroup) -> u64 {
    let id = fx.store().record_publish(g, SystemTime::now()).unwrap();
    assert!(
        fx.store()
            .set_publish_phase(
                id,
                PublishPhase::Running,
                PublishPhase::Unknown,
                None,
                SystemTime::now()
            )
            .unwrap()
    );
    id
}

/// The commit message strata writes for publish `id` of `s`.
fn message(id: u64, s: &str) -> String {
    format!("a subject\n\nsessions: {s}\npaths: 1\nStrata-Publish: {id} (tool)\n")
}

/// Another session's publish goes through: nothing blocks the repo. It settles
/// each open row as [`place_of`] tells from the refs it left.
fn unblocked(fx: &Fx, file: &str) -> Published {
    let open = fx.store().open_publishes().unwrap();
    let (_s, g) = edit(fx, &[(file, b"export const next = 1\n")]);
    let p = run(fx, &g).unwrap_or_else(|e| panic!("the repo is still blocked: {e:?}"));
    for r in &open {
        let o = settled(fx, r.group.id);
        let found = place(fx, r);
        let told = if o["push"]["kind"] == "Pushed" {
            found == Place::Origin
        } else {
            matches!(found, Place::Nowhere { .. })
        };
        assert!(told, "{found:?}: {o}");
    }
    p
}

/// Another session's publish is refused because row `id` is still open, for
/// the reason that [`place_of`] gives.
fn blocked(fx: &Fx, file: &str, id: u64) -> Place {
    let (_s, g) = edit(fx, &[(file, b"export const next = 1\n")]);
    let e = run(fx, &g).expect_err("the open row blocks the repo");
    assert_eq!(
        (e.code, reason(&e)),
        (Code::Busy, Some("publish_unknown")),
        "{e:?}"
    );
    assert_eq!(e.detail.as_ref().unwrap()["publish"], id);
    let r = row(fx, id);
    assert_eq!(r.phase, PublishPhase::Unknown);
    place(fx, &r)
}

/// On the chain of `main` only.
fn on_chain(commit: &CommitOid) -> Place {
    Place::Chain {
        branch: "main".into(),
        commit: commit.clone(),
    }
}

/// Someone else lands on origin and the chain is replayed onto it, as
/// `push` does with a diverged chain and `chain --accept-origin` on request.
/// Returns the copy of `c`, which is on the chain and not on origin yet.
fn replayed(fx: &Fx, c: &CommitOid) -> CommitOid {
    let onto = oid(&fx.land_on_origin("tool", "main", &[("README", b"other\n")], "other"));
    let g = fx.git_of("tool");
    let base = g.merge_base(c, &onto).unwrap().expect("a fork point");
    let copy = g.replay_commits(&base, c, &onto).unwrap();
    assert_ne!(&copy, c);
    git(fx, &["update-ref", CHAIN, copy.as_str()]);
    git(fx, &["update-ref", ANCHOR, onto.as_str()]);
    copy
}

fn layouts(fx: &Fx, s: &SessionId) -> Vec<PathBuf> {
    let root = fx.store().session(s).unwrap().unwrap().manifest.root;
    fs::read_dir(root)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(".strata-publish-")
        })
        .collect()
}

// ---- nothing was written -------------------------------------------------

/// Offline, a rejected key or a fetch that timed out: git's own error is
/// `Unknown`, but no commit object exists, so nothing can be in flight.
#[test]
fn a_publish_that_wrote_nothing_does_not_block_the_repo() {
    let fx = fx();
    let url = git(&fx, &["remote", "get-url", "origin"]);
    let (_s, g) = edit(&fx, &[("src/index.ts", b"export const a = 1\n")]);
    git(
        &fx,
        &["remote", "set-url", "origin", "http://127.0.0.1:1/x.git"],
    );
    let e = run(&fx, &g).unwrap_err();
    assert_eq!(e.code, Code::Unknown, "{e:?}");
    assert!(e.message.starts_with("git fetch failed"), "{e:?}");
    assert_eq!(detail_str(&e, "commit"), None);
    let id = last_row(&fx).group.id;
    let o = settled(&fx, id);
    assert_eq!(o["stopped"], "Unknown", "{o}");
    assert_eq!(o["commit"], Value::Null, "{o}");
    assert_eq!(o["push"], Value::Null, "{o}");
    assert_eq!(o["error"]["message"], e.message.as_str(), "{o}");

    // Back online: the same call goes through.
    git(&fx, &["remote", "set-url", "origin", &url]);
    let p = run(&fx, &g).unwrap();
    assert_eq!(p.push, Some(PushOutcome::Pushed));
    assert_eq!(fx.origin_head("tool", "main"), p.commit.as_str());
}

/// A refusal between the checks and the commit removes the staging directory
/// like every other named refusal (§6): its gitfile leads to the main
/// checkout's repository.
#[test]
fn a_refusal_right_before_the_commit_leaves_no_staging_directory() {
    let fx = fx();
    let (s, g) = edit(&fx, &[("src/index.ts", b"export const a = 2\n")]);
    fs::write(fx.sb.home.join(".gitconfig"), "").unwrap();
    let e = run(&fx, &g).unwrap_err();
    assert_eq!(
        (e.code, reason(&e)),
        (Code::InvalidInput, Some("git-identity")),
        "{e:?}"
    );
    assert_eq!(layouts(&fx, &s), Vec::<PathBuf>::new());
    assert_eq!(
        settled(&fx, last_row(&fx).group.id)["stopped"],
        "InvalidInput"
    );
}

/// A failure that could not remove its staging directory keeps the row open
/// (§6, D16) until the directory is gone; then nothing is uncertain.
#[test]
fn a_staging_directory_left_by_a_failure_keeps_the_row_unknown() {
    let fx = fx();
    let (s, g) = edit(&fx, &[("src/index.ts", b"export const a = 3\n")]);
    let id = fx.store().record_publish(&g, SystemTime::now()).unwrap();
    let left = fx
        .store()
        .session(&s)
        .unwrap()
        .unwrap()
        .manifest
        .root
        .join(format!(".strata-publish-tool-{id}"));
    fs::create_dir(&left).unwrap();
    let o = json!({
        "repo": "tool",
        "commit": null,
        "push": null,
        "error": { "code": "Unknown", "detail": { "reason": "cleanup", "path": left.to_str().unwrap() } },
    });
    assert!(
        fx.store()
            .set_publish_phase(
                id,
                PublishPhase::Running,
                PublishPhase::Unknown,
                Some(&o),
                SystemTime::now()
            )
            .unwrap()
    );
    assert_eq!(
        blocked(&fx, "src/next.ts", id),
        Place::Staging(left.clone())
    );
    fs::remove_dir(&left).unwrap();
    unblocked(&fx, "src/later.ts");
    let o = settled(&fx, id);
    assert_eq!(o["stopped"], "Unknown", "{o}");
    assert_eq!(o["error"]["detail"]["reason"], "cleanup", "{o}");
}

// ---- a daemon that died --------------------------------------------------

#[test]
fn a_crashed_publish_that_never_reached_the_chain_is_closed() {
    let fx = fx();
    let (_s, g) = edit(&fx, &[("src/index.ts", b"export const a = 4\n")]);
    let id = crashed(&fx, &g);
    // The local refs alone are as old as the last fetch: no proof.
    assert_eq!(
        reconcile_unknown_from_tracking(fx.store(), fx.git_of("tool"), &repo_name("tool"), "main"),
        Vec::<u64>::new()
    );
    assert_eq!(row(&fx, id).phase, PublishPhase::Unknown);
    unblocked(&fx, "src/next.ts");
    let o = settled(&fx, id);
    assert_eq!(o["stopped"], "Interrupted", "{o}");
    assert_eq!(o["commit"], Value::Null, "{o}");
    assert_eq!(o["push"], Value::Null, "{o}");
    assert_eq!(o["reconciled"]["branch"], "main", "{o}");
}

/// The daemon died between the chain update and its store record: only the
/// commit message names the publish. The commit is on the chain, which is
/// what a push sends, so the row waits until origin has it.
#[test]
fn a_crashed_publish_whose_commit_is_on_the_chain_waits_for_origin() {
    let fx = fx();
    let (s, g) = edit(&fx, &[("src/index.ts", b"export const a = 5\n")]);
    let id = crashed(&fx, &g);
    let head = fx.read_ref("tool", TRACK).unwrap();
    let files: &[(&str, &[u8])] = &[("src/index.ts", b"export const a = 5\n")];
    let c = fx
        .sb
        .commit(&fx.main("tool"), files, &message(id, s.as_str()));
    git(&fx, &["update-ref", CHAIN, &c]);
    git(&fx, &["update-ref", ANCHOR, &head]);
    assert_eq!(blocked(&fx, "src/next.ts", id), on_chain(&oid(&c)));
    assert_eq!(row(&fx, id).outcome, None, "the row is untouched");

    git(&fx, &["push", "-q", "origin", &format!("{c}:main")]);
    unblocked(&fx, "src/later.ts");
    let o = settled(&fx, id);
    assert_eq!(o["commit"], c.as_str(), "{o}");
    assert_eq!(o["push"]["kind"], "Pushed", "{o}");
    assert_eq!(o["paths"], json!(["src/index.ts"]), "{o}");
    assert!(o.get("stopped").is_none(), "{o}");
}

/// Publish ids are per store, and one id can end another: only a commit with
/// the exact id, repo and session is this row's.
#[test]
fn commits_of_other_publishes_are_not_taken_for_the_row_s_own() {
    let fx = fx();
    let (s, g) = edit(&fx, &[("src/index.ts", b"export const a = 6\n")]);
    let id = crashed(&fx, &g);
    for (n, text) in [
        message(id + 10, s.as_str()),
        message(id, "s-zzzzzzzz"),
        format!(
            "quotes it\n\n{} said:\nStrata-Publish: {id} (tool)\n\nend",
            s
        ),
    ]
    .iter()
    .enumerate()
    {
        let file = format!("other-{n}");
        fx.land_on_origin("tool", "main", &[(file.as_str(), b"x\n")], text);
    }
    unblocked(&fx, "src/next.ts");
    assert_eq!(settled(&fx, id)["stopped"], "Interrupted");
}

/// A shallow history can end above the commit, so not finding it there says
/// nothing.
#[test]
fn a_shallow_history_proves_no_absence() {
    let fx = fx();
    let (_s, g) = edit(&fx, &[("src/index.ts", b"export const a = 7\n")]);
    let id = crashed(&fx, &g);
    let shallow = fx.main("tool").join(".git/shallow");
    fs::write(&shallow, format!("{}\n", fx.origin_head("tool", "main"))).unwrap();
    assert_eq!(blocked(&fx, "src/next.ts", id), Place::Untold);
    fs::remove_file(&shallow).unwrap();
    unblocked(&fx, "src/later.ts");
    assert_eq!(settled(&fx, id)["stopped"], "Interrupted");
}

// ---- the commit is not where the row names it ----------------------------

/// The chain transaction failed after the commit object existed: the commit
/// is on no ref, and a push only ever sends the chain ref.
#[test]
fn a_commit_that_never_reached_the_chain_is_closed() {
    for moved in [false, true] {
        let fx = fx();
        let (_s, g) = edit(&fx, &[("src/index.ts", b"export const a = 8\n")]);
        let e = if moved {
            let origin = fx.read_ref("tool", TRACK).unwrap();
            let p = seams::pause(fx.git_of("tool"), PublishFault::PauseAfterCommit);
            std::thread::scope(|sc| {
                let h = sc.spawn(|| run(&fx, &g));
                p.wait_until_paused();
                git(&fx, &["update-ref", CHAIN, &origin]);
                git(&fx, &["update-ref", ANCHOR, &origin]);
                p.release();
                h.join().unwrap()
            })
            .unwrap_err()
        } else {
            seams::fail_once(fx.git_of("tool"), FailPoint::BeforeRefs);
            run(&fx, &g).unwrap_err()
        };
        let c = commit_of(&e);
        let id = last_row(&fx).group.id;
        assert_eq!(row(&fx, id).phase, PublishPhase::Unknown, "moved: {moved}");
        unblocked(&fx, "src/next.ts");
        let o = settled(&fx, id);
        assert_eq!(o["stopped"], "Unknown", "moved: {moved}: {o}");
        assert_eq!(o["commit"], Value::Null, "{o}");
        assert_eq!(o["reconciled"]["commit"], c.as_str(), "{o}");
        assert_eq!(o["error"]["detail"]["push"], Value::Null, "{o}");
    }
}

/// `push` replays a diverged chain, so origin gets a copy and never the
/// commit the row names.
#[test]
fn a_replayed_copy_settles_the_row_once_origin_has_it() {
    let fx = fx();
    let (_s, _g, id, c) = stuck(&fx, &[("src/index.ts", b"export const a = 9\n")]);
    let copy = replayed(&fx, &c);
    // On the chain only: nothing says that it landed.
    assert_eq!(blocked(&fx, "src/next.ts", id), on_chain(&c));
    git(&fx, &["push", "-q", "origin", &format!("{copy}:main")]);
    unblocked(&fx, "src/later.ts");
    let o = settled(&fx, id);
    assert_eq!(o["commit"], c.as_str(), "{o}");
    assert_eq!(o["reconciled"]["copy"], copy.as_str(), "{o}");
    assert_eq!(o["push"]["kind"], "Pushed", "{o}");
    assert!(o.get("stopped").is_none(), "{o}");
}

/// `chain --accept-origin` without a replay: the human took the commit off
/// the chain, and origin does not have it.
#[test]
fn a_commit_dropped_from_the_chain_closes_the_row_as_dropped() {
    let fx = fx();
    let (_s, g, id, c) = stuck(&fx, &[("src/index.ts", b"export const a = 10\n")]);
    let onto = fx.land_on_origin("tool", "main", &[("README", b"other\n")], "other");
    git(&fx, &["update-ref", CHAIN, &onto]);
    git(&fx, &["update-ref", ANCHOR, &onto]);
    // The session still holds the change. Publishing it again is a new
    // publish: the dropped one neither landed the files nor used up the
    // checkpoint's message.
    let p = run(&fx, &g).unwrap();
    assert_eq!(p.message_source, Source::Checkpoints);
    assert_eq!(p.push, Some(PushOutcome::Pushed));
    let o = settled(&fx, id);
    assert_eq!(o["stopped"], "Dropped", "{o}");
    assert_eq!(o["commit"], Value::Null, "{o}");
    assert_eq!(o["reconciled"]["commit"], c.as_str(), "{o}");
    assert!(o.get("paths").is_none(), "{o}");
}

/// `publish.branch` changed after the push: the row is judged on the branch
/// its push went to.
#[test]
fn a_row_is_judged_on_the_branch_it_was_pushed_to() {
    let mut fx = fx();
    git(&fx, &["push", "-q", "origin", "main:release"]);
    let (_s, _g, id, c) = stuck(&fx, &[("src/index.ts", b"export const a = 11\n")]);
    fx.cfg_mut("tool").publish.branch = "release".into();
    fx.git_of("tool").fetch("origin", "release").unwrap();
    // Not on release, but still on main's chain.
    assert_eq!(blocked(&fx, "src/next.ts", id), on_chain(&c));
    git(&fx, &["push", "-q", "origin", &format!("{c}:main")]);
    unblocked(&fx, "src/later.ts");
    let o = settled(&fx, id);
    assert_eq!(o["commit"], c.as_str(), "{o}");
    assert_eq!(o["reconciled"]["branch"], "main", "{o}");
    assert_eq!(o["reconciled"]["remote"], c.as_str(), "{o}");
}

/// The other way out for it: the commit gets to today's branch.
#[test]
fn a_commit_merged_into_todays_branch_settles_the_row() {
    let mut fx = fx();
    git(&fx, &["push", "-q", "origin", "main:release"]);
    let (_s, _g, id, c) = stuck(&fx, &[("src/index.ts", b"export const a = 12\n")]);
    fx.cfg_mut("tool").publish.branch = "release".into();
    assert_eq!(blocked(&fx, "src/next.ts", id), on_chain(&c));
    git(&fx, &["push", "-q", "origin", &format!("{c}:release")]);
    unblocked(&fx, "src/later.ts");
    let o = settled(&fx, id);
    assert_eq!(o["commit"], c.as_str(), "{o}");
    assert_eq!(o["push"]["kind"], "Pushed", "{o}");
    assert_eq!(o["reconciled"]["branch"], "release", "{o}");
}

/// Without the branch a row went to there is nothing to read that says whether
/// the commit got there. The row stays until origin has a branch of that name.
#[test]
fn a_row_whose_branch_is_gone_stays_until_origin_has_it_again() {
    let mut fx = fx();
    git(&fx, &["push", "-q", "origin", "main:old"]);
    fx.cfg_mut("tool").publish.branch = "old".into();
    let (_s, _g, id, c) = stuck(&fx, &[("src/index.ts", b"export const a = 13\n")]);
    git(&fx, &["update-ref", "-d", "refs/strata/publish/old"]);
    git(&fx, &["push", "-q", "origin", ":old"]);
    fx.cfg_mut("tool").publish.branch = "main".into();
    let gone = Place::Nowhere {
        branch: Some("old".into()),
    };
    assert_eq!(blocked(&fx, "src/next.ts", id), gone);
    git(&fx, &["push", "-q", "origin", "main:old"]);
    unblocked(&fx, "src/later.ts");
    let o = settled(&fx, id);
    assert_eq!(o["stopped"], "Dropped", "{o}");
    assert_eq!(o["reconciled"]["commit"], c.as_str(), "{o}");
    assert_eq!(o["reconciled"]["branch"], "old", "{o}");
}

// ---- what landed ---------------------------------------------------------

/// A reconciled row names the files that landed, as a publish that finished
/// does, so an assignment ends with it.
#[test]
fn a_reconciled_publish_names_its_files_and_ends_their_assignment() {
    let fx = fx();
    let (_a, ga) = edit(
        &fx,
        &[
            ("src/index.ts", b"export const a = 12\n"),
            ("src/old.ts", b"o\n"),
        ],
    );
    let (_b, gb) = edit(&fx, &[("src/index.ts", b"export const a = 13\n")]);
    run(&fx, &ga).unwrap();
    let e = run(&fx, &gb).unwrap_err();
    assert_eq!(e.code, Code::Conflict, "{e:?}");
    let conflict = e.detail.as_ref().unwrap()["publish"].as_u64().unwrap();

    let s = fx.new_session(&["tool"]);
    fx.edit(
        &s,
        "tool",
        &[
            ("src/index.ts", b"export const a = 14\n"),
            ("src/new.ts", b"n\n"),
        ],
    );
    fs::remove_file(fx.ws(&s, "tool").join("src/old.ts")).unwrap();
    let cp = fx.checkpoint(&s, "tool");
    let files = ["src/index.ts", "src/new.ts", "src/old.ts"];
    let g = group(vec![batch(&s, "tool", cp.id, &files)]);
    assign(fx.store(), conflict, &rp("src/index.ts"), s.clone()).unwrap();
    let (id, c) = stuck_run(&fx, &g);
    git(&fx, &["push", "-q", "origin", &format!("{c}:main")]);

    unblocked(&fx, "src/later.ts");
    assert_eq!(settled(&fx, id)["paths"], json!(files));
    let rows = fx.store().publishes().unwrap();
    assert!(assigned_to(&rows, &s).is_empty(), "the path landed");
    // Any session may publish the path again.
    let (_n, gn) = edit(&fx, &[("src/index.ts", b"export const a = 18\n")]);
    run(&fx, &gn).unwrap();
}

/// The publish ended before the path was assigned, so its reconcile, however
/// late, does not end that assignment.
#[test]
fn a_reconcile_does_not_end_an_assignment_made_after_the_publish() {
    let fx = fx();
    let (_a, ga) = edit(&fx, &[("src/index.ts", b"export const a = 15\n")]);
    let (b, gb) = edit(&fx, &[("src/index.ts", b"export const a = 16\n")]);
    run(&fx, &ga).unwrap();
    let e = run(&fx, &gb).unwrap_err();
    let conflict = e.detail.as_ref().unwrap()["publish"].as_u64().unwrap();
    let (_s, _g, id, c) = stuck(&fx, &[("src/index.ts", b"export const a = 17\n")]);
    let ended = row(&fx, id).ended.expect("ended");
    std::thread::sleep(std::time::Duration::from_millis(5));
    assign(fx.store(), conflict, &rp("src/index.ts"), b.clone()).unwrap();
    git(&fx, &["push", "-q", "origin", &format!("{c}:main")]);
    unblocked(&fx, "src/later.ts");
    assert_eq!(settled(&fx, id)["paths"], json!(["src/index.ts"]));
    assert_eq!(row(&fx, id).ended, Some(ended));
    let rows = fx.store().publishes().unwrap();
    assert_eq!(
        assigned_to(&rows, &b)[&repo_name("tool")],
        vec!["src/index.ts".to_string()]
    );
}
