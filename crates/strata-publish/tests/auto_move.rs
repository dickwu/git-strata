//! rm-followups §1.4 (sub-step 2.2b): the `Auto` post-publish move's gates.
//! G0 state, G1 open files, G2 quiet window, G3 read-only projection with
//! `rm.regenerable`, and T2 retries of a deferred projection.

mod support;

use std::fs;
use std::process::{Child, Command};
use std::time::{Duration, SystemTime};

use strata_publish::pending::{CatchUp, catch_up};
use strata_publish::{MovePolicy, Published, RebaseReport, publish, rebase_session_with};
use strata_store::RebasePending;
use strata_types::{BaseGen, ReleaseGroup, SessionId};
use support::*;

fn fx(quiet: u64, regenerable: &[&str]) -> Fx {
    let mut fx = Fx::with(&["tool"]);
    let rc = fx.config.repos.get_mut(&repo_name("tool")).unwrap();
    rc.rebase.quiet_secs = quiet;
    rc.rm.regenerable = regenerable.iter().map(|s| s.to_string()).collect();
    fx.git_of("tool").fetch("origin", "main").unwrap();
    fx
}

fn run(fx: &Fx, g: &ReleaseGroup) -> Published {
    let d = fx.deps_ctx("tool");
    let ss = fx.sessions();
    publish(&fx.ctx(&d, &ss), g, None).unwrap()
}

fn session_with(fx: &Fx, files: &[(&str, &[u8])]) -> (SessionId, ReleaseGroup) {
    let s = fx.new_session(&["tool"]);
    fx.edit(&s, "tool", files);
    let c = fx.checkpoint(&s, "tool");
    let paths: Vec<&str> = files.iter().map(|(p, _)| *p).collect();
    (s.clone(), group(vec![batch(&s, "tool", c.id, &paths)]))
}

/// A publishes `a_files`; B (edited with `b_files` before) is moved `Auto`
/// onto A's commit.
fn auto(fx: &Fx, b: &SessionId, p: &Published) -> RebaseReport {
    let d = fx.deps_ctx("tool");
    let ss = fx.sessions();
    let ctx = fx.ctx(&d, &ss);
    let old = fx.base_of(b, "tool");
    let ng = BaseGen { repo: repo_name("tool"), tree: fx.git_of("tool").tree_of(&p.commit).unwrap(), deps: old.deps };
    rebase_session_with(&ctx, b.clone(), &repo_name("tool"), ng, p.commit.clone(), MovePolicy::Auto).unwrap()
}

fn reason(r: &RebaseReport) -> &str {
    match r {
        RebaseReport::Deferred { reason, .. } => reason,
        r => panic!("not deferred: {r:?}"),
    }
}

struct Holder(Child);
impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn auto_defers_recent_writes_inside_the_quiet_window() {
    let fx = fx(120, &[]);
    let b = fx.new_session(&["tool"]);
    fx.edit(&b, "tool", &[("b.txt", b"bravo\n")]);
    let (_a, ga) = session_with(&fx, &[("a.txt", b"alpha\n")]);
    let p = run(&fx, &ga);
    let before = fx.base_of(&b, "tool");
    let r = auto(&fx, &b, &p);
    assert_eq!(reason(&r), "recent_writes", "{r:?}");
    let RebaseReport::Deferred { detail, .. } = &r else { unreachable!() };
    assert_eq!(detail["quiet_secs"], 120, "{detail}");
    assert_eq!(fx.base_of(&b, "tool"), before, "a deferred attempt leaves the workspace alone");
}

#[test]
fn auto_moves_an_idle_workspace() {
    let fx = fx(0, &[]);
    let b = fx.new_session(&["tool"]);
    fx.edit(&b, "tool", &[("b.txt", b"bravo\n")]);
    let (_a, ga) = session_with(&fx, &[("a.txt", b"alpha\n")]);
    let p = run(&fx, &ga);
    std::thread::sleep(Duration::from_millis(20));
    let r = auto(&fx, &b, &p);
    assert!(matches!(r, RebaseReport::Moved { .. }), "{r:?}");
    assert_eq!(fs::read(fx.ws(&b, "tool").join("a.txt")).unwrap(), b"alpha\n");
    assert_eq!(fs::read(fx.ws(&b, "tool").join("b.txt")).unwrap(), b"bravo\n");
}

