//! `git-strata doctor` over what is under way: publishes, moves that wait for
//! one, dependency proposals, and the chain of commits that origin does not
//! have yet. `doctor_work.rs` has the workspaces.

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::SystemTime;

use serde_json::{Value, json};
use strata_client::Kind;
use strata_daemon::startup::Core;
use strata_publish::seams::{FailPoint, fail_once};
use strata_store::{DepsAutoState, NewProposal, PublishPhase, RefChange, RefOp, RefOutcome};
use strata_types::{CommitOid, SessionId, serde_rfc3339};
use support::doctor::*;
use support::git;
use support::live::{Live, write};

#[test]
fn push_warns_about_checkout_commits_even_when_the_chain_is_already_pushed() {
    let lv = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    lv.serve(|_| {
        let s = lv.new_session("T-local", "tool");
        let main = lv.main("tool");
        let run = |args: &[&str]| git(&main, lv.home.path(), args);
        let push = || lv.run(&["push", "tool"]);
        assert_eq!(push().err_code(), "NoCommit", "no chain yet");
        run(&["commit", "-q", "--allow-empty", "-m", "private 0"]);
        let mut local = vec![run(&["rev-parse", "HEAD"])];
        let absent = push();
        assert_eq!(absent.err_code(), "NoCommit");
        assert_ne!(absent.code, 0);
        assert_eq!(absent.env()["data"]["warnings"][0]["shas"], json!(local));
        write(&lv.ws(&s, "tool"), "a.txt", b"two\n");
        lv.run(&["publish", "--from", &format!("{s}:a.txt")]).ok();
        let top = published(&lv);
        for i in 1..7 {
            run(&[
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                &format!("private {i}"),
            ]);
            local.push(run(&["rev-parse", "HEAD"]));
        }
        let check_warning = |w: &Value| {
            assert_eq!(w["branch"], "main");
            assert_eq!(w["count"], 7);
            assert_eq!(
                w["shas"],
                json!(local.iter().rev().take(5).collect::<Vec<_>>())
            );
            assert!(
                w["message"]
                    .as_str()
                    .unwrap()
                    .contains("only the publish chain")
            );
            assert!(w["message"].as_str().unwrap().contains(&local[6][..12]));
            assert!(!w.to_string().contains("private"));
        };
        let sent = push().ok();
        assert_eq!(sent["kind"], "Pushed");
        assert_eq!(sent["commit"], top);
        assert_eq!(sent["warnings"][0]["kind"], "CheckoutCommits");
        check_warning(&sent["warnings"][0]);
        let again = push();
        assert_eq!(again.code, 0, "{again:?}");
        let noop = again.ok();
        assert_eq!(noop["status"], "noop");
        assert_eq!(noop["commit"], top);
        assert!(noop.get("auto_close").is_none());
        check_warning(&noop["warnings"][0]);
        assert_eq!(run(&["rev-parse", "HEAD"]), local[6]);
        assert_eq!(run(&["rev-parse", "refs/strata/remotes/origin/main"]), top);
        assert_eq!(published(&lv), top);
        let doctor = lv.run(&["doctor", "--json"]).ok();
        let id = "repo:tool/checkout_commits";
        assert_check(&doctor, id, "warn", "outside_publish_chain");
        assert_no_command(&doctor, id);
        check_warning(&check(&doctor, id)["evidence"]);
        assert_check(&doctor, "repo:tool/chain", "pass", "ok");

        // Only the capped doctor count is simulated. The checkout, chain
        // and five sampled IDs still come from this fixture's real Git.
        let bin = lv.sb.join("count-cap");
        write(
            &bin,
            "git",
            br#"#!/bin/sh
PATH="${PATH#*:}"
case " $* " in
  *" rev-list --count --max-count=1001 "*) echo 1001 ;;
  *) exec git "$@" ;;
esac
"#,
        );
        fs::set_permissions(bin.join("git"), fs::Permissions::from_mode(0o755)).unwrap();
        let mut cmd = lv.home.cmd(&["doctor", "--repo", "tool", "--json"]);
        cmd.env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
        );
        let capped = support::Run::from(cmd.output().unwrap()).ok();
        let evidence = &check(&capped, id)["evidence"];
        assert_eq!(evidence["count"], 1001);
        assert_eq!(evidence["count_is_lower_bound"], true);
        assert!(
            evidence["message"]
                .as_str()
                .unwrap()
                .contains("at least 1001")
        );
        assert_eq!(evidence["shas"], noop["warnings"][0]["shas"]);

        // The optional checkout query can fail after the daemon answered.
        let mut cmd = lv.home.cmd(&["push", "tool"]);
        cmd.env("PATH", lv.sb.join("no-git"));
        let unobserved = support::Run::from(cmd.output().unwrap()).ok();
        assert_eq!(unobserved["status"], "noop");
        assert_eq!(unobserved["commit"], top);
        assert!(unobserved.get("warnings").is_none());

        run(&["switch", "-q", "-c", "included", &top]);
        assert!(push().ok()["warnings"].as_array().is_none_or(Vec::is_empty));
        assert!(find(&lv.run(&["doctor", "--json"]).ok(), id).is_none());
        run(&["switch", "-q", "--detach", &local[6]]);
        assert!(push().ok()["warnings"].as_array().is_none_or(Vec::is_empty));
    });
}

