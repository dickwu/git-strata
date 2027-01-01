//! publish.md D21: the check siblings. Publish supplies every repo named in
//! `check_siblings` at `../<name>` of the staged repo (the layout session's
//! pin, else the sibling's current main-tip base) or refuses up front.

mod support;
#[path = "support/strict.rs"]
mod world;

use std::fs;
use std::path::PathBuf;

use strata_publish::seams::{self, FailPoint, PublishFault};
use strata_publish::siblings::{self, Prepared, Supply, Why};
use strata_publish::{Published, publish, stage};
use strata_session::Layout;
use strata_types::{Code, CommitOid, ReleaseGroup, SessionId, StrataError};
use support::*;

const ORIGIN: &str = "refs/strata/remotes/origin/main";

#[test]
fn file_groups_require_real_counterparts_without_expanding_the_selection() {
    let mut fx = Fx::with(&["web"]);
    let paths = ["api/interface.ts", "src/client.ts"];
    fx.cfg_mut("web").file_groups = vec![rps(&paths)];
    let s = slim(&fx, &["web"]);
    fx.edit(
        &s,
        "web",
        &[
            (paths[0], b"new interface\n"),
            (paths[1], b"hand written\n"),
        ],
    );
    let cp = fx.checkpoint(&s, "web");
    let ask = |selected: &[&str]| group(vec![batch(&s, "web", cp.id, selected)]);
    let before = world::delivered(&fx, "web");
    let e = world::prepare(&fx, "web", &ask(&["api"])).unwrap_err();
    assert_eq!(e.code, Code::InvalidInput, "{e:?}");
    assert_eq!(reason(&e), "file_group_incomplete");
    let detail = e.detail.unwrap();
    assert_eq!(detail["repo"], "web");
    assert_eq!(detail["groups"][0]["selected"][0], paths[0]);
    assert_eq!(detail["groups"][0]["missing"][0], paths[1]);
    assert_eq!(world::delivered(&fx, "web"), before);
    assert_eq!(
        fs::read(fx.ws(&s, "web").join(paths[1])).unwrap(),
        b"hand written\n"
    );
    let part = world::prepare(&fx, "web", &ask(&paths)).unwrap();
    assert_eq!(part.diff.len(), 2);
    let plan = world::plan(vec![part], vec![]);
    fx.cfg_mut("web").file_groups.clear();
    let expired = world::verify(&fx, "web", &plan, &[]).unwrap_err();
    assert_eq!(world::why(&expired), "config_changed");
}

/// tool and admin; tool's checks look at `../admin` and record what they saw.
fn fx() -> Fx {
    let mut fx = Fx::with(&["tool", "admin"]);
    fx.git_of("tool").fetch("origin", "main").unwrap();
    fx.git_of("admin").fetch("origin", "main").unwrap();
    let st = fx.sb.state.display().to_string();
    fx.sb.write_program(
        "sibcheck",
        &format!(
            "#!/bin/sh\necho run >> \"{st}/sib.log\"\nif [ -f ../admin/package.json ]; then echo admin-present >> \"{st}/sib.log\"; else echo admin-absent >> \"{st}/sib.log\"; fi\ncat ../admin/marker.txt >> \"{st}/sib.log\" 2>/dev/null\nexit 0\n"
        ),
    );
    let prog = fx.sb.bin.join("sibcheck").display().to_string();
    let rn = fx.rn("admin");
    let cfg = fx.cfg_mut("tool");
    cfg.checks = vec![prog];
    cfg.check_siblings = vec![rn];
    cfg.publish.confirm = false;
    fx
}

fn sib_log(fx: &Fx) -> String {
    fs::read_to_string(fx.sb.state.join("sib.log")).unwrap_or_default()
}

/// A session of `repos` only (D51 `Layout::Only`): no untracked siblings.
fn slim(fx: &Fx, repos: &[&str]) -> SessionId {
    let rs: Vec<_> = repos.iter().map(|r| fx.rn(r)).collect();
    fx.sessions().new_with(None, &rs, Layout::Only).unwrap().manifest.id
}

fn edit(fx: &Fx, repos: &[&str]) -> (SessionId, ReleaseGroup) {
    let s = slim(fx, repos);
    fx.edit(&s, "tool", &[("src/index.ts", b"export const a = 9\n")]);
    let c = fx.checkpoint(&s, "tool");
    (s.clone(), group(vec![batch(&s, "tool", c.id, &["src/index.ts"])]))
}

fn run(fx: &Fx, g: &ReleaseGroup) -> Result<Published, StrataError> {
    let d = fx.deps_ctx("tool");
    let ss = fx.sessions();
    let ctx = fx.ctx(&d, &ss);
    publish(&ctx, g, None)
}

fn layouts(fx: &Fx, s: &SessionId) -> Vec<PathBuf> {
    let root = fx.store().session(s).unwrap().unwrap().manifest.root;
    fs::read_dir(root)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with(".strata-publish-"))
        .collect()
}

fn reason(e: &StrataError) -> String {
    e.detail.as_ref().and_then(|d| d.get("reason")).and_then(|r| r.as_str()).unwrap_or_default().to_string()
}

/// A refusal before the row: no publish row, no layout, nothing on origin.
fn assert_refused_up_front(fx: &Fx, s: &SessionId, origin: &str) {
    assert!(fx.store().publishes().unwrap().is_empty(), "no publish row");
    assert!(layouts(fx, s).is_empty(), "no layout");
    assert_eq!(fx.origin_head("tool", "main"), origin);
    assert!(!sib_log(fx).contains("run"), "no check ran");
}

