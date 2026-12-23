//! What may move under a strict publish plan (publish.md, "Strict publish
//! plans"): the daemon puts an idle workspace onto a newer main by itself, and
//! that is no change of what was reviewed. Commits that a plan stands on must
//! stay where they were.

mod support;
#[path = "support/strict.rs"]
mod world;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use strata_publish::RebaseReport;
use strata_types::{Code, CommitOid, PlanLanded, PublishPlan, ReleaseGroup, SessionId};
use support::*;
use world::{
    commit_tree, delivered, edited, follow_main, inspect, paths, plan, prepare, publish, verify,
    why,
};

const TOOL: &str = "tool";
const CHAIN: &str = "refs/strata/publish/main";

fn push(fx: &Fx, refspec: &str) {
    let main = fx.main(TOOL);
    fx.sb.git(&main, &["push", "-q", "-f", "origin", refspec]);
}

/// `tool` with files under `src` that main and a session both change.
fn fx() -> Fx {
    let fx = Fx::with(&[TOOL]);
    let files: [(&str, &[u8]); 4] = [
        ("src/both", b"1\n2\n3\n4\n5\n"),
        ("src/same", b"old\n"),
        ("src/gone", b"gone\n"),
        ("src/mine", b"old\n"),
    ];
    fx.sb.commit(&fx.main(TOOL), &files, "files");
    push(&fx, "main");
    fx.git_of(TOOL).fetch("origin", "main").unwrap();
    fx
}

fn head(fx: &Fx) -> CommitOid {
    CommitOid::try_from(fx.origin_head(TOOL, "main")).unwrap()
}

/// A plan of `src` whose session stands behind a main that changed `src` too:
/// one file on both sides, one the same way, one deleted by both.
fn behind(fx: &Fx) -> (SessionId, PublishPlan) {
    let session = fx.new_session(&[TOOL]);
    let ws = fx.ws(&session, TOOL);
    let mine: [(&str, &[u8]); 3] = [
        ("src/both", b"one\n2\n3\n4\n5\n"),
        ("src/same", b"new\n"),
        ("src/mine", b"mine\n"),
    ];
    fx.edit(&session, TOOL, &mine);
    fs::remove_file(ws.join("src/gone")).unwrap();

    let main = fx.main(TOOL);
    fx.sb.git(&main, &["rm", "-q", "src/gone"]);
    let theirs: [(&str, &[u8]); 3] = [
        ("src/both", b"1\n2\n3\n4\nfive\n"),
        ("src/same", b"new\n"),
        ("src/theirs", b"theirs\n"),
    ];
    fx.sb.commit(&main, &theirs, "theirs");
    push(fx, "main");

    let cp = fx.checkpoint(&session, TOOL);
    let request = group(vec![batch(&session, TOOL, cp.id, &["src"])]);
    let plan = plan(vec![prepare(fx, TOOL, &request).unwrap()], Vec::new());
    (session, plan)
}

fn entries(fx: &Fx, session: &SessionId) -> Vec<String> {
    let held = world::scan(fx, session, &repo_name(TOOL)).unwrap();
    held.entries.iter().map(|e| e.path.to_string()).collect()
}

#[test]
fn a_workspace_that_followed_main_delivers_the_reviewed_tree() {
    let fx = fx();
    let (session, plan) = behind(&fx);
    let all = ["src/both", "src/gone", "src/mine", "src/same"];
    assert_eq!(entries(&fx, &session), all);
    follow_main(&fx, TOOL, &session);
    // What main has as well is the session's own no longer, and what both
    // changed is merged.
    assert_eq!(entries(&fx, &session), ["src/both", "src/mine"]);
    let merged = fs::read(fx.ws(&session, TOOL).join("src/both")).unwrap();
    assert_eq!(merged, b"one\n2\n3\n4\nfive\n");

    let found = inspect(&fx, TOOL, &plan, &[]);
    assert!(found.is_empty(), "{found:?}");
    verify(&fx, TOOL, &plan, &[]).unwrap();
    let done = publish(&fx, TOOL, &plan, &[]).unwrap();
    assert_eq!(
        commit_tree(&fx, TOOL, done.commit.as_str()),
        plan.repos[0].tree.as_str()
    );
    let after = &done.rebases[0].1;
    assert!(matches!(after, RebaseReport::Moved { .. }), "{after:?}");
    assert!(entries(&fx, &session).is_empty());
}