#[test]
fn open_publishes_proposals_and_fetches_are_listed_one_by_one() {
    let lv = Live::with_deps(&["tool"], &[("a.txt", b"one\n")], &["tool"]);
    add_to_config(&lv, "\n[repo.tool.sync]\ndeps = \"confirm\"\n");
    lv.serve(|core| {
        let s = lv.new_session("T-1", "tool");
        let ws = lv.ws(&s, "tool");
        write(&ws, "a.txt", b"two\n");
        lv.run_in(&ws, &["checkpoint", "-m", "work"]).ok();
        // They stopped before they wrote a commit. A start of the daemon makes
        // the first like the second, which the next publish settles.
        let running = format!("publish:{}/finished", open_publish(core, &s));
        let unknown = unknown_publish(core, &s, None);
        let d = lv.run(&["doctor"]).ok();
        assert_eq!(find(&d, &unknown), None, "it is no finding");
        // Nor is the daemon's warning about it.
        let warned = lv.run(&["daemon", "status"]).ok()["alerts"].to_string();
        assert!(warned.contains("UnknownPublish"), "{warned}");
        let d = lv.run(&["doctor", "--json"]).ok();
        assert_check(&d, "daemon/warnings", "pass", "ok");
        assert_check(&d, &running, "fail", "publish_interrupted");
        assert_step(&d, &running, "human", RESTART);
        assert_check(&d, &unknown, "pass", "not_landed");
        for id in [&running, &unknown] {
            let evidence = &check(&d, id)["evidence"];
            assert_eq!(evidence["sessions"], json!([s.as_str()]));
            assert_eq!(evidence["commit"], Value::Null);
        }

        // A fetch error quotes the remote's URL.
        let error = "fatal: unable to access 'https://me:ghp_secret@git.example.com/o/r.git/'\nhint: secret";
        core.store
            .record_fetch(&rn("tool"), false, Some(error), SystemTime::now())
            .unwrap();
        let r = lv.run(&["doctor", "--repo", "tool"]);
        let d = r.ok();
        assert_check(&d, "repo:tool/fetch", "warn", "fetch_failed");
        assert_eq!(
            check(&d, "repo:tool/fetch")["evidence"]["error"],
            "fatal: unable to access 'https://git.example.com/***'"
        );
        assert!(!r.stdout.contains("secret"), "{}", r.stdout);
        // The step shows git's own answer; this origin works.
        let run = run_step(&lv.home, check(&d, "repo:tool/fetch"));
        assert_eq!(run.code, 0, "{run:?}");

        // Main's new dependencies wait for a human.
        let decided = format!("proposal:{}/decided", propose_main(&lv, core));
        let d = lv.run(&["doctor"]).ok();
        assert_check(&d, &decided, "warn", "awaiting_approval");
        human_step(&lv.home, &d, &decided);
    });
}

/// A fork `ticket` of the session `of`, from a snapshot taken now.
fn fork_of(lv: &Live, of: &str, ticket: &str) {
    let made = lv.run(&["snapshot", "create", "--session", of]).ok();
    let snapshot = made["snapshot"]["id"].as_str().unwrap();
    lv.run(&["fork", "--snapshot", snapshot, "--ticket", ticket])
        .ok();
}

/// `note` of a step that moves `parent`, while forks can be merged into it.
fn forks_first(note: &Value, parent: &SessionId) -> String {
    let note = note.as_str().expect("a note");
    format!(
        "{note}. Before that, merge the forks you want to keep of {parent}: none can be merged into a session that has moved"
    )
}

/// No fork can be merged into a session that has left the commit they share. A
/// session whose base main went past has to move, and an approval moves those
/// that are behind: doctor has the human merge first.
#[test]
fn a_step_that_moves_a_session_has_its_forks_merged_first() {
    let lv = Live::with_deps(&["tool"], &[("a.txt", b"one\n")], &["tool"]);
    add_to_config(&lv, "\n[repo.tool.sync]\ndeps = \"confirm\"\n");
    lv.serve(|core| {
        let note = |id: &str| {
            let d = lv.run(&["doctor", "--json"]).ok();
            check(&d, id)["next"]["note"].clone()
        };
        let session = |ticket: &str| lv.new_session(ticket, "tool");
        let behind = session("T-1");
        fork_of(&lv, "T-1", "try-1");
        let other = session("T-2");
        write(&lv.ws(&other, "tool"), "a.txt", b"published\n");
        lv.run(&["publish", "--from", &format!("{other}:a.txt")])
            .ok();
        // This one stands on that commit, which main goes past without it. An
        // approval passes over it.
        let on_chain = session("T-3");
        fork_of(&lv, "T-3", "try-3");
        advance_main(&lv, core, "tool", "b.txt", b"main\n");
        let on_main = session("T-4");
        let proposal = propose_main(&lv, core);
        // This one has the newest main already, and an approval only gives it
        // the dependencies.
        lv.run(&["sync", "--session", "T-4", "--repo", "tool"]).ok();
        fork_of(&lv, "T-4", "try-4");
        let p = strata_deps::get_proposal(&core.store, proposal).unwrap();
        let ws = core.store.session(&on_main).unwrap().unwrap();
        let ws = &ws.manifest.repos[&rn("tool")];
        assert_eq!(
            (p.head.as_ref(), p.to == ws.base.deps),
            (Some(&ws.head), false)
        );

        let sync = format!("workspace:{on_chain}/tool/sync");
        let decided = format!("proposal:{proposal}/decided");
        let held = [note(&sync), note(&decided)];
        // One fork goes, and of the other the parent: nobody moves that any more.
        lv.run(&["rm", "--session", "try-3"]).ok();
        lv.run(&["rm", "--session", "T-1"]).ok();
        let free = [note(&sync), note(&decided)];
        assert_eq!(held[0], forks_first(&free[0], &on_chain));
        assert_eq!(held[1], forks_first(&free[1], &behind));
    });
}