#[test]
fn auto_defers_open_files_anywhere_in_the_workspace() {
    let fx = fx(0, &[]);
    let b = fx.new_session(&["tool"]);
    fx.edit(&b, "tool", &[("b.txt", b"bravo\n")]);
    let (_a, ga) = session_with(&fx, &[("a.txt", b"alpha\n")]);
    let p = run(&fx, &ga);
    // A shell whose cwd is the workspace root (not a deps directory).
    let h = Holder(Command::new("/bin/sleep").arg("300").current_dir(fx.ws(&b, "tool")).spawn().unwrap());
    std::thread::sleep(Duration::from_millis(200));
    let r = auto(&fx, &b, &p);
    assert_eq!(reason(&r), "open_files", "{r:?}");
    let RebaseReport::Deferred { detail, .. } = &r else { unreachable!() };
    assert_eq!(detail["holders"][0]["pid"], h.0.id() as i64, "{detail}");
    drop(h);
}

#[test]
fn auto_defers_a_conflict_outside_regenerable() {
    let fx = fx(0, &[]);
    let b = fx.new_session(&["tool"]);
    fx.edit(&b, "tool", &[("shared.txt", b"bravo\n")]);
    let (_a, ga) = session_with(&fx, &[("shared.txt", b"alpha\n")]);
    let p = run(&fx, &ga);
    let before = fx.base_of(&b, "tool");
    let r = auto(&fx, &b, &p);
    assert_eq!(reason(&r), "conflicts", "{r:?}");
    let RebaseReport::Deferred { detail, .. } = &r else { unreachable!() };
    assert_eq!(detail["paths"][0], "shared.txt", "{detail}");
    assert_eq!(fx.base_of(&b, "tool"), before);
    assert_eq!(fs::read(fx.ws(&b, "tool").join("shared.txt")).unwrap(), b"bravo\n");
}

#[test]
fn truncated_conflict_detail_identifies_the_entire_set() {
    let mut paths: Vec<_> = (0..21).map(|n| rp(&format!("file-{n:02}"))).collect();
    let first = strata_session::conflict_detail(&paths);
    assert_eq!(first["paths"].as_array().unwrap().len(), 20);
    assert_eq!(first["count"], 21);
    assert_eq!(first, strata_session::conflict_detail(paths.iter().rev()));
    paths[20] = rp("other");
    let changed = strata_session::conflict_detail(&paths);
    assert_eq!(first["paths"], changed["paths"]);
    assert_ne!(first["paths_hash"], changed["paths_hash"]);
}

fn pending(fx: &Fx, s: &SessionId) -> RebasePending {
    fx.store()
        .rebase_pending_of(s, &repo_name("tool"))
        .unwrap()
        .unwrap()
}

fn pass(fx: &Fx, s: &SessionId, quiet: u64, now: SystemTime) -> CatchUp {
    let mut config = fx.config.repos[&repo_name("tool")].clone();
    config.rebase.quiet_secs = quiet;
    let mut deps = fx.deps_ctx("tool");
    deps.cfg = &config;
    let sessions = fx.sessions();
    let ctx = fx.ctx(&deps, &sessions);
    catch_up(&ctx, now)
        .unwrap()
        .into_iter()
        .find(|(id, _)| id == s)
        .unwrap()
        .1
        .unwrap()
}

fn deferred(out: CatchUp, expected: &str) -> serde_json::Value {
    let CatchUp::Attempted(report) = out else {
        panic!("{out:?}")
    };
    assert_eq!(reason(&report), expected);
    let mut wire = serde_json::to_value(&report).unwrap();
    assert!(wire["detail"].get("conflict_retry").is_none());
    wire["detail"].take()
}

fn blocked(fx: &Fx, s: &SessionId) -> RebasePending {
    let out = pass(fx, s, 0, SystemTime::now() + Duration::from_secs(3600));
    deferred(out, "conflicts");
    pending(fx, s)
}