#[test]
fn sibling_outside_the_session_comes_from_its_main_tip() {
    let fx = fx();
    let (s, g) = edit(&fx, &["tool"]);
    // admin's origin moved after the session was made: the main tip wins.
    fx.land_on_origin("admin", "main", &[("marker.txt", b"admin-main-tip\n")], "admin moves");
    let before = fx.lock.holds_of("admin");
    let p = run(&fx, &g).unwrap();
    let log = sib_log(&fx);
    assert!(log.contains("admin-present") && log.contains("admin-main-tip"), "{log}");
    assert_eq!(fx.origin_head("tool", "main"), p.commit.as_str());
    assert!(layouts(&fx, &s).is_empty(), "the layout is removed after the publish");
    assert!(fx.lock.holds_of("admin") > before, "admin was fetched under its own lock");
}

#[test]
fn sibling_in_the_layout_session_uses_its_pin() {
    let fx = fx();
    let (_s, g) = edit(&fx, &["tool", "admin"]);
    fx.land_on_origin("admin", "main", &[("marker.txt", b"admin-main-tip\n")], "admin moves");
    let before = fx.lock.holds_of("admin");
    run(&fx, &g).unwrap();
    let log = sib_log(&fx);
    assert!(log.contains("admin-present"), "{log}");
    assert!(!log.contains("admin-main-tip"), "the pin is used, not admin's main tip: {log}");
    assert_eq!(fx.lock.holds_of("admin") - before, 0, "a pinned sibling is not fetched");
}

#[test]
fn no_checks_means_no_siblings_prepared() {
    let mut fx = fx();
    fx.cfg_mut("tool").checks.clear();
    let (_s, g) = edit(&fx, &["tool"]);
    let before = fx.lock.holds_of("admin");
    run(&fx, &g).unwrap();
    assert_eq!(fx.lock.holds_of("admin") - before, 0);
}

#[test]
fn unfetchable_sibling_refuses_before_the_row_with_an_add_hint() {
    let mut fx = fx();
    fx.cfg_mut("admin").default_branch = "no-such-branch".into();
    let origin = fx.origin_head("tool", "main");
    let (s, g) = edit(&fx, &["tool"]);
    let e = run(&fx, &g).unwrap_err();
    assert_eq!(e.code, Code::InvalidInput, "{e:?}");
    assert_eq!(reason(&e), "siblings_missing");
    let d = e.detail.as_ref().unwrap();
    assert_eq!(d["repo"], "tool");
    assert_eq!(d["session"], s.as_str());
    assert_eq!(d["missing"][0]["repo"], "admin");
    assert_eq!(d["missing"][0]["why"], "main_tip_unavailable");
    assert!(d["missing"][0]["cause"]["code"].is_string(), "{d}");
    assert!(d["missing"][0]["next"].as_str().unwrap().contains("or run the add"), "{d}");
    assert_eq!(d["fix"], format!("git-strata add --session {} --repo admin", s.as_str()));
    assert!(e.message.contains("admin"), "{}", e.message);
    assert_refused_up_front(&fx, &s, &origin);
    // The remedy works: once origin has the branch, the add succeeds and the
    // publish then uses the pin.
    fx.sb.git(&fx.main("admin"), &["push", "-q", "origin", "HEAD:no-such-branch"]);
    fx.sessions().add(&s, &[fx.rn("admin")]).unwrap();
    let p = run(&fx, &g).unwrap();
    assert_eq!(fx.origin_head("tool", "main"), p.commit.as_str());
    assert!(sib_log(&fx).contains("admin-present"));
}

#[test]
fn busy_sibling_lock_is_busy_with_the_sibling_named() {
    let fx = fx();
    let origin = fx.origin_head("tool", "main");
    let (s, g) = edit(&fx, &["tool"]);
    fx.lock.set_busy(1);
    let e = run(&fx, &g).unwrap_err();
    assert_eq!(e.code, Code::Busy, "{e:?}");
    assert_eq!(e.detail.as_ref().unwrap()["sibling"], "admin");
    assert_refused_up_front(&fx, &s, &origin);
}

#[test]
fn sibling_anchor_failure_is_unknown_before_the_row() {
    let fx = fx();
    let origin = fx.origin_head("tool", "main");
    let (s, g) = edit(&fx, &["tool"]);
    seams::fail_once(fx.git_of("admin"), FailPoint::SiblingAnchor);
    let e = run(&fx, &g).unwrap_err();
    assert_eq!(e.code, Code::Unknown, "{e:?}");
    let d = e.detail.as_ref().unwrap();
    assert_eq!(d["reason"], "anchor_transaction");
    assert_eq!(d["sibling"], "admin");
    assert_refused_up_front(&fx, &s, &origin);
}

#[test]
fn stage_supplies_the_siblings_too() {
    let fx = fx();
    let (_s, g) = edit(&fx, &["tool"]);
    let base = CommitOid::try_from(fx.read_ref("tool", ORIGIN).unwrap()).unwrap();
    let d = fx.deps_ctx("tool");
    let ss = fx.sessions();
    let ctx = fx.ctx(&d, &ss);
    let st = stage(&ctx, &g, &base).unwrap();
    assert!(st.layout_root().join("admin/package.json").is_file());
    strata_publish::remove_layout(
        &fx.root(),
        &strata_types::RepoPath::try_from(
            st.layout_root().strip_prefix(fx.root()).unwrap().to_string_lossy().into_owned(),
        )
        .unwrap(),
    )
    .unwrap();
}