/// A publish that stopped once its commit was on the chain: its id and commit.
fn cut_off(lv: &Live, core: &Core, s: &SessionId, rel: &str) -> (u64, String) {
    write(&lv.ws(s, "tool"), rel, b"two\n");
    fail_once(&core.gits[&rn("tool")], FailPoint::BeforePush);
    let publish = lv.run(&["publish", "--from", &format!("{s}:{rel}")]);
    assert_eq!(publish.err_code(), "Unknown", "{publish:?}");
    let row = core.store.publishes().unwrap().pop().unwrap();
    assert_eq!(row.phase, PublishPhase::Unknown);
    (row.group.id, published(lv))
}

/// Origin having its commit, or a copy, closes a publish of unknown outcome.
/// The step is a push where that brings it there, and no command elsewhere.
#[test]
fn a_publish_of_unknown_outcome_is_pushed_where_that_closes_it() {
    let lv = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    lv.serve(|core| {
        let look = || lv.run(&["doctor", "--json"]).ok();
        let s = lv.new_session("T-1", "tool");
        let cut_off = |rel: &str| {
            let (id, commit) = cut_off(&lv, core, &s, rel);
            (id, format!("publish:{id}/finished"), commit)
        };
        let landed = |id: u64| {
            let row = core.store.publish_record(id).unwrap().unwrap();
            let outcome = row.outcome.unwrap();
            assert_eq!(row.phase, PublishPhase::Done, "{outcome:#}");
            assert_eq!(outcome["push"]["kind"], "Pushed", "{outcome:#}");
        };
        let (id, publish, commit) = cut_off("a.txt");
        let d = look();
        assert_check(&d, &publish, "fail", "publish_unknown");
        assert_eq!(check(&d, &publish)["evidence"]["commit"], commit);
        assert_step(&d, &publish, "human", "git-strata push tool");
        run_step(&lv.home, check(&d, &publish)).ok();
        assert_eq!(find(&look(), &publish), None, "it is closed");
        landed(id);

        // A push sends the chain of the configured branch, which may be
        // another one by now.
        let (id, publish, commit) = cut_off("b.txt");
        let file = lv.home.config_dir().join("config.toml");
        let config = fs::read_to_string(&file).unwrap();
        let other = config.replace("\nbranch = \"main\"", "\nbranch = \"release\"");
        assert_ne!(other, config);
        fs::write(&file, other).unwrap();
        let d = look();
        assert_check(&d, &publish, "fail", "publish_unknown");
        assert_no_command(&d, &publish);
        let evidence = &check(&d, &publish)["evidence"];
        assert_eq!(evidence["branch"], "main");
        assert_eq!(evidence["commit"], commit);
        fs::write(&file, config).unwrap();
        assert_step(&look(), &publish, "human", "git-strata push tool");

        // Origin moved on: a push replays the commit, and the copy that gets
        // there is another commit.
        let pull = ["pull", "-q", "--ff-only", "origin", "main"];
        git(&lv.main("tool"), lv.home.path(), &pull);
        advance_main(&lv, core, "tool", "c.txt", b"main\n");
        let d = look();
        assert_check(&d, "repo:tool/chain", "fail", "chain_diverged");
        assert_check(&d, &publish, "fail", "publish_unknown");
        assert_step(&d, &publish, "human", "git-strata push tool");
        run_step(&lv.home, check(&d, &publish)).ok();
        assert_ne!(published(&lv), commit);
        let d = look();
        assert_check(&d, "repo:tool/chain", "pass", "ok");
        assert_eq!(find(&d, &publish), None, "it is closed");
        landed(id);

        // Someone pushed the commit by hand, and strata fetched that since.
        let (id, publish, commit) = cut_off("d.txt");
        let push = ["push", "-q", "origin", &format!("{commit}:main")];
        git(&lv.main("tool"), lv.home.path(), &push);
        core.gits[&rn("tool")].fetch("origin", "main").unwrap();
        assert_check(&look(), &publish, "pass", "landed");
        write(&lv.ws(&s, "tool"), "e.txt", b"next\n");
        lv.run(&["publish", "--from", &format!("{s}:e.txt")]).ok();
        assert_eq!(find(&look(), &publish), None, "it is closed");
        landed(id);
    });
}