#[test]
fn conflict_retry_ignores_version_bumps_and_retries_a_changed_main_file_once() {
    let fx = fx(0, &[]);
    let s = fx.new_session(&["tool"]);
    let file = "src/index.ts";
    fx.edit(&s, "tool", &[(file, b"ours\n")]);
    fx.land_on_origin("tool", "main", &[(file, b"theirs\n")], "conflict");
    let first = blocked(&fx, &s);
    // The retry clock is injected. G2 uses the actual workspace quiet time.
    std::thread::sleep(Duration::from_millis(1100));
    let bump = fx.land_on_origin("tool", "main", &[("VERSION", b"2\n")], "bump");
    assert_eq!(pass(&fx, &s, 1, first.last_at), CatchUp::NotDue);
    let kept = pending(&fx, &s);
    assert_eq!(kept.head.as_ref(), Some(&bump));
    assert_eq!(kept.attempts, first.attempts);
    assert_eq!(kept.last_at, first.last_at);
    assert_eq!(kept.first_at, first.first_at);
    assert_eq!(kept.detail, first.detail);

    fx.land_on_origin("tool", "main", &[(file, b"theirs again\n")], "same path");
    deferred(pass(&fx, &s, 1, kept.last_at), "conflicts");
    let again = pending(&fx, &s);
    assert_eq!(again.attempts, first.attempts + 1);
    assert_eq!(again.first_at, first.first_at);
    let halfway = again.last_at + Duration::from_secs(1);
    assert_eq!(pass(&fx, &s, 1, halfway), CatchUp::NotDue);
    let head = fx.land_on_origin("tool", "main", &[(file, b"ours\n")], "resolved");
    assert!(matches!(
        pass(&fx, &s, 1, halfway),
        CatchUp::Attempted(RebaseReport::Moved { .. })
    ));
    let row = fx.store().session(&s).unwrap().unwrap();
    assert_eq!(row.manifest.repos[&repo_name("tool")].head.as_str(), head);
}

#[test]
fn conflict_retry_waits_for_idle_after_a_session_edit_even_across_a_due_pass() {
    let fx = fx(0, &[]);
    let s = fx.new_session(&["tool"]);
    let file = "src/index.ts";
    fx.edit(&s, "tool", &[(file, b"ours\n")]);
    fx.land_on_origin("tool", "main", &[(file, b"theirs\n")], "conflict");
    let first = blocked(&fx, &s);
    fx.edit(&s, "tool", &[(file, b"ours\n"), ("other", b"unrelated")]);
    std::thread::sleep(Duration::from_millis(1100));
    assert_eq!(pass(&fx, &s, 1, first.last_at), CatchUp::NotDue);
    fx.edit(&s, "tool", &[(file, b"theirs\n")]);
    assert_eq!(pass(&fx, &s, 120, first.last_at), CatchUp::NotDue);
    assert_eq!(pending(&fx, &s), first, "busy pass consumed the change");
    let out = pass(&fx, &s, 120, first.last_at + Duration::from_secs(120));
    deferred(out, "recent_writes");
    let busy = pending(&fx, &s);
    let root = fx.ws(&s, "tool");
    let holder = Holder(Command::new("/bin/sleep").arg("300").current_dir(&root).spawn().unwrap());
    std::thread::sleep(Duration::from_millis(1100));
    assert_eq!(pass(&fx, &s, 1, busy.last_at), CatchUp::NotDue);
    assert_eq!(pending(&fx, &s), busy);
    drop(holder);
    assert!(matches!(
        pass(&fx, &s, 1, busy.last_at),
        CatchUp::Attempted(RebaseReport::Moved { .. })
    ));
    assert!(fx.store().rebase_pending(Some(&s)).unwrap().is_empty());
    assert_eq!(fs::read(root.join("other")).unwrap(), b"unrelated");
}

