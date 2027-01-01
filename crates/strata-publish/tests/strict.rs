//! Strict publish plans of one repo (publish.md, "Strict publish plans"):
//! what a plan pins, that a run commits exactly that, and what refuses it.

mod support;
#[path = "support/strict.rs"]
mod world;

use std::collections::BTreeMap;
use std::fs::{self, Permissions};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use strata_publish::message::Messages;
use strata_publish::strict::refusal;
use strata_types::{
    Action, Code, ConfirmToken, PlanFileKind, PlanId, PlanLanded, PlanRepo, PublishPlan,
    PushOutcome, StrataError,
};
use support::*;
use world::{
    commit_tree, delivered, edited, inspect, paths, plan, plan_id, prepare, publish, verify, why,
};

const TOOL: &str = "tool";

/// `tool` with a file of every kind a selection can meet.
fn fx() -> Fx {
    let fx = Fx::with(&[TOOL]);
    let main = fx.main(TOOL);
    symlink("src/index.ts", main.join("link")).unwrap();
    fx.sb.git(&main, &["add", "link"]);
    let files: [(&str, &[u8]); 7] = [
        ("src/keep.ts", b"keep\n"),
        ("src/gone.ts", b"gone\n"),
        ("src/old.ts", b"a file with a name of its own\n"),
        ("run.sh", b"#!/bin/sh\n"),
        ("dir/a", b"a\n"),
        ("dir/b", b"b\n"),
        ("file", b"file\n"),
    ];
    fx.sb.commit(&main, &files, "more files");
    fx.sb.git(&main, &["push", "-q", "origin", "main"]);
    fx.git_of(TOOL).fetch("origin", "main").unwrap();
    fx
}

fn exec(path: &Path) {
    fs::set_permissions(path, Permissions::from_mode(0o755)).unwrap();
}

/// Every kind of change under `src`, `run.sh`, `link`, `dir` and `file`.
fn change_everything(ws: &Path) {
    fs::write(ws.join("src/index.ts"), "export const a = 1\n").unwrap();
    fs::write(ws.join("src/new.ts"), "new\n").unwrap();
    fs::remove_file(ws.join("src/gone.ts")).unwrap();
    fs::rename(ws.join("src/old.ts"), ws.join("src/moved.ts")).unwrap();
    exec(&ws.join("run.sh"));
    fs::remove_file(ws.join("link")).unwrap();
    symlink("src/new.ts", ws.join("link")).unwrap();
    fs::remove_dir_all(ws.join("dir")).unwrap();
    fs::write(ws.join("dir"), "a file now\n").unwrap();
    fs::remove_file(ws.join("file")).unwrap();
    fs::create_dir(ws.join("file")).unwrap();
    fs::write(ws.join("file/inner"), "inner\n").unwrap();
}

/// Both ends of a file that became a directory, or the reverse, are selected.
const EVERYTHING: [&str; 8] = [
    "src",
    "run.sh",
    "link",
    "dir",
    "dir/a",
    "dir/b",
    "file",
    "file/inner",
];

/// `path → kind` and `path → mode` of what a plan expanded.
fn files(repo: &PlanRepo) -> BTreeMap<String, (PlanFileKind, Option<u32>)> {
    let files = repo.batches[0].files.iter();
    let files = files.map(|f| {
        let mode = f.content.as_ref().map(|c| c.mode);
        (f.path.to_string(), (f.kind, mode))
    });
    files.collect()
}

fn expired(e: &StrataError, reason: &str) {
    assert_eq!(e.code, Code::Drift, "{e:?}");
    assert_eq!(support::reason(e), Some("plan_expired"), "{e:?}");
    assert_eq!(why(e), reason, "{e:?}");
    assert!(refusal(e).is_some());
    assert_eq!(detail_str(e, "repo"), Some(TOOL));
    let fix = detail_str(e, "fix").expect("a fix");
    assert!(
        fix.starts_with("git-strata publish --prepare --from "),
        "{fix}"
    );
}