#[test]
fn an_edit_after_the_move_expires_the_plan() {
    let fx = fx();
    let (session, plan) = behind(&fx);
    follow_main(&fx, TOOL, &session);
    let ws = fx.ws(&session, TOOL);
    let edits: [(&str, &[u8]); 7] = [
        ("src/mine", b"later\n"),
        // Taken back: the workspace has nothing of its own there.
        ("src/mine", b"old\n"),
        ("src/both", b"1\n2\n3\n4\nfive\n"),
        ("src/both", b"one\n2\n3\n4\nfive\nsix\n"),
        ("src/same", b"later\n"),
        ("src/gone", b"back\n"),
        ("src/theirs", b"mine now\n"),
    ];
    for (path, content) in edits {
        let held = fs::read(ws.join(path)).ok();
        fx.edit(&session, TOOL, &[(path, content)]);
        let before = delivered(&fx, TOOL);
        for e in [
            verify(&fx, TOOL, &plan, &[]).unwrap_err(),
            publish(&fx, TOOL, &plan, &[]).unwrap_err(),
        ] {
            assert_eq!((e.code, why(&e)), (Code::Drift, "source_changed"), "{e:?}");
            assert_eq!(paths(&e), [path]);
        }
        assert_eq!(delivered(&fx, TOOL), before);
        match held {
            Some(held) => fx.edit(&session, TOOL, &[(path, &held)]),
            None => fs::remove_file(ws.join(path)).unwrap(),
        }
    }
    verify(&fx, TOOL, &plan, &[]).unwrap();
}

/// `request` published the ordinary way, and the plan of the same request.
fn already_landed(fx: &Fx, request: &ReleaseGroup) -> (CommitOid, PublishPlan) {
    let deps = fx.deps_ctx(TOOL);
    let sessions = fx.sessions();
    let done = strata_publish::publish(&fx.ctx(&deps, &sessions), request, None).unwrap();
    let b = &request.batches[0];
    let cp = fx.store().checkpoint(&b.session, b.checkpoint).unwrap();
    let landed = PlanLanded {
        repo: repo_name(TOOL),
        session: b.session.clone(),
        checkpoint: b.checkpoint,
        path: b.paths[0].clone(),
        files: strata_publish::strict::files(&cp, &b.paths),
        publish: done.id,
        commit: done.commit.clone(),
        push: serde_json::Value::Null,
    };
    (done.commit, plan(Vec::new(), vec![landed]))
}

#[test]
fn a_landed_selector_may_leave_the_workspace_that_it_came_from() {
    let fx = fx();
    let (session, request) = edited(&fx, TOOL, "src/mine", b"mine\n");
    // The plan saw the edit in the workspace, which has moved past it since.
    let (_, plan) = already_landed(&fx, &request);
    assert_eq!(plan.landed[0].files.len(), 1);
    assert!(entries(&fx, &session).is_empty());
    assert!(inspect(&fx, TOOL, &plan, &[]).is_empty());
    verify(&fx, TOOL, &plan, &[]).unwrap();

    fx.edit(&session, TOOL, &[("src/mine", b"later\n")]);
    let e = verify(&fx, TOOL, &plan, &[]).unwrap_err();
    assert_eq!(why(&e), "source_changed");
    assert_eq!(paths(&e), ["src/mine"]);
}

#[test]
fn a_commit_that_left_the_chain_proves_nothing() {
    let mut fx = fx();
    fx.cfg_mut(TOOL).publish.push = false;
    let main = fx.main(TOOL);
    let (session, request) = edited(&fx, TOOL, "src/mine", b"mine\n");
    let (commit, plan) = already_landed(&fx, &request);
    verify(&fx, TOOL, &plan, &[]).unwrap();

    fx.sb.git(&main, &["update-ref", "-d", CHAIN]);
    let found = inspect(&fx, TOOL, &plan, &[]);
    let refused = verify(&fx, TOOL, &plan, &[]).unwrap_err();
    for e in found.iter().chain([&refused]) {
        assert_eq!((e.code, why(e)), (Code::Drift, "landed_commit_gone"));
        assert_eq!(detail_str(e, "commit"), Some(commit.as_str()));
        assert_eq!(detail_str(e, "session"), Some(session.as_str()));
        assert_eq!(paths(e), ["src/mine"]);
    }
    assert_eq!(found.len(), 1);

    // The copy a replay makes keeps the trailers, and it counts.
    fx.sb.commit(&main, &[("theirs", b"theirs\n")], "theirs");
    fx.sb.git(&main, &["cherry-pick", commit.as_str()]);
    push(&fx, "main");
    verify(&fx, TOOL, &plan, &[]).unwrap();
}

#[test]
fn an_origin_that_lost_commits_is_a_moved_target() {
    let mut fx = fx();
    fx.cfg_mut(TOOL).publish.push = false;
    let before = head(&fx);
    let (_, first) = edited(&fx, TOOL, "src/same", b"first\n");
    let (first, _) = already_landed(&fx, &first);
    let (_, second) = edited(&fx, TOOL, "src/both", b"second\n");
    already_landed(&fx, &second);
    // Half of the chain is at origin when the plan is made.
    push(&fx, &format!("{first}:main"));
    let (_, request) = edited(&fx, TOOL, "src/mine", b"mine\n");
    let plan = plan(vec![prepare(&fx, TOOL, &request).unwrap()], Vec::new());
    let target = &plan.repos[0].target;
    assert_eq!((&target.origin, target.base == first), (&first, false));
    verify(&fx, TOOL, &plan, &[]).unwrap();

    // Without it the push would send more than was shown.
    push(&fx, &format!("{before}:main"));
    let e = verify(&fx, TOOL, &plan, &[]).unwrap_err();
    assert_eq!(
        (e.code, reason(&e)),
        (Code::HeadMoved, Some("plan_target_moved")),
        "{e:?}"
    );
    assert_eq!(detail_str(&e, "now"), Some(target.base.as_str()));
    assert_eq!(detail_str(&e, "planned_origin"), Some(first.as_str()));
    assert_eq!(detail_str(&e, "now_origin"), Some(before.as_str()));

    // The rest of the chain arriving there is no move.
    push(&fx, &format!("{}:main", target.base));
    verify(&fx, TOOL, &plan, &[]).unwrap();
}

