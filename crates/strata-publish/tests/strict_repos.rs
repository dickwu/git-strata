//! Strict publish plans of several repos and several sessions: the versions
//! the checks see beside a repo, and what a finished repo may change of them.

mod support;
#[path = "support/strict.rs"]
mod world;

use std::collections::BTreeMap;

use strata_publish::message::Messages;
use strata_types::{Code, PlanRepo, PublishPlan, SessionId, StrataError};
use support::*;
use world::{
    commit_tree, delivered, edited, follow_main, paths, plan, prepare, publish, verify, why,
};

/// `tool`'s checks read `../lib`.
fn fx() -> Fx {
    let mut fx = Fx::with(&["lib", "tool"]);
    for repo in ["lib", "tool"] {
        fx.git_of(repo).fetch("origin", "main").unwrap();
    }
    let lib = fx.rn("lib");
    let cfg = fx.cfg_mut("tool");
    cfg.checks = vec!["test -f ../lib/package.json".into()];
    cfg.check_siblings = vec![lib];
    fx
}

/// `session` edits `src/index.ts` in `repo`; the plan of that.
fn part(fx: &Fx, session: &SessionId, repo: &str) -> PlanRepo {
    fx.edit(session, repo, &[("src/index.ts", b"reviewed\n")]);
    let cp = fx.checkpoint(session, repo);
    let request = group(vec![batch(session, repo, cp.id, &["src/index.ts"])]);
    let messages = Messages {
        message: Some(format!("change {repo}")),
        message_for: BTreeMap::new(),
    };
    world::prepare_with(fx, repo, &request, &messages).unwrap()
}

fn sibling_moved(e: &StrataError) {
    assert_eq!(
        (e.code, why(e)),
        (Code::Drift, "check_sibling_moved"),
        "{e:?}"
    );
    assert_eq!(detail_str(e, "sibling"), Some("lib"));
}

/// Publish `lib` of `plan`, then `tool`, which reads the new `lib`.
fn deliver_both(fx: &Fx, plan: &PublishPlan) {
    let planned = plan.repos[1].siblings[0].clone();
    assert_ne!(planned.base.tree, plan.repos[0].tree);
    let lib = publish(fx, "lib", plan, &[]).unwrap();
    assert_eq!(
        commit_tree(fx, "lib", lib.commit.as_str()),
        plan.repos[0].tree.as_str()
    );

    // Only the advance this very plan made is legal.
    let before = delivered(fx, "tool");
    let e = verify(fx, "tool", plan, &[]).unwrap_err();
    sibling_moved(&e);
    let detail = e.detail.as_ref().unwrap();
    assert_eq!(detail["now"]["tree"], plan.repos[0].tree.as_str());
    assert_eq!(delivered(fx, "tool"), before);

    assert_eq!(world::inspect(fx, "tool", plan, &[]).len(), 1);
    assert!(world::inspect(fx, "tool", plan, &["lib"]).is_empty());
    verify(fx, "tool", plan, &["lib"]).unwrap();
    let tool = publish(fx, "tool", plan, &["lib"]).unwrap();
    assert_eq!(tool.checks_ran, 1);
    assert_eq!(
        commit_tree(fx, "tool", tool.commit.as_str()),
        plan.repos[1].tree.as_str()
    );
}

#[test]
fn a_later_repo_meets_the_base_its_session_got_from_an_earlier_one() {
    let fx = fx();
    let session = fx.new_session(&["lib", "tool"]);
    let repos = ["lib", "tool"].map(|repo| part(&fx, &session, repo));
    let plan = plan(repos.to_vec(), Vec::new());
    let sibling = &plan.repos[1].siblings[0];
    assert_eq!(sibling.session.as_ref(), Some(&session));
    assert_eq!(sibling.base, fx.base_of(&session, "lib"));
    deliver_both(&fx, &plan);
}

#[test]
fn a_later_repo_meets_the_main_tip_an_earlier_one_made() {
    let fx = fx();
    let slim = |repo: &str| {
        let only = strata_session::Layout::Only;
        let new = fx.sessions().new_with(None, &[repo_name(repo)], only);
        new.unwrap().manifest.id
    };
    let (theirs, mine) = (slim("lib"), slim("tool"));
    let repos = vec![part(&fx, &theirs, "lib"), part(&fx, &mine, "tool")];
    let plan = plan(repos, Vec::new());
    assert_eq!(plan.repos[1].siblings[0].session, None);
    deliver_both(&fx, &plan);
}