#[test]
fn a_collected_prepared_base_is_base_collected() {
    let fx = fx();
    let s = slim(&fx, &["tool"]);
    let d = fx.deps_ctx("tool");
    let ss = fx.sessions();
    let ctx = fx.ctx(&d, &ss);
    let mut prep = siblings::prepare(&ctx, Some(&s)).unwrap();
    assert!(prep.missing.is_empty());
    let g = prep.ready.get(&fx.rn("admin")).unwrap().clone();
    // A generation the store does not have stands in for one collected.
    let tree = strata_types::TreeOid::try_from("0".repeat(40)).unwrap();
    prep.ready.insert(fx.rn("admin"), strata_types::BaseGen { tree, ..g });
    let e = siblings::place(ctx.store, ctx.git, ctx.cfg, ctx.repo, Some(&s), &prep).unwrap_err();
    assert_eq!(reason(&e), "siblings_missing");
    let m = &e.detail.as_ref().unwrap()["missing"][0];
    assert_eq!(m["why"], "base_collected");
    assert!(m["next"].as_str().unwrap().contains("retry the publish"), "{m}");
}

#[test]
fn a_clone_of_a_vanished_base_is_clone_failed() {
    let fx = fx();
    let dst = fx.sb.root.join("layout");
    fs::create_dir_all(&dst).unwrap();
    let supply = Supply { repo: fx.rn("admin"), src: fx.sb.root.join("gone") };
    let m = siblings::clone_supplies(&[supply], &dst).unwrap_err();
    assert_eq!(m.why, Why::CloneFailed);
    assert_eq!(m.cause.code, Code::NoSuchPath, "{:?}", m.cause);
    let e = siblings::missing_error(&fx.rn("tool"), None, &[m]);
    let d = e.detail.unwrap();
    assert_eq!(d["fix"], "retry `git-strata push tool`");
    assert_eq!(d["session"], serde_json::Value::Null);
    assert!(d["missing"][0]["next"].as_str().unwrap().contains("retry `git-strata push tool`"), "{d}");
}

#[test]
fn a_pinned_sibling_with_no_base_dir_is_corrupt() {
    let fx = fx();
    let s = fx.new_session(&["tool", "admin"]);
    let mut cfg = fx.config.repos[&fx.rn("tool")].clone();
    cfg.check_siblings = vec![fx.rn("admin")];
    let d = fx.deps_ctx("tool");
    let ss = fx.sessions();
    let ctx = fx.ctx(&d, &ss);
    let prep = Prepared::default();
    let ok = siblings::place(ctx.store, ctx.git, &cfg, ctx.repo, Some(&s), &prep).unwrap();
    assert!(ok.is_empty(), "a pinned sibling is cloned from its pin, not supplied: {ok:?}");
    // The pin's directory goes missing from the store.
    let g = fx.base_of(&s, "admin");
    let dir = fx.store().base_dir(&g);
    let hidden = dir.with_extension("hidden");
    fs::rename(&dir, &hidden).unwrap();
    let e = siblings::place(ctx.store, ctx.git, &cfg, ctx.repo, Some(&s), &prep).unwrap_err();
    fs::rename(&hidden, &dir).unwrap();
    assert_eq!(e.code, Code::Corrupt, "{e:?}");
    assert_eq!(e.detail.as_ref().unwrap()["sibling"], "admin");
}

#[test]
fn a_base_removed_after_place_refuses_with_the_layout_gone() {
    let fx = fx();
    let origin = fx.origin_head("tool", "main");
    let (s, g) = edit(&fx, &["tool"]);
    let p = seams::pause(fx.git_of("tool"), PublishFault::PauseAfterSiblingPlace);
    let r = std::thread::scope(|sc| {
        let h = sc.spawn(|| run(&fx, &g));
        p.wait_until_paused();
        // Collect the prepared admin base out from under the publish.
        let bases = fx.root().join("bases").join("admin");
        let hidden = fx.root().join("bases").join("admin.hidden");
        fs::rename(&bases, &hidden).unwrap();
        p.release();
        let r = h.join().unwrap();
        fs::rename(&hidden, &bases).unwrap();
        r
    });
    let e = r.unwrap_err();
    assert_eq!(reason(&e), "siblings_missing", "{e:?}");
    let m = &e.detail.as_ref().unwrap()["missing"][0];
    assert_eq!(m["why"], "clone_failed");
    assert!(layouts(&fx, &s).is_empty(), "the layout was removed");
    assert_eq!(fx.origin_head("tool", "main"), origin);
    // next = retry: with the base back the same publish lands.
    let p = run(&fx, &g).unwrap();
    assert_eq!(fx.origin_head("tool", "main"), p.commit.as_str());
}

#[test]
fn an_add_between_prepare_and_place_uses_the_new_pin() {
    let fx = fx();
    let s = slim(&fx, &["tool"]);
    let d = fx.deps_ctx("tool");
    let ss = fx.sessions();
    let ctx = fx.ctx(&d, &ss);
    let prep = siblings::prepare(&ctx, Some(&s)).unwrap();
    assert!(prep.ready.contains_key(&fx.rn("admin")));
    fx.sessions().add(&s, &[fx.rn("admin")]).unwrap();
    let supplies = siblings::place(ctx.store, ctx.git, ctx.cfg, ctx.repo, Some(&s), &prep).unwrap();
    assert!(supplies.is_empty(), "admin now comes from the pin, cloned once: {supplies:?}");
}