/// Of a publish without a commit nothing was sent, so the next one settles it,
/// unless a history that is cut off, or what the first left behind, is in the
/// way.
#[test]
fn a_publish_that_sent_nothing_is_a_finding_only_where_it_stays_open() {
    let lv = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    let look = || lv.run(&["doctor", "--json"]).ok();
    let check_of = |id: u64| format!("publish:{id}/finished");
    let (s, publish) = lv.serve(|core| {
        let s = lv.new_session("T-1", "tool");
        let ws = lv.ws(&s, "tool");
        write(&ws, "a.txt", b"two\n");
        lv.run_in(&ws, &["checkpoint", "-m", "work"]).ok();
        let publish = check_of(open_publish(core, &s));
        (s, publish)
    });
    await_unlocked(&lv.home);
    assert_step(&look(), &publish, "human", "git-strata daemon start");

    let next = || lv.run(&["publish", "--from", &format!("{s}:a.txt")]);
    let settles = |publish: &str| {
        assert_check(&look(), publish, "pass", "not_landed");
        next().ok();
        assert_eq!(find(&look(), publish), None, "it is closed");
    };
    let stays = |publish: &str, status: &str, how: &str| {
        let d = look();
        assert_check(&d, publish, status, "publish_unknown");
        assert_no_command(&d, publish);
        let check = check(&d, publish).clone();
        let note = check["next"]["note"].as_str().unwrap();
        assert!(note.contains(how), "{note}");
        let refused = next();
        assert_eq!(refused.err_code(), "Busy", "{refused:?}");
        let reason = &refused.env()["error"]["detail"]["reason"];
        assert_eq!(reason, "publish_unknown", "{refused:?}");
        check["evidence"].clone()
    };
    lv.serve(|core| {
        let main = lv.main("tool");
        let head = git(&main, lv.home.path(), &["rev-parse", "HEAD"]);
        let shallow = main.join(".git/shallow");
        fs::write(&shallow, format!("{head}\n")).unwrap();
        stays(&publish, "fail", "--unshallow");
        fs::remove_file(&shallow).unwrap();

        // Nobody can look for a commit while the checkout is away.
        let away = lv.sb.join("away");
        fs::rename(&main, &away).unwrap();
        assert_blocked(&look(), &publish, "repo:tool/checkout");
        fs::rename(&away, &main).unwrap();
        settles(&publish);

        let ws = lv.ws(&s, "tool");
        write(&ws, "a.txt", b"three\n");
        let id = open_publish(core, &s);
        let failed = json!({ "repo": "tool", "commit": null, "error": { "code": "Unknown" } });
        let (from, to) = (PublishPhase::Running, PublishPhase::Unknown);
        let (failed, at) = (Some(&failed), SystemTime::now());
        let set = core.store.set_publish_phase(id, from, to, failed, at);
        assert!(set.unwrap());
        let name = format!(".strata-publish-tool-{id}");
        let staging = ws.with_file_name(&name);
        fs::create_dir(&staging).unwrap();
        let evidence = stays(&check_of(id), "fail", "staging directory");
        assert!(evidence["staging"].as_str().unwrap().ends_with(&name));
        // Nobody can tell whether it is there.
        let session = ws.parent().unwrap();
        let mode = fs::metadata(session).unwrap().permissions();
        fs::set_permissions(session, fs::Permissions::from_mode(0)).unwrap();
        let d = look();
        fs::set_permissions(session, mode).unwrap();
        assert_check(&d, &check_of(id), "fail", "unreadable");
        assert_no_command(&d, &check_of(id));
        fs::remove_dir(&staging).unwrap();
        settles(&check_of(id));

        // The next publish reads the branch this one was for, which origin has
        // not any more. The human took its commit off the chain.
        write(&ws, "a.txt", b"four\n");
        let id = open_publish(core, &s);
        let dropped = ["commit-tree", "-m", "dropped", "HEAD^{tree}"];
        let dropped = git(&main, lv.home.path(), &dropped);
        let wrote = RefChange {
            ref_name: "refs/strata/publish/old".into(),
            ..chained(id, &dropped)
        };
        core.store.record_ref_change(&wrote).unwrap();
        let set = core.store.set_publish_phase(id, from, to, None, at);
        assert!(set.unwrap());
        let evidence = stays(&check_of(id), "warn", "still has evidence.branch");
        assert_eq!(evidence["branch"], "old");
        assert_eq!(evidence["commit"], dropped);
        let push = ["push", "-q", "origin", "HEAD:refs/heads/old"];
        git(&main, lv.home.path(), &push);
        next().ok();
        assert_eq!(find(&look(), &check_of(id)), None, "it is closed");
    });
}

/// The record a publish makes of the commit it put on the chain of `main`.
fn chained(publish: u64, commit: &str) -> RefChange {
    RefChange {
        at: SystemTime::now(),
        repo: rn("tool"),
        op: RefOp::UpdateRef,
        ref_name: "refs/strata/publish/main".into(),
        old: None,
        new: CommitOid::try_from(commit.to_owned()).unwrap(),
        outcome: RefOutcome::Applied,
        publish: Some(publish),
        confirmed: None,
        detail: None,
    }
}