#[test]
fn a_sibling_that_someone_else_moved_expires_the_plan() {
    let mut fx = fx();
    let only = strata_session::Layout::Only;
    let session = fx.sessions().new_with(None, &[repo_name("tool")], only);
    let session = session.unwrap().manifest.id;
    let plan = plan(vec![part(&fx, &session, "tool")], Vec::new());
    fx.land_on_origin("lib", "main", &[("theirs", b"theirs\n")], "theirs");
    let before = delivered(&fx, "tool");
    // `lib` is not in this plan, so nothing it holds came from it.
    for done in [&[][..], &["lib"]] {
        sibling_moved(&world::inspect(&fx, "tool", &plan, done)[0]);
        sibling_moved(&verify(&fx, "tool", &plan, done).unwrap_err());
        sibling_moved(&publish(&fx, "tool", &plan, done).unwrap_err());
    }
    assert_eq!(delivered(&fx, "tool"), before);

    // Without checks nothing reads a sibling, and none is pinned.
    fx.cfg_mut("tool").checks.clear();
    let plan = world::plan(vec![part(&fx, &session, "tool")], Vec::new());
    assert!(plan.repos[0].siblings.is_empty());
    fx.land_on_origin("lib", "main", &[("more", b"more\n")], "more");
    verify(&fx, "tool", &plan, &[]).unwrap();
}

#[test]
fn the_sessions_own_copy_of_a_sibling_is_held_to_its_version() {
    let fx = fx();
    let session = fx.new_session(&["lib", "tool"]);
    let plan = plan(vec![part(&fx, &session, "tool")], Vec::new());
    // The checks read the base of the session's copy, wherever main is.
    fx.land_on_origin("lib", "main", &[("theirs", b"theirs\n")], "theirs");
    verify(&fx, "tool", &plan, &[]).unwrap();

    // Moved by the daemon, it has other content for them.
    follow_main(&fx, "lib", &session);
    let before = delivered(&fx, "tool");
    sibling_moved(&verify(&fx, "tool", &plan, &[]).unwrap_err());
    sibling_moved(&publish(&fx, "tool", &plan, &[]).unwrap_err());
    assert_eq!(delivered(&fx, "tool"), before);
}

#[test]
fn the_fix_asks_again_for_what_is_still_open_with_its_message() {
    let fx = fx();
    let session = fx.new_session(&["lib", "tool"]);
    let repos = ["lib", "tool"].map(|repo| part(&fx, &session, repo));
    let plan = plan(repos.to_vec(), Vec::new());
    fx.edit(&session, "tool", &[("src/index.ts", b"since the review\n")]);

    let tool = format!("--from '{session}:tool:src/index.ts'");
    let e = verify(&fx, "tool", &plan, &["lib"]).unwrap_err();
    assert_eq!(
        detail_str(&e, "fix").unwrap(),
        format!("git-strata publish --prepare {tool} --message-for 'tool=change tool'")
    );
    let e = verify(&fx, "tool", &plan, &[]).unwrap_err();
    assert_eq!(
        detail_str(&e, "fix").unwrap(),
        format!(
            "git-strata publish --prepare --from '{session}:lib:src/index.ts' {tool} \
             --message-for 'lib=change lib' --message-for 'tool=change tool'"
        )
    );
}

#[test]
fn a_commit_of_two_sessions_is_held_to_both() {
    let fx = fx();
    let (one, first) = edited(&fx, "lib", "src/index.ts", b"one\n");
    let (two, second) = edited(&fx, "lib", "package.json", b"{}\n");
    let request = group([first.batches, second.batches].concat());
    let plan = plan(vec![prepare(&fx, "lib", &request).unwrap()], Vec::new());
    assert_eq!(plan.repos[0].diff.len(), 2);

    for (session, path) in [(&one, "src/index.ts"), (&two, "package.json")] {
        let held = std::fs::read(fx.ws(session, "lib").join(path)).unwrap();
        fx.edit(session, "lib", &[(path, b"since the review\n")]);
        let e = verify(&fx, "lib", &plan, &[]).unwrap_err();
        assert_eq!(detail_str(&e, "session"), Some(session.as_str()));
        assert_eq!(paths(&e), [path]);
        fx.edit(session, "lib", &[(path, &held)]);
    }
    let done = publish(&fx, "lib", &plan, &[]).unwrap();
    assert_eq!(
        commit_tree(&fx, "lib", done.commit.as_str()),
        plan.repos[0].tree.as_str()
    );
    assert_eq!(done.rebases.len(), 2);
}