#[test]
fn conflict_retry_watches_a_session_deletion_beyond_the_display_cap() {
    let fx = fx(0, &[]);
    let s = fx.new_session(&["tool"]);
    let paths: Vec<_> = (0..21).map(|i| format!("clash-{i:02}")).collect();
    let files = |bytes: &'static [u8]| {
        paths.iter().map(|p| (p.as_str(), bytes)).collect::<Vec<_>>()
    };
    fx.edit(&s, "tool", &files(b"ours\n"));
    fx.land_on_origin("tool", "main", &files(b"theirs\n"), "conflict");
    let first = blocked(&fx, &s);
    let detail = first.detail.as_ref().unwrap();
    assert_eq!(detail["count"], 21);
    assert_eq!(detail["paths"].as_array().unwrap().len(), 20);
    fs::remove_file(fx.ws(&s, "tool").join(&paths[20])).unwrap();
    std::thread::sleep(Duration::from_millis(1100));
    let shown = deferred(pass(&fx, &s, 1, first.last_at), "conflicts");
    assert_eq!(shown["count"], 20);
    assert_eq!(shown["paths"], detail["paths"]);
    let next = pending(&fx, &s);
    assert_eq!(pass(&fx, &s, 1, next.last_at), CatchUp::NotDue);

    // A pre-upgrade deferral has only the display detail. Never infer
    // a change from its missing snapshot or from a new target alone.
    fx.store()
        .defer_pending(&s, &next.repo, next.rev, "conflicts", &shown, next.last_at)
        .unwrap();
    fx.land_on_origin("tool", "main", &[("VERSION", b"2\n")], "bump");
    assert_eq!(pass(&fx, &s, 1, next.last_at), CatchUp::NotDue);
}

#[test]
fn regenerable_conflict_moves_and_keeps_session_bytes() {
    let fx = fx(0, &["shared.txt"]);
    let b = fx.new_session(&["tool"]);
    fx.edit(&b, "tool", &[("shared.txt", b"bravo\n")]);
    let (_a, ga) = session_with(&fx, &[("shared.txt", b"alpha\n"), ("a.txt", b"alpha\n")]);
    let p = run(&fx, &ga);
    let r = auto(&fx, &b, &p);
    match &r {
        RebaseReport::Moved { regenerable_kept, .. } => assert_eq!(regenerable_kept, &vec![rp("shared.txt")]),
        r => panic!("{r:?}"),
    }
    assert_eq!(fs::read(fx.ws(&b, "tool").join("shared.txt")).unwrap(), b"bravo\n", "session bytes kept");
    assert_eq!(fs::read(fx.ws(&b, "tool").join("a.txt")).unwrap(), b"alpha\n", "moved");
    let repo = repo_name("tool");
    let row = fx.store().session(&b).unwrap().unwrap();
    assert_eq!(row.manifest.repos[&repo].head, p.commit);
    assert_eq!(row.workspaces[&repo].conflicts, [rp("shared.txt")]);
    let retained = &row.workspaces[&repo].retained_generated;
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].path, rp("shared.txt"));
    assert_eq!(retained[0].pattern, "shared.txt");
    assert_eq!(retained[0].target, p.commit);

    // A fresh checkpoint of regenerated bytes still requires acknowledgement.
    fx.edit(&b, "tool", &[("shared.txt", b"regenerated\n")]);
    let cp = fx.checkpoint(&b, "tool");
    let g = group(vec![batch(&b, "tool", cp.id, &["shared.txt"])]);
    let deps = fx.deps_ctx("tool");
    let ss = fx.sessions();
    let ctx = fx.ctx(&deps, &ss);
    let err = strata_publish::stage(&ctx, &g, &p.commit).err().unwrap();
    assert_eq!(err.code, strata_types::Code::Conflict);
    assert_eq!(err.detail.unwrap()["reason"], "move_conflict");
    fx.store()
        .clear_conflicts(&b, &repo, &[rp("shared.txt")])
        .unwrap();
    strata_publish::stage(&ctx, &g, &p.commit).unwrap();
}

#[test]
fn explicit_policy_ignores_the_gates() {
    let fx = fx(120, &[]);
    let b = fx.new_session(&["tool"]);
    fx.edit(&b, "tool", &[("b.txt", b"bravo\n")]);
    let (_a, ga) = session_with(&fx, &[("a.txt", b"alpha\n")]);
    let p = run(&fx, &ga);
    let d = fx.deps_ctx("tool");
    let ss = fx.sessions();
    let ctx = fx.ctx(&d, &ss);
    let old = fx.base_of(&b, "tool");
    let ng = BaseGen { repo: repo_name("tool"), tree: fx.git_of("tool").tree_of(&p.commit).unwrap(), deps: old.deps };
    let r = rebase_session_with(&ctx, b.clone(), &repo_name("tool"), ng, p.commit.clone(), MovePolicy::Explicit).unwrap();
    assert!(matches!(r, RebaseReport::Moved { .. }), "{r:?}");
}