/// The daemon's next start closes a publish that wrote its commit, if origin
/// has that by then; else the publish would hold its repo up.
#[test]
fn an_interrupted_publish_is_pushed_before_the_daemon_restarts() {
    let lv = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    let look = || lv.run(&["doctor", "--json"]).ok();
    let publish = lv.serve(|core| {
        let s = lv.new_session("T-1", "tool");
        write(&lv.ws(&s, "tool"), "a.txt", b"two\n");
        lv.run(&["publish", "--from", &format!("{s}:a.txt")]).ok();
        let id = open_publish(core, &s);
        let wrote = chained(id, &published(&lv));
        core.store.record_ref_change(&wrote).unwrap();
        let publish = format!("publish:{id}/finished");
        let d = look();
        assert_check(&d, &publish, "fail", "publish_interrupted");
        assert_step(&d, &publish, "human", "git-strata push tool");
        run_step(&lv.home, check(&d, &publish)).ok();
        let d = look();
        assert_check(&d, &publish, "fail", "publish_interrupted");
        assert_step(&d, &publish, "human", RESTART);
        publish
    });
    await_unlocked(&lv.home);
    lv.serve(|_| assert_eq!(find(&look(), &publish), None, "it is closed"));
}

/// Where publishes are pushed, the daemon moves a session onto one only once
/// origin has it. `sync` moves it to main at once, and main has the commit
/// unless `pin_unpushed` is off.
#[test]
fn a_move_that_waits_for_a_push_is_the_sessions_where_sync_makes_it() {
    for pinned in [true, false] {
        let lv = Live::new(&["tool"], &[("a.txt", b"one\n")]);
        let file = lv.home.config_dir().join("config.toml");
        let config = fs::read_to_string(&file).unwrap();
        let config = config.replace("\npush = false", "\npush = true");
        let deps = "\ndeps_dirs = []\n";
        let pin = format!("{deps}pin_unpushed = {pinned}\n");
        fs::write(&file, config.replace(deps, &pin)).unwrap();
        // Origin takes no push.
        let hook = "tool-origin.git/hooks/pre-receive";
        write(&lv.sb, hook, b"#!/bin/sh\nexit 1\n");
        let hook = lv.sb.join(hook);
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        lv.serve(|_| {
            let look = || lv.run(&["doctor", "--json"]).ok();
            let s = lv.new_session("T-1", "tool");
            fork_of(&lv, "T-1", "try-1");
            write(&lv.ws(&s, "tool"), "a.txt", b"two\n");
            let publish = lv.run(&["publish", "--from", &format!("{s}:a.txt")]);
            assert_eq!(publish.err_code(), "PushRefused", "{publish:?}");
            let sync = format!("workspace:{s}/tool/sync");
            // The move ends what the session shares with its fork.
            let note = || check(&look(), &sync)["next"]["note"].clone();
            let held = note();
            lv.run(&["rm", "--session", "try-1"]).ok();
            assert_eq!(held, forks_first(&note(), &s));
            if !pinned {
                let d = look();
                assert_check(&d, &sync, "warn", "waiting_for_push");
                assert_step(&d, &sync, "human", "git-strata push tool");
                fs::remove_file(&hook).unwrap();
                run_step(&lv.home, check(&d, &sync)).ok();
            }
            let d = look();
            assert_check(&d, &sync, "warn", "sync_pending");
            session_step(&lv.home, &d, &sync);
            assert_check(&look(), &sync, "pass", "ok");
        });
    }
}

/// A push that has to replay the chain moves the sessions onto the copies of
/// its commits. `sync` does not: it refuses a base that main has not. So a
/// session in use waits for the daemon, or for a person if the daemon cannot.
#[test]
fn a_session_in_use_follows_a_replay_with_the_daemon() {
    let lv = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    let file = lv.home.config_dir().join("config.toml");
    let config = fs::read_to_string(&file).unwrap();
    let config = config.replace("\nquiet_secs = 0\n", "\nquiet_secs = 600\n");
    fs::write(&file, config).unwrap();
    lv.serve(|core| {
        let look = || lv.run(&["doctor", "--json"]).ok();
        let first = lv.new_session("T-1", "tool");
        write(&lv.ws(&first, "tool"), "a.txt", b"published\n");
        lv.run(&["publish", "--from", &format!("{first}:a.txt")])
            .ok();
        let later = lv.new_session("T-2", "tool");
        advance_main(&lv, core, "tool", "b.txt", b"main\n");
        write(&lv.ws(&later, "tool"), "c.txt", b"just written\n");
        let push = run_step(&lv.home, check(&look(), "repo:tool/chain")).ok();
        assert_eq!(push["replayed"]["to"], published(&lv), "{push:#}");

        let sync = format!("workspace:{later}/tool/sync");
        let d = look();
        assert_check(&d, &sync, "warn", "sync_pending");
        agent_step(&lv.home, &d, &sync);
        let refused = lv.run(&["sync", "--session", later.as_str(), "--repo", "tool"]);
        assert_eq!(refused.err_code(), "Conflict", "{refused:?}");

        let (tool, now) = (rn("tool"), SystemTime::now());
        let rev = core
            .store
            .rebase_pending_of(&later, &tool)
            .unwrap()
            .unwrap()
            .rev;
        let put_off = core
            .store
            .defer_pending(&later, &tool, rev, "conflicts", &json!({}), now);
        assert!(put_off.unwrap());
        let d = look();
        assert_check(&d, &sync, "warn", "sync_pending");
        let approved =
            format!("cd ~ && git-strata sync --session {later} --repo tool --accept-diverged");
        assert_step(&d, &sync, "human", &approved);
        run_step(&lv.home, check(&d, &sync)).ok();
        assert_check(&look(), &sync, "pass", "ok");
    });
}