#[test]
fn a_plan_pins_every_kind_of_change_and_leaves_nothing_behind() {
    let fx = fx();
    let session = fx.new_session(&[TOOL]);
    change_everything(&fx.ws(&session, TOOL));
    fx.edit(&session, TOOL, &[("unselected", b"stays out\n")]);
    let cp = fx.checkpoint(&session, TOOL);
    let request = group(vec![batch(&session, TOOL, cp.id, &EVERYTHING)]);
    let (before, refs) = (delivered(&fx, TOOL), fx.refs(TOOL));

    let repo = prepare(&fx, TOOL, &request).unwrap();

    use PlanFileKind::*;
    let want = [
        ("dir", (Added, Some(0o100644))),
        ("dir/a", (Deleted, None)),
        ("dir/b", (Deleted, None)),
        ("file", (Deleted, None)),
        ("file/inner", (Added, Some(0o100644))),
        ("link", (Modified, Some(0o120000))),
        ("run.sh", (Modified, Some(0o100755))),
        ("src/gone.ts", (Deleted, None)),
        ("src/index.ts", (Modified, Some(0o100644))),
        ("src/moved.ts", (Renamed, Some(0o100644))),
        ("src/new.ts", (Added, Some(0o100644))),
        ("src/old.ts", (Deleted, None)),
    ];
    let want = want.map(|(path, what)| (path.to_owned(), what));
    assert_eq!(files(&repo), BTreeMap::from(want));
    // The diff of the candidate names the same paths, and git's own modes.
    let diff: Vec<&str> = repo.diff.iter().map(|c| c.path.as_str()).collect();
    let mut pinned: Vec<String> = files(&repo).into_keys().collect();
    pinned.sort();
    assert_eq!(diff, pinned);
    let run = repo.diff.iter().find(|c| c.path == "run.sh").unwrap();
    let mode = |side: &Option<strata_types::PlanObject>| side.as_ref().map(|o| o.mode);
    assert_eq!(
        (mode(&run.old), mode(&run.new)),
        (Some(0o100644), Some(0o100755))
    );

    let origin = fx.origin_head(TOOL, "main");
    assert_eq!(repo.target.base.as_str(), origin);
    assert_eq!(repo.target.origin.as_str(), origin);
    assert_eq!(
        repo.target.base_tree.as_str(),
        commit_tree(&fx, TOOL, &origin)
    );
    assert_eq!(repo.message.source, "checkpoints");
    assert!(repo.message.text.as_deref().unwrap().starts_with("test\n"));
    assert_eq!(repo.batches[0].base, fx.base_of(&session, TOOL));
    assert_eq!(repo.rules["publish.branch"], "main");

    assert_eq!(delivered(&fx, TOOL), before);
    assert_eq!(fx.refs(TOOL), refs, "no chain, no anchor");
    assert!(fx.store().publishes().unwrap().is_empty(), "no publish row");
}

#[test]
fn a_run_commits_exactly_the_candidate_with_the_pinned_message() {
    let fx = fx();
    let session = fx.new_session(&[TOOL]);
    change_everything(&fx.ws(&session, TOOL));
    let cp = fx.checkpoint(&session, TOOL);
    let request = group(vec![batch(&session, TOOL, cp.id, &EVERYTHING)]);
    let messages = Messages {
        message: Some("reviewed words".into()),
        message_for: BTreeMap::new(),
    };
    let repo = world::prepare_with(&fx, TOOL, &request, &messages).unwrap();
    let plan = plan(vec![repo], Vec::new());
    let pinned = &plan.repos[0];

    verify(&fx, TOOL, &plan, &[]).unwrap();
    assert!(
        fx.store().publishes().unwrap().is_empty(),
        "a check writes no row"
    );
    let done = publish(&fx, TOOL, &plan, &[]).unwrap();

    assert_eq!(done.push, Some(PushOutcome::Pushed));
    let commit = done.commit.as_str();
    assert_eq!(fx.origin_head(TOOL, "main"), commit);
    assert_eq!(commit_tree(&fx, TOOL, commit), pinned.tree.as_str());
    let main = fx.main(TOOL);
    let parent = fx.sb.git(&main, &["rev-parse", &format!("{commit}^")]);
    assert_eq!(parent, pinned.target.base.as_str());
    let text = fx.sb.git(&main, &["log", "-1", "--format=%B", commit]);
    assert!(text.starts_with("reviewed words\n"), "{text}");
}