#[test]
fn a_sibling_is_fetched_under_its_own_lock_before_the_publishing_repo() {
    let fx = fx();
    let (_s, g) = edit(&fx, &["tool"]);
    let n = fx.lock.holds().len();
    run(&fx, &g).unwrap();
    let hs = fx.lock.holds();
    let new = &hs[n..];
    let first_tool = new.iter().position(|h| h.repo.as_str() == "tool").expect("tool locked");
    assert!(new[..first_tool].iter().any(|h| h.repo.as_str() == "admin"), "admin first: {new:?}");
    // Never nested: every admin hold ended before tool's lock was taken.
    for h in new[..first_tool].iter() {
        assert!(h.end.is_some_and(|e| e <= new[first_tool].start), "{new:?}");
    }
}

/// `run` with `arm` applied to the publish's own `Sessions` (the session
/// seams live on that instance).
fn run_armed(
    fx: &Fx,
    g: &ReleaseGroup,
    arm: impl FnOnce(&strata_session::Sessions<'_>),
) -> Result<Published, StrataError> {
    let d = fx.deps_ctx("tool");
    let ss = fx.sessions();
    arm(&ss);
    let ctx = fx.ctx(&d, &ss);
    publish(&ctx, g, None)
}

#[test]
fn a_sibling_cold_install_failure_refuses_before_the_row() {
    let fx = fx();
    let origin = fx.origin_head("tool", "main");
    let (s, g) = edit(&fx, &["tool"]);
    // admin's lockfile moved on origin: its main-tip base needs a cold install.
    fx.land_on_origin("admin", "main", &[("bun.lock", b"lock admin v2\n")], "admin deps move");
    fx.sb.set_install_script("echo install broke >&2; exit 1\n");
    let e = run(&fx, &g).unwrap_err();
    // ensure_base's Unknown comes back whole, with the sibling named.
    assert_eq!(e.code, Code::Unknown, "{e:?}");
    let d = e.detail.as_ref().unwrap();
    assert_eq!(d["sibling"], "admin");
    assert_eq!((d["op"].as_str(), d["phase"].as_str()), (Some("base"), Some("deps")), "{d}");
    assert_eq!(d["cause"]["detail"]["reason"], "install_failed", "{d}");
    assert!(d["cause"]["detail"]["attempt"].is_number() && d["kept"].is_array() && d["retired"].is_array(), "{d}");
    assert_refused_up_front(&fx, &s, &origin);
    // deps keeps the failed attempt (`previous_attempt`): a retry stays
    // Unknown until it is resolved; it never publishes without the sibling.
    fx.sb.set_install_script("exit 0\n");
    let again = run(&fx, &g).unwrap_err();
    assert_eq!(again.code, Code::Unknown, "{again:?}");
    assert_eq!(again.detail.as_ref().unwrap()["cause"]["detail"]["reason"], "previous_attempt", "{again:?}");
    assert_refused_up_front(&fx, &s, &origin);
}

#[test]
fn an_uncertain_sibling_base_registration_is_unknown_keeping_its_detail() {
    let fx = fx();
    let origin = fx.origin_head("tool", "main");
    let (s, g) = edit(&fx, &["tool"]);
    fx.land_on_origin("admin", "main", &[("marker.txt", b"admin-main-tip\n")], "admin moves");
    let e = run_armed(&fx, &g, |ss| {
        ss.arm(strata_session::SessionSeam::FailAt { phase: "base.register".into(), errno: libc::EIO })
    })
    .unwrap_err();
    assert_eq!(e.code, Code::Unknown, "{e:?}");
    let d = e.detail.as_ref().unwrap();
    assert_eq!(d["sibling"], "admin");
    assert_eq!(d["op"], "base", "ensure_base's own detail is kept: {d}");
    assert_eq!(d["phase"], "register");
    assert!(d["kept"].is_array() && d["cause"].is_object(), "{d}");
    assert_refused_up_front(&fx, &s, &origin);
}

#[test]
fn the_sibling_anchor_is_advanced_so_a_later_rewind_reads_rewound() {
    let fx = fx();
    let admin = fx.main("admin");
    let url = fx.sb.git(&admin, &["remote", "get-url", "origin"]).trim().to_string();
    let a = fx.origin_head("admin", "main");
    // admin published T (anchor A) and T then landed on origin; admin's
    // origin ref is still the stale A, so its chain reads Leads.
    let t = fx.land_on_origin("admin", "main", &[("marker.txt", b"admin-t\n")], "admin's publish lands");
    fx.sb.git(&admin, &["fetch", "-q", &url, "main"]);
    fx.sb.git(&admin, &["update-ref", ORIGIN, &a]);
    fx.sb.git(&admin, &["update-ref", &strata_publish::chain_ref("main"), &t]);
    fx.sb.git(&admin, &["update-ref", &strata_publish::anchor_ref("main"), &a]);
    let state = |fx: &Fx| strata_deps::publish_chain(fx.git_of("admin"), "main").unwrap().unwrap().state;
    assert_eq!(state(&fx), strata_deps::ChainState::Leads);
    let (_s, g) = edit(&fx, &["tool"]);
    run(&fx, &g).unwrap();
    // The sibling fetch moved admin's anchor up to what origin now holds ...
    assert_eq!(fx.read_ref("admin", ORIGIN).as_deref(), Some(t.as_str()));
    assert_eq!(fx.read_ref("admin", &strata_publish::anchor_ref("main")).as_deref(), Some(t.as_str()));
    // ... so when origin is later rewound to A the chain is Rewound, not a
    // Leads that would push T again.
    fx.sb.git(std::path::Path::new(&url), &["update-ref", "refs/heads/main", &a]);
    fx.git_of("admin").fetch("origin", "main").unwrap();
    assert_eq!(fx.read_ref("admin", ORIGIN).as_deref(), Some(a.as_str()));
    assert_eq!(state(&fx), strata_deps::ChainState::Rewound);
}

// Group preparation mirrors the daemon's two passes. All target trees come
// first, then the one combined preflight, before any publish claim.
fn candidates(fx: &Fx, g: &ReleaseGroup) -> strata_publish::Result<strata_types::PublishPlan> {
    let ss = fx.sessions();
    let names: std::collections::BTreeSet<_> = g.batches.iter().map(|b| &b.repo).collect();
    let mut parts = Vec::new();
    for name in names {
        let deps = fx.deps_ctx(name.as_str());
        let ask = strata_publish::strict::Ask {
            id: &world::plan_id(),
            group: g,
            landed: &[],
            messages: &Default::default(),
            scan: &|s, r| world::scan(fx, s, r),
        };
        parts.push(strata_publish::strict::prepare_for_group(
            &fx.ctx(&deps, &ss),
            &ask,
        )?);
    }
    Ok(world::plan(parts, Vec::new()))
}

fn validate(fx: &Fx, plan: &mut strata_types::PublishPlan) -> strata_publish::Result<()> {
    let deps = fx.deps_ctx(plan.repos[0].repo.as_str());
    let ss = fx.sessions();
    strata_publish::strict::group::validate(&fx.ctx(&deps, &ss), plan)
}

#[test]
fn group_only_checks_distinguish_default_disabled_and_legacy_seed_rules() {
    let mut fx = Fx::with(&["web"]);
    fx.cfg_mut("web").checks.clear();
    fx.cfg_mut("web").group_checks = vec!["test ! -e .DS_Store".into()];
    fx.cfg_mut("web").seed_files = None;
    let (_, g) = world::edited(&fx, "web", "src/index.ts", b"changed\n");
    let mut plan = candidates(&fx, &g).unwrap();
    assert_eq!(plan.repos[0].rules.get("seed_files"), Some(&serde_json::Value::Null));
    validate(&fx, &mut plan).unwrap();
    fx.cfg_mut("web").seed_files = Some(vec![]);
    let e = world::verify(&fx, "web", &plan, &[]).unwrap_err();
    assert_eq!(e.detail.unwrap()["why"], "config_changed");

    // The previous executor did not provide seeds in its group layout.
    plan.repos[0].rules.remove("seed_files");
    fx.cfg_mut("web").seed_files = Some(rps(&[".DS_Store"]));
    fs::write(fx.main("web").join(".DS_Store"), "local\n").unwrap();
    world::verify(&fx, "web", &plan, &[]).unwrap();
    let deps = fx.deps_ctx("web");
    let ss = fx.sessions();
    strata_publish::strict::group::recheck(&fx.ctx(&deps, &ss), &plan, &Default::default()).unwrap();
}

#[test]
fn group_validation_and_final_checks_use_private_seeds() {
    let mut fx = Fx::with(&["web"]);
    fx.cfg_mut("web").seed_files = Some(rps(&[".DS_Store"]));
    fx.cfg_mut("web").checks = vec!["grep -qx local .DS_Store".into()];
    fx.cfg_mut("web").group_checks = vec!["rm .DS_Store".into()];
    fs::write(fx.main("web").join(".DS_Store"), "local\n").unwrap();
    let (_, g) = world::edited(&fx, "web", "src/index.ts", b"changed\n");
    let mut changed = candidates(&fx, &g).unwrap();
    let e = validate(&fx, &mut changed).unwrap_err();
    assert_eq!(e.code, Code::CheckMutates);
    assert_eq!(reason(&e), "group_input_changed");
    assert_eq!(fs::read(fx.main("web").join(".DS_Store")).unwrap(), b"local\n");

    fx.cfg_mut("web").group_checks = vec!["test -f .DS_Store".into()];
    let mut plan = candidates(&fx, &g).unwrap();
    validate(&fx, &mut plan).unwrap();
    let checked = plan.repos[0].validation.as_ref().unwrap();
    assert_eq!((checked.checks_ran, checked.group_checks_ran), (1, 1));
    let done = world::publish(&fx, "web", &plan, &[]).unwrap();
    assert_eq!(done.checks_ran, 1);
    assert_eq!(world::commit_tree(&fx, "web", done.commit.as_str()), plan.repos[0].tree.as_str());
}

#[test]
fn validate_group_sees_both_merged_candidates_and_no_unselected_debug_file() {
    let mut fx = Fx::with(&["shared", "web"]);
    let state = fx.sb.state.display().to_string();
    fx.sb.write_program(
        "combined",
        &format!(
            r#"#!/bin/sh
set -eu
grep -q NewInterface ../shared/api.ts
grep -q NewInterface src/index.ts
grep -q upstream ../shared/upstream.txt
test ! -e debug
test ! -e ../shared/debug
test -f node_modules/x/index.js
test -f ../shared/node_modules/x/index.js
test -f ../shared/.git
test -f .git
test -d "$TMPDIR"
echo "$PWD" >> "{state}/sib.log"
"#
        ),
    );
    fx.cfg_mut("web").group_checks = vec![fx.sb.bin.join("combined").display().to_string()];
    fx.cfg_mut("web").check_siblings = vec![fx.rn("shared")];
    fx.cfg_mut("shared").checks = vec!["grep -q NewInterface ../web/src/index.ts".into()];
    fx.cfg_mut("shared").check_siblings = vec![fx.rn("web")];
    // Distinct slim sessions: neither has a base for the other repo.
    let a = slim(&fx, &["shared"]);
    let b = slim(&fx, &["web"]);
    fx.edit(
        &a,
        "shared",
        &[
            ("api.ts", b"export interface NewInterface {}\n"),
            ("debug", b"private"),
        ],
    );
    fx.edit(
        &b,
        "web",
        &[
            (
                "src/index.ts",
                b"import { NewInterface } from '../shared/api'\n",
            ),
            ("debug", b"local"),
        ],
    );
    fx.land_on_origin(
        "shared",
        "main",
        &[("upstream.txt", b"upstream\n")],
        "advance target",
    );
    let request = group(vec![
        batch(&a, "shared", fx.checkpoint(&a, "shared").id, &["api.ts"]),
        batch(&b, "web", fx.checkpoint(&b, "web").id, &["src/index.ts"]),
    ]);
    let mut plan = candidates(&fx, &request).unwrap();
    assert!(sib_log(&fx).is_empty());
    assert_eq!(plan.repos[0].diff[0].path, "api.ts");
    assert_eq!(plan.repos[0].diff.len(), 1);
    assert_eq!(plan.repos[1].diff.len(), 1);
    let before = ["shared", "web"].map(|name| world::delivered(&fx, name));
    validate(&fx, &mut plan).unwrap();
    assert_eq!(
        before,
        ["shared", "web"].map(|name| world::delivered(&fx, name))
    );
    assert!(fx.store().publishes().unwrap().is_empty());
    let log = sib_log(&fx);
    assert_eq!(log.lines().count(), 1);
    let dir = PathBuf::from(log.trim());
    assert!(dir.ends_with("web") && !dir.exists(), "{log}");
    let report = strata_publish::strict::group::report(&plan).unwrap();
    assert_eq!(report["rollout_order"], "unverified");
    let rows = &report["repos"];
    assert_eq!(rows[0]["source"], "candidate");
    assert_eq!(rows[0]["checks_ran"], 1);
    assert_eq!(rows[1]["group_checks_ran"], 1);
    assert_eq!(rows[1]["status"], "passed");
    for (i, part) in plan.repos.iter().enumerate() {
        assert_eq!(rows[i]["tree"], part.tree.as_str());
        assert!(
            part.siblings.is_empty(),
            "a participant has no fallback pin"
        );
    }
    // shared's real mandatory check must see the later web candidate too.
    let p = world::publish(&fx, "shared", &plan, &[]).unwrap();
    assert_eq!(p.checks_ran, 1);
    assert_eq!(
        world::commit_tree(&fx, "shared", p.commit.as_str()),
        plan.repos[0].tree.as_str()
    );
    assert_eq!(fs::read(fx.ws(&b, "web").join("debug")).unwrap(), b"local");
}

#[test]
fn validate_group_pins_read_only_siblings_and_detects_a_moved_fill() {
    let mut fx = Fx::with(&["web", "pinned", "other"]);
    fx.cfg_mut("web").check_siblings = vec![fx.rn("pinned"), fx.rn("other")];
    fx.cfg_mut("web").group_checks = vec![
        "test ! -f ../pinned/marker".into(),
        "grep -q current ../other/marker".into(),
    ];
    let s = slim(&fx, &["web", "pinned"]);
    fx.edit(&s, "pinned", &[("marker", b"unselected")]);
    fx.land_on_origin("pinned", "main", &[("marker", b"not this either")], "newer");
    fx.land_on_origin("other", "main", &[("marker", b"current")], "needed");
    fx.edit(&s, "web", &[("src/index.ts", b"web\n")]);
    let g = group(vec![batch(
        &s,
        "web",
        fx.checkpoint(&s, "web").id,
        &["src"],
    )]);
    let mut plan = candidates(&fx, &g).unwrap();
    let before = fx.lock.holds_of("pinned");
    validate(&fx, &mut plan).unwrap();
    assert_eq!(fx.lock.holds_of("pinned"), before);
    let report = strata_publish::strict::group::report(&plan).unwrap();
    let rows = &report["repos"];
    assert_eq!(rows[0]["source"], "main_tip");
    assert_eq!(rows[0]["status"], "read_only");
    assert_eq!(rows[1]["source"], "session_pin");
    assert_eq!(rows[1]["session"], s.as_str());
    assert_eq!(rows[1]["tree"], fx.base_of(&s, "pinned").tree.as_str());
    world::verify(&fx, "web", &plan, &[]).unwrap();
    fx.land_on_origin("other", "main", &[("marker", b"moved again")], "newer");
    let e = world::verify(&fx, "web", &plan, &[]).unwrap_err();
    assert_eq!(world::why(&e), "check_sibling_moved");
    assert!(
        e.detail.unwrap()["fix"]
            .as_str()
            .unwrap()
            .contains("--validate-group")
    );
    assert!(fx.store().publishes().unwrap().is_empty());
}

#[test]
fn validate_group_rejects_missing_or_drifted_sets_and_uses_a_matching_seal() {
    let mut fx = Fx::with(&["web"]);
    fx.sb
        .set_install_script("mkdir -p node_modules && cp bun.lock node_modules/inputs\n");
    let state = fx.sb.state.display().to_string();
    fx.sb.write_program(
        "same-lock",
        &format!("#!/bin/sh\necho run >> '{state}/sib.log'\ncmp -s bun.lock node_modules/inputs\n"),
    );
    fx.cfg_mut("web").group_checks = vec![fx.sb.bin.join("same-lock").display().to_string()];
    let (s, g) = world::edited(&fx, "web", "bun.lock", b"lock v2\n");
    let old = fx.base_of(&s, "web").deps;
    let mut plan = candidates(&fx, &g).unwrap();
    let before = fx.sb.install_count();
    let e = validate(&fx, &mut plan).unwrap_err();
    assert_eq!(
        (e.code, reason(&e).as_str()),
        (Code::Drift, "group_deps_unavailable")
    );
    assert_eq!(world::why(&e), "missing");
    assert_ne!(e.detail.unwrap()["needed"], old.as_str());
    assert!(sib_log(&fx).is_empty());
    assert_eq!(
        fx.sb.install_count(),
        before,
        "validation never installs a candidate"
    );
    let deps = fx.deps_ctx("web");
    let set = strata_deps::build(&deps, &fx.ws(&s, "web"), None).unwrap();
    validate(&fx, &mut plan).unwrap();
    let checked = plan.repos[0].validation.as_ref().unwrap();
    assert_eq!(checked.deps, set.id);
    assert_ne!(checked.deps, old);
    assert_eq!(sib_log(&fx), "run\n");
    // Same files, another install tool. The previous result is unusable.
    fx.sb.set_bun_version("77.123.456");
    let ss = fx.sessions();
    let e = strata_publish::strict::group::recheck(&fx.ctx(&deps, &ss), &plan, &Default::default())
        .unwrap_err();
    assert_eq!(world::why(&e), "drift");
    assert_eq!(sib_log(&fx), "run\n");
    assert!(fx.store().publishes().unwrap().is_empty());
}

#[test]
fn validate_group_stops_at_a_failing_check_and_cleans_the_layout() {
    let mut fx = Fx::with(&["shared", "web"]);
    fx.cfg_mut("shared").checks = vec!["true".into()];
    fx.cfg_mut("web").group_checks = vec!["false".into()];
    let s = slim(&fx, &["shared", "web"]);
    let mut batches = Vec::new();
    for name in ["shared", "web"] {
        fx.edit(&s, name, &[("src/index.ts", b"new\n")]);
        batches.push(batch(&s, name, fx.checkpoint(&s, name).id, &["src"]));
    }
    let mut plan = candidates(&fx, &group(batches)).unwrap();
    let before = ["shared", "web"].map(|name| world::delivered(&fx, name));
    let e = validate(&fx, &mut plan).unwrap_err();
    assert_eq!(e.code, Code::CheckFailed, "{e:?}");
    let d = e.detail.unwrap();
    assert_eq!(d["repo"], "web");
    assert_eq!(d["check_kind"], "group_checks");
    assert_eq!(d["group_validation"]["repos"][0]["status"], "passed");
    assert_eq!(d["group_validation"]["repos"][1]["status"], "failed");
    assert!(plan.repos.iter().all(|p| p.validation.is_none()));
    assert_eq!(
        before,
        ["shared", "web"].map(|name| world::delivered(&fx, name))
    );
    for name in ["shared", "web"] {
        assert_eq!(world::ran(&fx, name, &["commit-tree"]), 0);
    }
}

#[test]
fn validate_group_reports_a_pending_human_confirmation_without_approving_it() {
    let mut fx = Fx::with(&["web"]);
    fx.cfg_mut("web").sync.deps = strata_types::SyncDeps::Confirm;
    fx.cfg_mut("web").group_checks = vec!["false".into()];
    let (s, g) = world::edited(&fx, "web", "src/index.ts", b"client\n");
    let old = fx.base_of(&s, "web");
    let deps = fx.deps_ctx("web");
    let head = fx.land_on_origin("web", "main", &[("bun.lock", b"new inputs\n")], "new lock");
    let head = CommitOid::try_from(head).unwrap();
    let base = fx.sessions().ensure_base(deps.repo, &head).unwrap();
    let q = strata_deps::observe_main(&deps, &base.tree, &head, &fx.store().base_dir(&base))
        .unwrap()
        .expect("main changed dependencies");
    assert_eq!(q.state, strata_deps::ProposalState::Pending);
    let mut plan = candidates(&fx, &g).unwrap();
    let e = validate(&fx, &mut plan).unwrap_err();
    assert_eq!(world::why(&e), "confirmation_required", "{e:?}");
    assert_eq!(e.detail.unwrap()["proposal"], serde_json::json!(q.id));
    assert_eq!(strata_deps::get_proposal(fx.store(), q.id).unwrap(), q);
    assert_eq!(fx.base_of(&s, "web"), old);
    assert!(fx.store().publishes().unwrap().is_empty());
}

#[test]
fn validate_group_refuses_a_check_that_writes_then_restores_an_input() {
    let mut fx = Fx::with(&["web"]);
    fx.sb.write_program("rewrite", "#!/bin/sh\nset -e\ncp src/index.ts \"$TMPDIR/before\"\necho new > src/index.ts\ncp \"$TMPDIR/before\" src/index.ts\n");
    fx.cfg_mut("web").group_checks = vec![fx.sb.bin.join("rewrite").display().to_string()];
    let (s, g) = world::edited(&fx, "web", "src/index.ts", b"hand written\n");
    let mut plan = candidates(&fx, &g).unwrap();
    let before = world::delivered(&fx, "web");
    let e = validate(&fx, &mut plan).unwrap_err();
    assert_eq!(e.code, Code::CheckMutates);
    assert_eq!(reason(&e), "group_input_changed");
    assert_eq!(
        fs::read(fx.ws(&s, "web").join("src/index.ts")).unwrap(),
        b"hand written\n"
    );
    assert_eq!(world::delivered(&fx, "web"), before);
}

#[test]
fn validate_group_refuses_conflicting_check_only_pins() {
    let mut fx = Fx::with(&["shared", "web", "lib"]);
    fx.cfg_mut("web").group_checks = vec!["false".into()];
    fx.cfg_mut("web").check_siblings = vec![fx.rn("lib")];
    let a = slim(&fx, &["shared", "lib"]);
    fx.land_on_origin("lib", "main", &[("marker", b"changed")], "move lib");
    let b = slim(&fx, &["web", "lib"]);
    assert_ne!(fx.base_of(&a, "lib"), fx.base_of(&b, "lib"));
    fx.edit(&a, "shared", &[("api.ts", b"new\n")]);
    fx.edit(&b, "web", &[("src/index.ts", b"web\n")]);
    let g = group(vec![
        batch(&a, "shared", fx.checkpoint(&a, "shared").id, &["api.ts"]),
        batch(&b, "web", fx.checkpoint(&b, "web").id, &["src"]),
    ]);
    let mut plan = candidates(&fx, &g).unwrap();
    let e = validate(&fx, &mut plan).unwrap_err();
    assert_eq!(e.code, Code::Drift);
    assert_eq!(reason(&e), "group_sibling_conflict");
    assert_eq!(e.detail.unwrap()["pins"].as_array().unwrap().len(), 2);
    assert!(fx.store().publishes().unwrap().is_empty());
}

#[test]
fn validate_group_does_not_run_a_second_check_after_install_inputs_change() {
    let mut fx = Fx::with(&["web"]);
    fx.cfg_mut("web").group_checks = vec!["touch patches/new.patch".into(), "false".into()];
    let (s, g) = world::edited(&fx, "web", "src/index.ts", b"client\n");
    let mut plan = candidates(&fx, &g).unwrap();
    let e = validate(&fx, &mut plan).unwrap_err();
    assert_eq!(e.code, Code::CheckMutates, "{e:?}");
    assert_eq!(reason(&e), "group_input_changed");
    let detail = e.detail.unwrap();
    assert_eq!(detail["command"], "touch patches/new.patch");
    assert_eq!(
        detail["group_validation"]["repos"][0]["group_checks_ran"],
        1
    );
    assert!(!fx.ws(&s, "web").join("patches/new.patch").exists());
    assert!(fx.store().publishes().unwrap().is_empty());
}

#[test]
fn validate_group_guards_inputs_during_the_final_mandatory_check_too() {
    let mut fx = Fx::with(&["web"]);
    fx.sb.write_program(
        "late-write",
        r#"#!/bin/sh
case "$PWD" in
  */.strata-publish-*) echo late > bun.lock ;;
esac
exit 0
"#,
    );
    fx.cfg_mut("web").checks = vec![fx.sb.bin.join("late-write").display().to_string()];
    let (s, g) = world::edited(&fx, "web", "src/index.ts", b"web\n");
    let mut plan = candidates(&fx, &g).unwrap();
    validate(&fx, &mut plan).unwrap();
    let before = world::delivered(&fx, "web");
    let e = world::publish(&fx, "web", &plan, &[]).unwrap_err();
    assert_eq!(e.code, Code::CheckMutates, "{e:?}");
    assert_eq!(world::delivered(&fx, "web"), before);
    assert_eq!(
        fs::read(fx.ws(&s, "web").join("bun.lock")).unwrap(),
        b"lock v1\n"
    );
}