/// The daemon leaves a session behind main while nobody uses it. Doctor and
/// `daemon status` say so, and `sync` moves it at once.
#[test]
fn a_session_that_nobody_uses_is_behind_until_it_is_synced() {
    let lv = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    lv.serve_daemon(|d| {
        let look = || lv.run(&["doctor", "--json"]).ok();
        let idle = || lv.run(&["daemon", "status"]).ok()["catch_up"]["idle"].clone();
        let s = lv.new_session("T-1", "tool");
        lv.run(&["mark", "done", "--session", s.as_str()]).ok();
        for (rel, more) in [("b.txt", b"b\n"), ("c.txt", b"c\n")] {
            advance_main(&lv, d.core, "tool", rel, more);
        }
        strata_daemon::handlers::catch_up_pass(d, SystemTime::now());

        assert_eq!(idle(), json!([{ "session": s, "repos": ["tool"] }]));
        let sync = format!("workspace:{s}/tool/sync");
        let d = look();
        assert_check(&d, &sync, "warn", "session_idle");
        let evidence = &check(&d, &sync)["evidence"];
        assert_eq!(
            (&evidence["commits"], &evidence["attempts"]),
            (&json!(2), &json!(0))
        );
        session_step(&lv.home, &d, &sync);
        assert_check(&look(), &sync, "pass", "ok");
        assert_eq!(idle(), json!([]));
    });
}

/// A move that waits for other work has a check of its own for that.
#[test]
fn a_move_that_waits_for_other_work_is_no_finding() {
    let lv = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    lv.serve(|core| {
        let look = || lv.run(&["doctor", "--json"]).ok();
        let s = lv.new_session("T-1", "tool");
        let ws = lv.ws(&s, "tool");
        write(&ws, "a.txt", b"two\n");
        lv.run_in(&ws, &["checkpoint", "-m", "work"]).ok();
        let sync = format!("workspace:{s}/tool/sync");
        let id = open_publish(core, &s);
        assert_check(&look(), &sync, "pass", "waiting_for_publish");

        // The publish landed, with other dependencies.
        let of = |rev: &str| {
            let rev = format!("HEAD{rev}");
            git(&lv.main("tool"), lv.home.path(), &["rev-parse", &rev])
        };
        let (head, tree) = (of(""), of("^{tree}"));
        let (repo, target) = (rn("tool"), Some((head.as_str(), tree.as_str())));
        let row = core.store.rebase_pending_of(&s, &repo).unwrap().unwrap();
        let (why, at) = ("waiting_install", SystemTime::now());
        let set = core
            .store
            .promote_pending(&s, &repo, row.rev, id, target, why, at);
        assert!(set.unwrap());
        assert_check(&look(), &sync, "pass", "waiting_for_install");
    });
}

/// Without `deps = "confirm"` the daemon installs main's new dependencies and
/// moves the sessions itself; nobody has to approve anything.
#[test]
fn a_proposal_the_daemon_installs_itself_is_no_finding() {
    let lv = Live::with_deps(&["tool"], &[("a.txt", b"one\n")], &["tool"]);
    let look = || lv.run(&["doctor", "--json"]).ok();
    let set = |core: &Core, id, state, error: Option<Value>| {
        let at = SystemTime::now();
        let set = core.store.set_deps_auto(id, state, error.as_ref(), at);
        set.unwrap();
    };
    let (s, id) = lv.serve(|core| {
        // The first session records which dependencies main has.
        let s = lv.new_session("T-1", "tool");
        let id = propose_main(&lv, core);
        let decided = format!("proposal:{id}/decided");
        assert_check(&look(), &decided, "pass", "awaiting_install");
        set(core, id, DepsAutoState::Ready, None);
        assert_check(&look(), &decided, "pass", "ready");

        let staging = lv.root.join("deps/tool/.staging");
        let error = json!({
            "code": "CheckFailed", "message": "bun: secret", "detail": { "staging": staging },
        });
        set(core, id, DepsAutoState::InstallFailed, Some(error));
        let d = look();
        assert_check(&d, &decided, "fail", "install_failed");
        let kept = &check(&d, &decided)["evidence"]["staging"];
        assert!(kept.as_str().unwrap().ends_with("/deps/tool/.staging"));
        assert!(!d.to_string().contains("secret"), "{d:#}");
        human_step(&lv.home, &d, &decided);
        set(core, id, DepsAutoState::Installing, None);
        (s, id)
    });
    let decided = format!("proposal:{id}/decided");
    // Nobody does it while the daemon is down.
    assert_blocked(&look(), &decided, "daemon/running");
    let held = hold_lock(&lv.home);
    let proposal = id.to_string();
    for (list, row, says) in [
        (
            "activity",
            json!({ "kind": "deps_install", "proposal": proposal }),
            "installing",
        ),
        // What a `new` or `sync` installs for itself.
        (
            "activity",
            json!({ "kind": "deps_install", "proposal": null }),
            "awaiting_install",
        ),
        ("activity", json!({ "kind": "deps_rollout" }), "installing"),
        (
            "inflight",
            json!({ "method": "deps_approve" }),
            "installing",
        ),
    ] {
        let mut row = row;
        row["repo"] = json!("tool");
        let _daemon = fake(&lv.home, json!({ list: [row] }));
        assert_check(&look(), &decided, "pass", says);
    }
    drop(held);

    // A session installed the same for itself: the daemon takes that, also
    // after its own install failed.
    await_unlocked(&lv.home);
    lv.serve(|core| {
        set(core, id, DepsAutoState::InstallFailed, None);
        write(&lv.ws(&s, "tool"), "package.json", NEW_DEP.as_bytes());
        let session = ["--session", s.as_str(), "--repo", "tool", "--switch"];
        lv.run(&[&["deps", "propose"], &session[..]].concat()).ok();
        assert_check(&look(), &decided, "pass", "ready");
    });
}