/// A session of `tool` on `base`, which main may not have yet.
fn session_at(fx: &Fx, base: &str) -> SessionId {
    let new = fx.sessions().new_at(
        None,
        &[repo_name(TOOL)],
        strata_session::Layout::Only,
        None,
        &BTreeMap::from([(repo_name(TOOL), base.to_owned())]),
    );
    new.unwrap().manifest.id
}

fn reset(fx: &Fx, main: &Path, to: &str) {
    fx.sb.git(main, &["reset", "-q", "--hard", to]);
    push(fx, "main");
    fx.git_of(TOOL).fetch("origin", "main").unwrap();
}

#[test]
fn what_a_plan_is_a_difference_from_belongs_to_main() {
    let mut fx = fx();
    let main = fx.main(TOOL);
    push(&fx, "main:release");
    fx.cfg_mut(TOOL).publish.branch = "release".into();
    let old = fx.sb.head(&main);
    let ahead = fx.sb.commit(&main, &[("ahead", b"ahead\n")], "ahead");
    let session = session_at(&fx, &ahead);
    fx.edit(&session, TOOL, &[("src/mine", b"mine\n")]);
    let cp = fx.checkpoint(&session, TOOL);
    let request = group(vec![batch(&session, TOOL, cp.id, &["src/mine"])]);
    let off_main = |e: &strata_types::StrataError| {
        let what = (e.code, reason(e));
        assert_eq!(
            what,
            (Code::InvalidInput, Some("base_not_on_main")),
            "{e:?}"
        );
        assert_eq!(detail_str(e, "base"), Some(ahead.as_str()));
    };
    off_main(&prepare(&fx, TOOL, &request).unwrap_err());

    // It is on main now, and nobody has fetched that.
    push(&fx, "main");
    let plan = plan(vec![prepare(&fx, TOOL, &request).unwrap()], Vec::new());
    verify(&fx, TOOL, &plan, &[]).unwrap();

    // It leaves main again.
    reset(&fx, &main, &old);
    off_main(&verify(&fx, TOOL, &plan, &[]).unwrap_err());
    off_main(&publish(&fx, TOOL, &plan, &[]).unwrap_err());
}

/// A plan whose session has published something else since, and that commit was
/// dropped: the target is what it was, and only the workspace still has the
/// content. The session, the plan and the dropped commit.
fn left_behind(fx: &mut Fx) -> (SessionId, PublishPlan, CommitOid) {
    fx.cfg_mut(TOOL).publish.push = false;
    let (session, request) = edited(fx, TOOL, "src/mine", b"mine\n");
    let plan = plan(vec![prepare(fx, TOOL, &request).unwrap()], Vec::new());
    world::record(fx, &plan);
    fx.edit(&session, TOOL, &[("src/other", b"other\n")]);
    let cp = fx.checkpoint(&session, TOOL);
    let other = group(vec![batch(&session, TOOL, cp.id, &["src/other"])]);
    let (dropped, _) = already_landed(fx, &other);
    fx.sb.git(&fx.main(TOOL), &["update-ref", "-d", CHAIN]);
    (session, plan, dropped)
}

#[test]
fn a_run_takes_no_workspace_off_a_commit_that_left_main() {
    let mut fx = fx();
    let (session, plan, dropped) = left_behind(&mut fx);
    let before = delivered(&fx, TOOL);
    let mut refused = inspect(&fx, TOOL, &plan, &[]);
    refused.push(verify(&fx, TOOL, &plan, &[]).unwrap_err());
    refused.push(publish(&fx, TOOL, &plan, &[]).unwrap_err());
    assert_eq!(refused.len(), 3);
    for e in &refused {
        assert_eq!(reason(e), Some("base_not_on_main"), "{e:?}");
        assert_eq!(detail_str(e, "base"), Some(dropped.as_str()));
    }
    assert_eq!(delivered(&fx, TOOL), before);
    let kept = fs::read(fx.ws(&session, TOOL).join("src/other")).unwrap();
    assert_eq!(kept, b"other\n");
}

/// Where a session stood is no question any more once it is gone.
#[test]
fn a_session_that_is_gone_is_told_so_wherever_it_stood() {
    let mut fx = fx();
    let (gone, plan, _) = left_behind(&mut fx);
    world::remove(&fx, &gone);
    let mut refused = inspect(&fx, TOOL, &plan, &[]);
    refused.push(verify(&fx, TOOL, &plan, &[]).unwrap_err());
    refused.push(publish(&fx, TOOL, &plan, &[]).unwrap_err());
    let told: Vec<&str> = refused.iter().map(why).collect();
    assert_eq!(told, ["session_removed"; 3], "{refused:?}");
}