/// One change after the review, and the paths that name it.
type Edit = (&'static str, fn(&Path), &'static [&'static str]);

const EDITS: [Edit; 8] = [
    (
        "an edit",
        |ws| fs::write(ws.join("src/index.ts"), "later\n").unwrap(),
        &["src/index.ts"],
    ),
    (
        "a new file in a selected directory",
        |ws| fs::write(ws.join("src/later.ts"), "later\n").unwrap(),
        &["src/later.ts"],
    ),
    (
        "a rename",
        |ws| fs::rename(ws.join("src/new.ts"), ws.join("src/newer.ts")).unwrap(),
        &["src/new.ts", "src/newer.ts"],
    ),
    (
        "a chmod",
        |ws| exec(&ws.join("src/new.ts")),
        &["src/new.ts"],
    ),
    (
        "a deletion",
        |ws| fs::remove_file(ws.join("src/keep.ts")).unwrap(),
        &["src/keep.ts"],
    ),
    (
        "a symlink that points elsewhere",
        |ws| {
            fs::remove_file(ws.join("link")).unwrap();
            symlink("run.sh", ws.join("link")).unwrap();
        },
        &["link"],
    ),
    (
        "a change taken back",
        |ws| fs::write(ws.join("src/index.ts"), "export {}\n").unwrap(),
        &["src/index.ts"],
    ),
    (
        "a file that became a directory",
        |ws| {
            fs::remove_file(ws.join("dir")).unwrap();
            fs::create_dir(ws.join("dir")).unwrap();
            fs::write(ws.join("dir/c"), "c\n").unwrap();
        },
        &["dir", "dir/c"],
    ),
];

#[test]
fn any_change_of_a_selected_path_expires_the_plan() {
    let fx = fx();
    for (what, edit, changed) in EDITS {
        let session = fx.new_session(&[TOOL]);
        let ws = fx.ws(&session, TOOL);
        change_everything(&ws);
        let cp = fx.checkpoint(&session, TOOL);
        let request = group(vec![batch(&session, TOOL, cp.id, &EVERYTHING)]);
        let plan = plan(vec![prepare(&fx, TOOL, &request).unwrap()], Vec::new());
        let before = delivered(&fx, TOOL);

        edit(&ws);
        // A checkpoint of the new content makes the plan no truer.
        fx.checkpoint(&session, TOOL);

        let e = publish(&fx, TOOL, &plan, &[]).unwrap_err();
        expired(&e, "source_changed");
        assert_eq!(paths(&e), changed, "{what}");
        assert_eq!(detail_str(&e, "session"), Some(session.as_str()));
        assert_eq!(delivered(&fx, TOOL), before, "{what}: nothing was written");
    }
    // Each refused run closed its row, with what had moved.
    for row in fx.store().publishes().unwrap() {
        let outcome = row.outcome.expect("an outcome");
        assert_eq!(outcome["stopped"], "Drift");
        assert_eq!(outcome["refused"]["why"], "source_changed");
        assert_eq!(outcome["plan"], plan_id().as_str());
        assert!(outcome.get("deps").is_none());
    }
}

#[test]
fn checked_plans_pin_seed_configuration_but_commit_only_the_reviewed_tree() {
    let mut fx = fx();
    let main = fx.main(TOOL);
    fx.cfg_mut(TOOL).seed_files = Some(rps(&[".DS_Store"]));
    fx.cfg_mut(TOOL).checks = vec!["grep -qx current .DS_Store".into()];
    fs::write(main.join(".DS_Store"), "original\n").unwrap();
    let (session, request) = edited(&fx, TOOL, "src/index.ts", b"changed\n");
    let plan = plan(vec![prepare(&fx, TOOL, &request).unwrap()], vec![]);
    assert_eq!(
        plan.repos[0].rules["seed_files"],
        serde_json::json!([".DS_Store"])
    );
    assert!(!serde_json::to_string(&plan).unwrap().contains("original"));

    fx.cfg_mut(TOOL).seed_files = Some(vec![]);
    let e = verify(&fx, TOOL, &plan, &[]).unwrap_err();
    expired(&e, "config_changed");
    assert_eq!(e.detail.unwrap()["fields"][0]["key"], "seed_files");
    fx.cfg_mut(TOOL).seed_files = Some(rps(&[".DS_Store"]));
    fs::write(main.join(".DS_Store"), "current\n").unwrap();
    fs::write(fx.ws(&session, TOOL).join(".DS_Store"), "session\n").unwrap();
    verify(&fx, TOOL, &plan, &[]).unwrap();
    let done = publish(&fx, TOOL, &plan, &[]).unwrap();
    assert_eq!(done.checks_ran, 1);
    assert_eq!(
        commit_tree(&fx, TOOL, done.commit.as_str()),
        plan.repos[0].tree.as_str()
    );
    assert!(
        fx.sb
            .git(&main, &["ls-tree", done.commit.as_str(), ".DS_Store"])
            .is_empty()
    );
}

#[test]
fn a_candidate_that_stops_ignoring_a_seed_is_refused_before_checks() {
    let mut fx = fx();
    fx.cfg_mut(TOOL).seed_files = Some(rps(&[".DS_Store"]));
    fx.cfg_mut(TOOL).checks = vec!["false".into()];
    fs::write(fx.main(TOOL).join(".DS_Store"), "local\n").unwrap();
    let (_, request) = edited(&fx, TOOL, ".gitignore", b"node_modules/\n.cache/\n");
    let plan = plan(vec![prepare(&fx, TOOL, &request).unwrap()], vec![]);
    let before = delivered(&fx, TOOL);
    let error = publish(&fx, TOOL, &plan, &[]).unwrap_err();
    assert_eq!(error.code, Code::InvalidInput);
    assert_eq!(reason(&error), Some("not_ignored"));
    assert_eq!(delivered(&fx, TOOL), before);
}

#[test]
fn a_plan_without_the_seed_rule_keeps_its_original_unseeded_checks() {
    let mut fx = fx();
    fx.cfg_mut(TOOL).seed_files = Some(rps(&[".DS_Store"]));
    fx.cfg_mut(TOOL).checks = vec!["test ! -e .DS_Store".into()];
    fs::write(fx.main(TOOL).join(".DS_Store"), "local\n").unwrap();
    let (_, request) = edited(&fx, TOOL, "src/index.ts", b"changed\n");
    let mut part = prepare(&fx, TOOL, &request).unwrap();
    part.rules.remove("seed_files");
    let plan = plan(vec![part], vec![]);
    verify(&fx, TOOL, &plan, &[]).unwrap();
    assert_eq!(publish(&fx, TOOL, &plan, &[]).unwrap().checks_ran, 1);
}

#[test]
fn the_same_content_told_another_way_is_no_change() {
    let fx = fx();
    let session = fx.new_session(&[TOOL]);
    let ws = fx.ws(&session, TOOL);
    change_everything(&ws);
    let cp = fx.checkpoint(&session, TOOL);
    let request = group(vec![batch(&session, TOOL, cp.id, &EVERYTHING)]);
    let plan = plan(vec![prepare(&fx, TOOL, &request).unwrap()], Vec::new());

    // Written again with the same bytes, and a mode git does not record.
    let index = ws.join("src/index.ts");
    let bytes = fs::read(&index).unwrap();
    fs::remove_file(&index).unwrap();
    fs::write(&index, bytes).unwrap();
    fs::set_permissions(&index, Permissions::from_mode(0o600)).unwrap();
    // Work outside the selection goes on, and is checkpointed with the rest.
    fx.edit(&session, TOOL, &[("elsewhere", b"later\n")]);
    let newer = fx.checkpoint(&session, TOOL);
    assert!(newer.id > cp.id);

    verify(&fx, TOOL, &plan, &[]).unwrap();
    let done = publish(&fx, TOOL, &plan, &[]).unwrap();
    let tree = commit_tree(&fx, TOOL, done.commit.as_str());
    assert_eq!(tree, plan.repos[0].tree.as_str());
}

#[test]
fn a_target_that_moved_refuses_the_run_as_head_moved() {
    let fx = fx();
    let (_, request) = edited(&fx, TOOL, "src/index.ts", b"mine\n");
    let plan = plan(vec![prepare(&fx, TOOL, &request).unwrap()], Vec::new());
    let head = fx.land_on_origin(TOOL, "main", &[("theirs", b"theirs\n")], "theirs");
    let before = delivered(&fx, TOOL);

    for e in [
        verify(&fx, TOOL, &plan, &[]).unwrap_err(),
        publish(&fx, TOOL, &plan, &[]).unwrap_err(),
    ] {
        assert_eq!(e.code, Code::HeadMoved, "{e:?}");
        assert_eq!(reason(&e), Some("plan_target_moved"));
        assert_eq!(detail_str(&e, "now"), Some(head.as_str()));
        let planned = plan.repos[0].target.base.as_str();
        assert_eq!(detail_str(&e, "planned"), Some(planned));
        assert_eq!(detail_str(&e, "branch"), Some("main"));
    }
    assert_eq!(delivered(&fx, TOOL), before);
    let row = fx.store().publishes().unwrap().pop().unwrap();
    assert_eq!(
        row.outcome.unwrap()["refused"]["reason"],
        "plan_target_moved"
    );

    // A new plan of the same request stands on the new target.
    let again = prepare(&fx, TOOL, &request).unwrap();
    assert_eq!(again.target.base.as_str(), head);
}

#[test]
fn an_unpushed_publish_of_another_session_moves_the_target_too() {
    let mut fx = fx();
    fx.cfg_mut(TOOL).publish.push = false;
    let (_, mine) = edited(&fx, TOOL, "src/index.ts", b"mine\n");
    let (_, theirs) = edited(&fx, TOOL, "src/keep.ts", b"theirs\n");
    let [mine, theirs] = [&mine, &theirs].map(|request| {
        let repo = prepare(&fx, TOOL, request).unwrap();
        plan(vec![repo], Vec::new())
    });
    let theirs = PublishPlan {
        id: PlanId::try_from("plan-bbbbbbbb".to_owned()).unwrap(),
        ..theirs
    };

    let first = publish(&fx, TOOL, &theirs, &[]).unwrap();
    assert_eq!(first.push, None);
    let e = publish(&fx, TOOL, &mine, &[]).unwrap_err();
    assert_eq!(e.code, Code::HeadMoved, "{e:?}");
    assert_eq!(detail_str(&e, "now"), Some(first.commit.as_str()));
}

#[test]
fn a_changed_setting_expires_the_plan() {
    let mut fx = fx();
    let (_, request) = edited(&fx, TOOL, "src/index.ts", b"mine\n");
    let plan = plan(vec![prepare(&fx, TOOL, &request).unwrap()], Vec::new());
    let before = delivered(&fx, TOOL);

    // Pushed to another place: the url counts, a credential in it does not.
    let main = fx.main(TOOL);
    let url = fx.sb.git(&main, &["remote", "get-url", "origin"]);
    fx.sb.git(
        &main,
        &["remote", "set-url", "--push", "origin", "/elsewhere.git"],
    );
    fx.cfg_mut(TOOL).checks = vec!["true".into()];
    fx.cfg_mut(TOOL).publish.push = true;
    for e in [
        verify(&fx, TOOL, &plan, &[]).unwrap_err(),
        publish(&fx, TOOL, &plan, &[]).unwrap_err(),
    ] {
        expired(&e, "config_changed");
        let fields = &e.detail.as_ref().unwrap()["fields"];
        assert_eq!(fields[0]["key"], "checks");
        assert_eq!(fields[0]["planned"], serde_json::json!([]));
        assert_eq!(fields[0]["now"], serde_json::json!(["true"]));
        assert_eq!(fields[1]["key"], "push_url");
    }
    assert_eq!(delivered(&fx, TOOL), before);

    fx.sb
        .git(&main, &["remote", "set-url", "--push", "origin", &url]);
    fx.cfg_mut(TOOL).checks.clear();
    verify(&fx, TOOL, &plan, &[]).expect("the settings are the reviewed ones again");
}

#[test]
fn a_plan_is_no_confirmation() {
    let mut fx = fx();
    fx.cfg_mut(TOOL).publish.confirm = true;
    let (_, request) = edited(&fx, TOOL, "src/index.ts", b"mine\n");
    let plan = plan(vec![prepare(&fx, TOOL, &request).unwrap()], Vec::new());
    let before = delivered(&fx, TOOL);

    let e = publish(&fx, TOOL, &plan, &[]).unwrap_err();
    assert_eq!((e.code, reason(&e)), (Code::NotConfirmed, Some("missing")));
    assert_eq!(delivered(&fx, TOOL), before);

    let action = Action::PushDeploy {
        repo: repo_name(TOOL),
        branch: "main".into(),
        url: fx.git_of(TOOL).push_url("origin").unwrap(),
    };
    let token = ConfirmToken {
        action,
        issued: Instant::now(),
        nonce: 7,
    };
    let done = world::publish_confirmed(&fx, TOOL, &plan, &[], Some(token)).unwrap();
    assert_eq!(done.push, Some(PushOutcome::Pushed));
}

#[test]
fn a_candidate_that_comes_out_different_is_not_committed() {
    let fx = fx();
    let (_, request) = edited(&fx, TOOL, "src/index.ts", b"mine\n");
    let (_, other) = edited(&fx, TOOL, "src/index.ts", b"other\n");
    let mut repo = prepare(&fx, TOOL, &request).unwrap();
    let staged = std::mem::replace(&mut repo.tree, prepare(&fx, TOOL, &other).unwrap().tree);
    let plan = plan(vec![repo], Vec::new());
    let before = delivered(&fx, TOOL);

    let e = publish(&fx, TOOL, &plan, &[]).unwrap_err();
    expired(&e, "candidate_mismatch");
    assert_eq!(detail_str(&e, "now"), Some(staged.as_str()));
    assert_eq!(
        delivered(&fx, TOOL),
        before,
        "no commit, and the layout is gone"
    );
}

#[test]
fn a_plan_runs_out() {
    let fx = fx();
    let (_, request) = edited(&fx, TOOL, "src/index.ts", b"mine\n");
    let mut plan = plan(vec![prepare(&fx, TOOL, &request).unwrap()], Vec::new());
    plan.created -= Duration::from_secs(3600);
    plan.expires = SystemTime::now() - Duration::from_secs(1);
    expired(&verify(&fx, TOOL, &plan, &[]).unwrap_err(), "ttl");
    let e = publish(&fx, TOOL, &plan, &[]).unwrap_err();
    expired(&e, "ttl");
    assert!(detail_str(&e, "expires").unwrap().ends_with('Z'));
}

#[test]
fn a_session_that_is_gone_expires_the_plan() {
    let fx = fx();
    let (gone, request) = edited(&fx, TOOL, "src/index.ts", b"mine\n");
    let plan = plan(vec![prepare(&fx, TOOL, &request).unwrap()], Vec::new());
    world::remove(&fx, &gone);
    let e = verify(&fx, TOOL, &plan, &[]).unwrap_err();
    expired(&e, "session_removed");
    assert_eq!(detail_str(&e, "session"), Some(gone.as_str()));
}

#[test]
fn new_content_under_a_landed_selector_expires_the_plan() {
    let fx = fx();
    let (session, request) = edited(&fx, TOOL, "src/index.ts", b"mine\n");
    let repo = prepare(&fx, TOOL, &request).unwrap();
    let cp = request.batches[0].checkpoint;
    let held = strata_publish::strict::files(
        &fx.store().checkpoint(&session, cp).unwrap(),
        &request.batches[0].paths,
    );
    let landed = |path: &str, files| PlanLanded {
        repo: repo_name(TOOL),
        session: session.clone(),
        checkpoint: cp,
        path: rp(path),
        files,
        publish: 1,
        commit: repo.target.base.clone(),
        push: serde_json::Value::Null,
    };
    // One selector whose content is in the base, one the workspace still shows
    // against its base: neither is new.
    let only_landed = [landed("dir", Vec::new()), landed("src", held)];
    let landed_only = plan(Vec::new(), only_landed.to_vec());
    verify(&fx, TOOL, &landed_only, &[]).unwrap();
    let both = plan(vec![repo.clone()], vec![landed("dir", Vec::new())]);
    verify(&fx, TOOL, &both, &[]).unwrap();

    // An edit that is taken back where it was made is a change as well.
    fx.edit(&session, TOOL, &[("src/index.ts", b"export {}\n")]);
    let e = verify(&fx, TOOL, &landed_only, &[]).unwrap_err();
    assert_eq!(
        (why(&e), paths(&e)),
        ("source_changed", vec!["src/index.ts".to_owned()])
    );
    fx.edit(&session, TOOL, &[("src/index.ts", b"mine\n")]);

    fx.edit(&session, TOOL, &[("dir/new", b"new\n")]);
    for plan in [&landed_only, &both] {
        let e = verify(&fx, TOOL, plan, &[]).unwrap_err();
        expired(&e, "source_changed");
        assert_eq!(paths(&e), ["dir/new"]);
    }
    let e = publish(&fx, TOOL, &both, &[]).unwrap_err();
    assert_eq!(paths(&e), ["dir/new"]);
    let fix = detail_str(&e, "fix").unwrap();
    assert_eq!(
        fix,
        format!(
            "git-strata publish --prepare --from '{session}:tool:src/index.ts' --from '{session}:tool:dir'"
        )
    );
}

#[test]
fn an_inspection_names_all_that_moved_and_asks_nobody() {
    let mut fx = fx();
    let (session, request) = edited(&fx, TOOL, "src/index.ts", b"mine\n");
    let plan = plan(vec![prepare(&fx, TOOL, &request).unwrap()], Vec::new());
    assert!(inspect(&fx, TOOL, &plan, &[]).is_empty());

    // Origin moves. Nothing here knows it before a run fetches.
    let main = fx.main(TOOL);
    fx.sb.commit(&main, &[("theirs", b"theirs\n")], "theirs");
    fx.sb.git(&main, &["push", "-q", "origin", "main"]);
    assert!(inspect(&fx, TOOL, &plan, &[]).is_empty());
    verify(&fx, TOOL, &plan, &[]).unwrap_err();

    fx.edit(&session, TOOL, &[("src/index.ts", b"later\n")]);
    fx.cfg_mut(TOOL).checks = vec!["true".into()];
    let before = (delivered(&fx, TOOL), fx.refs(TOOL));
    let found = inspect(&fx, TOOL, &plan, &[]);
    let found: Vec<&str> = found
        .iter()
        .map(|e| match why(e) {
            "" => support::reason(e).unwrap(),
            why => why,
        })
        .collect();
    let all = ["source_changed", "config_changed", "plan_target_moved"];
    assert_eq!(found, all);
    assert_eq!((delivered(&fx, TOOL), fx.refs(TOOL)), before);
    assert!(fx.store().publishes().unwrap().is_empty());

    let mut late = plan;
    late.expires = late.created;
    let found = inspect(&fx, TOOL, &late, &[]);
    assert_eq!(found.iter().map(why).collect::<Vec<_>>(), ["ttl"]);
}

#[test]
fn a_write_while_the_plan_is_made_is_busy_and_records_nothing() {
    let fx = fx();
    let (session, request) = edited(&fx, TOOL, "src/index.ts", b"mine\n");
    fx.edit(
        &session,
        TOOL,
        &[("src/index.ts", b"since the checkpoint\n")],
    );
    let before = delivered(&fx, TOOL);
    let e = prepare(&fx, TOOL, &request).unwrap_err();
    assert_eq!(
        (e.code, reason(&e)),
        (Code::Busy, Some("workspace_changing"))
    );
    assert_eq!(paths(&e), ["src/index.ts"]);
    assert_eq!(delivered(&fx, TOOL), before);
}

#[test]
fn what_cannot_be_merged_is_no_plan() {
    let fx = fx();
    let (_, request) = edited(&fx, TOOL, "src/index.ts", b"mine\n");
    fx.land_on_origin(TOOL, "main", &[("src/index.ts", b"theirs\n")], "theirs");
    let before = delivered(&fx, TOOL);
    let e = prepare(&fx, TOOL, &request).unwrap_err();
    assert_eq!(e.code, Code::Conflict, "{e:?}");
    assert_eq!(delivered(&fx, TOOL), before);
    assert!(fx.store().publishes().unwrap().is_empty());
}