/// An install that is refused before it begins leaves no record: the daemon
/// only tries again, every minute.
#[test]
fn a_proposal_the_daemon_never_gets_to_install_is_a_finding() {
    let lv = Live::with_deps(&["tool"], &[("a.txt", b"one\n")], &["tool"]);
    let id = lv.serve(|core| {
        lv.new_session("T-1", "tool");
        let p = core
            .store
            .proposal(propose_main(&lv, core))
            .unwrap()
            .unwrap();
        let old = NewProposal {
            repo: p.repo,
            origin: p.origin,
            from: p.from,
            from_inputs: p.from_inputs,
            from_head: p.from_head,
            to: p.to,
            to_inputs: p.to_inputs,
            tree: p.tree,
            head: p.head,
        };
        let id = core.store.record_proposal(&old, Some(p.id), long_ago());
        id.unwrap().unwrap()
    });
    let decided = format!("proposal:{id}/decided");
    let _held = hold_lock(&lv.home);
    let look = |started: SystemTime, more: Value| {
        let started = serde_rfc3339::format(&started).unwrap();
        let mut status = json!({ "started": started });
        status
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        let _daemon = fake(&lv.home, status);
        lv.run(&["doctor", "--json"]).ok()
    };
    // It has not had the time.
    let d = look(SystemTime::now(), json!({}));
    assert_check(&d, &decided, "pass", "awaiting_install");
    let loaded = json!({ "config": { "loaded_at": SystemTime::now() } });
    let d = look(long_ago(), loaded);
    assert_check(&d, &decided, "pass", "awaiting_install");
    // It begins no work while it drains.
    let d = look(long_ago(), json!({ "draining": { "sealed": false } }));
    assert_check(&d, &decided, "pass", "awaiting_install");
    // Its install waits for these.
    for work in ["publish", "push"] {
        let row = json!({ "kind": work, "repo": "tool" });
        let d = look(long_ago(), json!({ "activity": [row] }));
        assert_check(&d, &decided, "pass", "awaiting_install");
    }

    // Not for this: a request of another session installs what it needs.
    let row = json!({ "kind": "deps_install", "repo": "tool", "proposal": null });
    let d = look(long_ago(), json!({ "activity": [row] }));
    assert_check(&d, &decided, "warn", "install_stalled");

    let d = look(long_ago(), json!({}));
    assert_check(&d, &decided, "warn", "install_stalled");
    let run = format!("git-strata deps approve {id}");
    assert_eq!(check(&d, &decided)["next"]["run"], run);
    human_step(&lv.home, &d, &decided);
}

/// Every command refuses a repo that left the config, so none is offered for
/// what it still has open. The human may have meant to remove it.
#[test]
fn what_a_removed_repo_has_open_needs_the_config() {
    let lv = Live::with_deps(&["tool", "web"], &[("a.txt", b"one\n")], &["tool"]);
    lv.serve(|core| {
        let s = lv.new_session("T-1", "tool,web");
        let ws = lv.ws(&s, "tool");
        write(&ws, "a.txt", b"two\n");
        lv.run_in(&ws, &["checkpoint", "-m", "work"]).ok();
        let publish = unknown_publish(core, &s, None);
        let decided = format!("proposal:{}/decided", propose_main(&lv, core));

        let file = lv.home.config_dir().join("config.toml");
        let config = fs::read_to_string(&file).unwrap();
        let (before, tool) = config.split_once("\n[repo.tool]").unwrap();
        let (_, web) = tool.split_once("\n[repo.web]").unwrap();
        fs::write(&file, format!("{before}\n[repo.web]{web}")).unwrap();
        let d = lv.run(&["doctor", "--json"]).ok();
        for (id, reason, how) in [
            (
                "repo:tool/checkout",
                "not_configured",
                "correct config.toml",
            ),
            (&publish, "publish_unknown", "config.toml has no such repo"),
        ] {
            assert_check(&d, id, "fail", reason);
            assert_no_command(&d, id);
            let note = check(&d, id)["next"]["note"].as_str().unwrap();
            assert!(note.starts_with(how), "{id}: {note}");
        }
        // Nothing waits for its dependencies any more.
        assert_check(&d, &decided, "pass", "not_configured");
        assert_status(&d, "repo:web/checkout", "pass");
    });
}