#[test]
fn validate_group_holds_the_commands_and_rejects_missing_evidence() {
    let mut fx = Fx::with(&["web"]);
    fx.cfg_mut("web").group_checks = vec!["true".into()];
    let (_, g) = world::edited(&fx, "web", "src/index.ts", b"web\n");
    let mut plan = candidates(&fx, &g).unwrap();
    validate(&fx, &mut plan).unwrap();
    let mut lost = plan.clone();
    lost.repos[0].validation = None;
    assert_eq!(
        world::why(&world::verify(&fx, "web", &lost, &[]).unwrap_err()),
        "config_changed"
    );
    fx.cfg_mut("web").group_checks.clear();
    let e = world::verify(&fx, "web", &plan, &[]).unwrap_err();
    assert_eq!(world::why(&e), "config_changed");
    assert_eq!(e.detail.unwrap()["fields"][0]["key"], "group_checks");
    assert!(fx.store().publishes().unwrap().is_empty());
}

#[test]
fn validate_group_attributes_an_unavailable_fill_to_its_consumer() {
    let mut fx = Fx::with(&["shared", "web", "lib"]);
    fx.cfg_mut("web").group_checks = vec!["false".into()];
    fx.cfg_mut("web").check_siblings = vec![fx.rn("lib")];
    fx.cfg_mut("lib").default_branch = "missing-branch".into();
    let s = slim(&fx, &["shared", "web"]);
    let mut batches = Vec::new();
    for name in ["shared", "web"] {
        fx.edit(&s, name, &[("src/index.ts", b"new\n")]);
        batches.push(batch(&s, name, fx.checkpoint(&s, name).id, &["src"]));
    }
    let mut plan = candidates(&fx, &group(batches)).unwrap();
    let e = validate(&fx, &mut plan).unwrap_err();
    assert_eq!(reason(&e), "siblings_missing");
    let d = e.detail.unwrap();
    assert_eq!(d["repo"], "web");
    assert_eq!(d["missing"][0]["repo"], "lib");
    assert!(fx.store().publishes().unwrap().is_empty());
}