#[test]
fn a_chain_that_origin_does_not_have_is_the_repos_finding() {
    let lv = Live::new(&["tool"], &[("a.txt", b"one\n")]);
    lv.serve(|core| {
        let look = || lv.run(&["doctor", "--json"]).ok();
        let chain = "repo:tool/chain";
        // `rel` of the session is published and not pushed, as the last of so
        // many commits. The session returned was made on it, and main went
        // past it.
        let passed_by = |s: &SessionId, rel: &str, ticket: &str, commits: u32| {
            let ws = lv.ws(s, "tool");
            write(&ws, rel, b"published\n");
            let from = format!("{s}:{rel}");
            lv.run_in(&ws, &["publish", "--from", &from]).ok();
            let d = look();
            assert_check(&d, chain, "warn", "unpushed");
            assert_eq!(check(&d, chain)["evidence"]["commits"], commits);
            assert_eq!(check(&d, chain)["next"]["by"], "human");

            let later = lv.new_session(ticket, "tool");
            let sync = format!("workspace:{later}/tool/sync");
            assert_check(&look(), &sync, "pass", "ok");
            advance_main(&lv, core, "tool", &format!("{ticket}.txt"), b"main\n");
            let d = look();
            assert_check(&d, chain, "fail", "chain_diverged");
            assert_check(&d, &sync, "fail", "base_diverged");
            assert_no_command(&d, &sync);
            (later, sync)
        };
        let first = lv.new_session("T-1", "tool");
        let mut later = first.clone();
        // Whichever way the human settles the chain, that moves no session: its
        // agent does it once the human says so, as the note asks.
        for (choice, status, rel, ticket) in [
            ("AcceptOriginDrop", "pass", "a.txt", "T-2"),
            ("AcceptOriginReplay", "warn", "b.txt", "T-3"),
        ] {
            let (next, sync) = passed_by(&later, rel, ticket, 1);
            let settle = json!({ "repo": "tool", "choice": choice });
            strata_client::call(&lv.home.socket(), "chain_resolve", settle, Kind::Write).unwrap();
            let d = look();
            assert_status(&d, chain, status);
            assert_check(&d, &sync, "fail", "base_diverged");
            let args = ["sync", "--session", next.as_str(), "--repo", "tool"];
            lv.run(&[&args[..], &["--accept-diverged"]].concat()).ok();
            assert_check(&look(), &sync, "pass", "ok");
            later = next;
        }

        // Where a push asks for a confirmation, the human decides about the
        // chain first; elsewhere the push replays it, and moves the session.
        let (last, sync) = passed_by(&later, "c.txt", "T-4", 2);
        lv.write_config_guarded(&["tool"]);
        let d = look();
        let run = check(&d, chain)["next"]["run"].as_str().unwrap();
        assert!(run.starts_with("git-strata chain --repo tool "), "{run}");
        human_step(&lv.home, &d, chain);
        lv.write_config();
        let d = look();
        assert_step(&d, chain, "human", "git-strata push tool");
        run_step(&lv.home, check(&d, chain)).ok();
        let d = look();
        assert_check(&d, chain, "pass", "ok");
        assert_check(&d, &sync, "pass", "ok");

        // Origin gives up a commit it had.
        let main = lv.main("tool");
        let back = ["push", "-q", "--force", "origin", "HEAD:main"];
        git(&main, lv.home.path(), &back);
        core.gits[&rn("tool")].fetch("origin", "main").unwrap();
        let commit = published(&lv);
        let publish = unknown_publish(core, &first, Some(&commit));
        let d = look();
        assert_check(&d, chain, "fail", "chain_rewound");
        assert_check(&d, &publish, "fail", "publish_unknown");
        // A push is refused. Whichever way the human settles the chain, that
        // settles the publish.
        for id in [chain, &publish] {
            assert_no_command(&d, id);
            let note = check(&d, id)["next"]["note"].as_str().unwrap();
            assert!(note.contains("--restore"), "{id}: {note}");
            assert!(note.contains("--accept-origin"), "{id}: {note}");
        }
        assert_eq!(lv.run(&["push", "tool"]).code, 1);
        let restore = json!({ "repo": "tool", "choice": "Restore", "shown": commit });
        strata_client::call(&lv.home.socket(), "chain_resolve", restore, Kind::Write).unwrap();
        let d = look();
        assert_check(&d, chain, "pass", "ok");
        assert_eq!(find(&d, &publish), None, "it is closed");
        // The next publish is not held up.
        write(&lv.ws(&last, "tool"), "d.txt", b"next\n");
        lv.run(&["publish", "--from", &format!("{last}:d.txt")])
            .ok();
    });
}
