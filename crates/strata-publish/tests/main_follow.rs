mod support;

use std::time::{Duration, SystemTime};
use strata_publish::{RebaseReport, main_follow, pending};
use strata_store::DepsAutoState;
use strata_types::{CommitOid, DepsChanged, SyncDeps};
use support::*;

fn fx() -> Fx {
    Fx::with(&["tool"])
}
fn advance(f: &Fx, deps: bool) -> CommitOid {
    advance_with(
        f,
        if deps {
            ("bun.lock", b"lock v2\n")
        } else {
            ("src/next.ts", b"next\n")
        },
    )
}
fn advance_with(f: &Fx, file: (&str, &[u8])) -> CommitOid {
    let h = f.sb.commit(&f.main("tool"), &[file], "next");
    f.sb.git(&f.main("tool"), &["push", "-q", "origin", "main"]);
    f.git_of("tool").fetch("origin", "main").unwrap();
    CommitOid::try_from(h).unwrap()
}
fn reconcile(f: &Fx) {
    let d = f.deps_ctx("tool");
    let ss = f.sessions();
    main_follow::reconcile(&f.ctx(&d, &ss)).unwrap();
}
fn pass(
    f: &Fx,
) -> Vec<(
    strata_types::SessionId,
    strata_publish::Result<pending::CatchUp>,
)> {
    let d = f.deps_ctx("tool");
    let ss = f.sessions();
    pending::catch_up(
        &f.ctx(&d, &ss),
        SystemTime::now() + Duration::from_secs(3600),
    )
    .unwrap()
}
#[test]
fn main_move_enrolls_idle_sessions() {
    let f = fx();
    let s = f.new_session(&["tool"]);
    let h = advance(&f, false);
    reconcile(&f);
    let r = f
        .store()
        .rebase_pending_of(&s, &f.rn("tool"))
        .unwrap()
        .unwrap();
    assert_eq!(r.head.as_deref(), Some(h.as_str()));
    assert_eq!(r.source, strata_store::PendingSource::Main);
    assert!(r.to_deps.is_none());
}
#[test]
fn reconcile_enrolls_session_after_scene_clears_same_tip() {
    let f = fx();
    let s = f.new_session(&["tool"]);
    advance(&f, false);
    let ws = f.store().session(&s).unwrap().unwrap().manifest.repos[&f.rn("tool")].clone();
    let n = f
        .store()
        .begin_move(
            &s,
            &f.rn("tool"),
            &ws.base,
            &ws.head,
            &ws.path.with_file_name(".follow-scene"),
            SystemTime::now(),
        )
        .unwrap();
    f.store()
        .set_move_state(
            &s,
            &f.rn("tool"),
            n,
            strata_store::MoveState::Preparing,
            strata_store::MoveState::Swapping,
            Some(&[]),
            SystemTime::now(),
        )
        .unwrap();
    f.store()
        .fail_move(
            &s,
            &f.rn("tool"),
            n,
            &serde_json::json!({"scene":true}),
            SystemTime::now(),
        )
        .unwrap();
    reconcile(&f);
    assert!(
        f.store()
            .rebase_pending_of(&s, &f.rn("tool"))
            .unwrap()
            .is_none()
    );
    f.store()
        .resolve_move(&s, &f.rn("tool"), n, false, SystemTime::now())
        .unwrap();
    reconcile(&f);
    assert!(
        f.store()
            .rebase_pending_of(&s, &f.rn("tool"))
            .unwrap()
            .is_some()
    );
    let existing = row(&f, &s).unwrap();
    f.store()
        .drop_pending(&s, &f.rn("tool"), existing.rev)
        .unwrap();
    let n = f
        .store()
        .begin_move(
            &s,
            &f.rn("tool"),
            &ws.base,
            &ws.head,
            &ws.path.with_file_name(".follow-refused"),
            SystemTime::now(),
        )
        .unwrap();
    f.store()
        .set_move_state(
            &s,
            &f.rn("tool"),
            n,
            strata_store::MoveState::Preparing,
            strata_store::MoveState::Refused,
            None,
            SystemTime::now(),
        )
        .unwrap();
    reconcile(&f);
    assert!(
        row(&f, &s).is_some(),
        "a later pre-swap refusal cannot resurrect the resolved scene"
    );
}
#[test]
fn c2_then_install_ready_then_c3_without_new_main_commit() {
    let f = fx();
    let s = f.new_session(&["tool"]);
    let old = f.base_of(&s, "tool");
    advance(&f, true);
    let first = pass(&f);
    assert!(matches!(
        &first[0].1,
        Ok(pending::CatchUp::Attempted(RebaseReport::Moved {
            deps_pending: Some(_),
            ..
        }))
    ));
    assert_eq!(f.base_of(&s, "tool").deps, old.deps);
    reconcile(&f);
    let row = f
        .store()
        .rebase_pending_of(&s, &f.rn("tool"))
        .unwrap()
        .unwrap();
    assert!(row.to_deps.is_some());
    let d = f.deps_ctx("tool");
    let set = strata_deps::ensure(&d, &f.store().base_dir(&f.base_of(&s, "tool"))).unwrap();
    let out = pass(&f);
    assert!(
        matches!(
            &out[0].1,
            Ok(pending::CatchUp::Attempted(RebaseReport::Moved {
                deps_pending: None,
                ..
            }))
        ),
        "{out:?}"
    );
    assert_eq!(f.base_of(&s, "tool").deps, set.id);
    assert!(
        f.store()
            .rebase_pending_of(&s, &f.rn("tool"))
            .unwrap()
            .is_none()
    );
    assert!(
        f.store()
            .deps_auto_all(Some(&f.rn("tool")))
            .unwrap()
            .iter()
            .any(|a| a.state == DepsAutoState::Applied)
    );
}
#[test]
fn deps_only_row_unsealed_defers_with_backoff() {
    let mut f = fx();
    let s = f.new_session(&["tool"]);
    advance(&f, true);
    pass(&f);
    f.cfg_mut("tool").rebase.quiet_secs = 1;
    for n in 1..=3 {
        let out = pass(&f);
        assert!(
            matches!(&out[0].1,Ok(pending::CatchUp::Attempted(RebaseReport::Deferred{reason,..})) if reason=="waiting_install"),
            "{out:?}"
        );
        let row = f
            .store()
            .rebase_pending_of(&s, &f.rn("tool"))
            .unwrap()
            .unwrap();
        assert_eq!(row.attempts, n);
    }
}
#[test]
fn confirm_repo_never_auto_moves_deps() {
    let mut f = fx();
    f.cfg_mut("tool").sync.deps = SyncDeps::Confirm;
    let s = f.new_session(&["tool"]);
    let old = f.base_of(&s, "tool");
    advance(&f, true);
    pass(&f);
    reconcile(&f);
    assert_eq!(f.base_of(&s, "tool").deps, old.deps);
    assert!(
        f.store()
            .rebase_pending_of(&s, &f.rn("tool"))
            .unwrap()
            .is_none()
    );
}

#[test]
fn confirm_mode_settles_when_no_tracked_session_is_off_target() {
    let mut f = fx();
    f.cfg_mut("tool").sync.deps = SyncDeps::Confirm;
    let s = f.new_session(&["tool"]);
    advance(&f, true);
    let _target = seal_tip(&f);
    reconcile(&f);
    let pending: Vec<_> = strata_deps::open_proposals(f.store(), Some(&f.rn("tool")))
        .unwrap()
        .into_iter()
        .filter(|p| p.state == strata_deps::ProposalState::Pending)
        .collect();
    assert_eq!(
        pending.len(),
        1,
        "expected one Pending while a session is off the target"
    );
    assert!(
        f.store()
            .set_lifecycle(
                &s,
                strata_store::Lifecycle::Active,
                strata_store::Lifecycle::Removing,
                None,
                SystemTime::now(),
            )
            .unwrap()
    );
    assert!(
        f.store()
            .set_lifecycle(
                &s,
                strata_store::Lifecycle::Removing,
                strata_store::Lifecycle::Removed,
                None,
                SystemTime::now(),
            )
            .unwrap()
    );
    let d = f.deps_ctx("tool");
    main_follow::settle_auto(&d).unwrap();
    let after = strata_deps::get_proposal(f.store(), pending[0].id).unwrap();
    assert_eq!(after.state, strata_deps::ProposalState::Applied);

    let mut f = fx();
    f.cfg_mut("tool").sync.deps = SyncDeps::Confirm;
    let s = f.new_session(&["tool"]);
    let old = f.base_of(&s, "tool");
    advance(&f, true);
    reconcile(&f);
    let d = f.deps_ctx("tool");
    main_follow::settle_auto(&d).unwrap();
    assert_eq!(f.base_of(&s, "tool").deps, old.deps);
    assert!(
        strata_deps::open_proposals(f.store(), Some(&f.rn("tool")))
            .unwrap()
            .iter()
            .any(|p| p.state == strata_deps::ProposalState::Pending),
        "a live session still off the target must keep the proposal Pending"
    );
}

fn row(f: &Fx, s: &strata_types::SessionId) -> Option<strata_store::RebasePending> {
    f.store().rebase_pending_of(s, &f.rn("tool")).unwrap()
}
fn seal_tip(f: &Fx) -> strata_types::DepsSetId {
    let d = f.deps_ctx("tool");
    let p = main_follow::prepare(&d).unwrap().unwrap();
    let tmp = main_follow::TempTree::new(&f.root()).unwrap();
    f.git_of("tool").export_tree(&p.tree, &tmp.path()).unwrap();
    strata_deps::ensure(&d, &tmp.path()).unwrap().id
}
#[test]
fn retarget_keeps_open_files_backoff() {
    let f = fx();
    let s = f.new_session(&["tool"]);
    advance(&f, false);
    reconcile(&f);
    let r = row(&f, &s).unwrap();
    f.store()
        .defer_pending(
            &s,
            &f.rn("tool"),
            r.rev,
            "open_files",
            &serde_json::json!({"held":true}),
            SystemTime::now(),
        )
        .unwrap();
    let before = row(&f, &s).unwrap();
    let h = advance(&f, true);
    reconcile(&f);
    let after = row(&f, &s).unwrap();
    assert_eq!(after.head.as_deref(), Some(h.as_str()));
    assert_eq!(
        (after.attempts, after.last_at, after.reason),
        (before.attempts, before.last_at, before.reason)
    );
    assert_eq!(after.from_tree, f.base_of(&s, "tool").tree.as_str());
    assert_eq!(after.from_deps, f.base_of(&s, "tool").deps.as_str());
}
#[test]
fn deps_only_row_retargeted_to_newer_main_clears_to_deps() {
    let f = fx();
    let s = f.new_session(&["tool"]);
    advance(&f, true);
    pass(&f);
    reconcile(&f);
    assert!(row(&f, &s).unwrap().to_deps.is_some());
    let h = advance(&f, false);
    reconcile(&f);
    let r = row(&f, &s).unwrap();
    assert_eq!(r.head.as_deref(), Some(h.as_str()));
    assert!(r.to_deps.is_none());
}
#[test]
fn key_cache_includes_toolchain_identity() {
    let f = fx();
    let s = f.new_session(&["tool"]);
    advance(&f, true);
    pass(&f);
    reconcile(&f);
    let a = row(&f, &s).unwrap();
    f.sb.set_bun_version("1.3.9");
    reconcile(&f);
    let b = row(&f, &s).unwrap();
    assert_ne!(a.to_deps, b.to_deps);
    assert!(b.rev > a.rev);
    assert_eq!(b.attempts, 0);
    let p = strata_deps::open_proposals(f.store(), Some(&f.rn("tool")))
        .unwrap()
        .into_iter()
        .find(|p| p.state == strata_deps::ProposalState::Pending)
        .unwrap();
    assert_eq!(b.to_deps, Some(p.to));
    assert_eq!(a.tree, b.tree);
}
#[test]
fn deps_only_row_follows_replaced_proposal_same_tree() {
    let f = fx();
    let s = f.new_session(&["tool"]);
    advance(&f, true);
    pass(&f);
    reconcile(&f);
    let d = f.deps_ctx("tool");
    let old = strata_deps::open_proposals(f.store(), Some(d.repo))
        .unwrap()
        .into_iter()
        .find(|p| p.state == strata_deps::ProposalState::Pending)
        .unwrap();
    f.sb.set_bun_version("1.3.10");
    let dir = f.store().base_dir(&f.base_of(&s, "tool"));
    let target = strata_deps::ensure_target(&d, old.id, &dir).unwrap();
    let strata_deps::Target::Replaced { replacement, .. } = target else {
        panic!("{target:?}")
    };
    reconcile(&f);
    assert_eq!(row(&f, &s).unwrap().to_deps, Some(replacement.to));
}
#[test]
fn deps_only_never_takes_c2() {
    let f = fx();
    let s = f.new_session(&["tool"]);
    advance(&f, true);
    pass(&f);
    let base = f.base_of(&s, "tool");
    for _ in 0..3 {
        let out = pass(&f);
        assert!(matches!(
            &out[0].1,
            Ok(pending::CatchUp::Attempted(RebaseReport::Deferred { .. }))
        ));
        assert_eq!(f.base_of(&s, "tool"), base);
    }
}
#[test]
fn already_based_keeps_row_with_unmet_to_deps() {
    let f = fx();
    let s = f.new_session(&["tool"]);
    advance(&f, true);
    pass(&f);
    pass(&f);
    assert!(row(&f, &s).unwrap().to_deps.is_some());
    assert_eq!(row(&f, &s).unwrap().attempts, 1);
}
#[test]
fn deps_only_unsealed_records_propose_main() {
    let f = fx();
    let s = f.new_session(&["tool"]);
    advance(&f, true);
    pass(&f);
    reconcile(&f);
    let p = strata_deps::open_proposals(f.store(), Some(&f.rn("tool")))
        .unwrap()
        .into_iter()
        .find(|p| p.state == strata_deps::ProposalState::Pending)
        .unwrap();
    f.store()
        .decide_proposal(
            p.id,
            strata_store::ProposalDecision::Applied,
            SystemTime::now(),
        )
        .unwrap();
    let d = f.deps_ctx("tool");
    let ss = f.sessions();
    let ctx = f.ctx(&d, &ss);
    let out = pending::attempt(
        &ctx,
        &row(&f, &s).unwrap(),
        strata_publish::MovePolicy::Auto,
    )
    .unwrap();
    assert!(matches!(&out,Some(RebaseReport::Deferred{reason,..}) if reason=="waiting_install"), "{out:?}");
    assert!(
        strata_deps::open_proposals(f.store(), Some(d.repo))
            .unwrap()
            .iter()
            .any(|p| p.state == strata_deps::ProposalState::Pending)
    );
}
#[test]
fn deps_only_row_dropped_on_install_failed_confirm_or_drift() {
    for mode in ["failed", "confirm", "drift"] {
        let mut f = fx();
        let s = f.new_session(&["tool"]);
        advance(&f, true);
        pass(&f);
        reconcile(&f);
        match mode {
            "failed" => {
                let p = strata_deps::open_proposals(f.store(), Some(&f.rn("tool")))
                    .unwrap()
                    .into_iter()
                    .find(|p| p.state == strata_deps::ProposalState::Pending)
                    .unwrap();
                f.store()
                    .set_deps_auto(p.id, DepsAutoState::InstallFailed, None, SystemTime::now())
                    .unwrap();
            }
            "confirm" => f.cfg_mut("tool").sync.deps = SyncDeps::Confirm,
            _ => f.edit(&s, "tool", &[("bun.lock", b"own inputs\n")]),
        }
        for _ in 0..3 {
            pass(&f);
            assert!(row(&f, &s).is_none(), "{mode}");
        }
    }
}
#[test]
fn c3_full_move_when_set_sealed_and_apply() {
    let f = fx();
    let s = f.new_session(&["tool"]);
    advance(&f, true);
    let set = seal_tip(&f);
    let out = pass(&f);
    assert!(
        matches!(
            &out[0].1,
            Ok(pending::CatchUp::Attempted(RebaseReport::Moved {
                deps_pending: None,
                ..
            }))
        ),
        "{out:?}"
    );
    assert_eq!(f.base_of(&s, "tool").deps, set);
}
#[test]
fn c3_builds_base_before_gates() {
    let f = fx();
    let s = f.new_session(&["tool"]);
    let old = f.base_of(&s, "tool");
    advance(&f, true);
    let set = seal_tip(&f);
    let p = main_follow::prepare(&f.deps_ctx("tool")).unwrap().unwrap();
    let throwaway = strata_types::BaseGen {
        repo: f.rn("tool"),
        tree: p.tree.clone(),
        deps: old.deps,
    };
    assert!(!f.store().has_base_gen(&throwaway).unwrap());
    pass(&f);
    assert_eq!(f.base_of(&s, "tool").deps, set);
    assert!(!f.store().has_base_gen(&throwaway).unwrap());
}
#[test]
fn c3_uses_rollout_classifier_not_status_drift() {
    let f = fx();
    let s = f.new_session(&["tool"]);
    advance(&f, true);
    pass(&f);
    let d = f.deps_ctx("tool");
    let w = f.store().session(&s).unwrap().unwrap().manifest.repos[&f.rn("tool")].clone();
    let pinned = strata_deps::find_set(f.store(), d.repo, &w.base.deps)
        .unwrap()
        .unwrap();
    assert!(
        strata_deps::drift(d.cfg, d.git, &w.path, &pinned)
            .unwrap()
            .is_some()
    );
    let set = seal_tip(&f);
    pass(&f);
    assert_eq!(f.base_of(&s, "tool").deps, set);
}
#[test]
fn c3_falls_back_to_c2_while_installing() {
    let f = fx();
    let s = f.new_session(&["tool"]);
    let old = f.base_of(&s, "tool");
    advance(&f, true);
    reconcile(&f);
    let p = strata_deps::open_proposals(f.store(), Some(&f.rn("tool")))
        .unwrap()
        .into_iter()
        .find(|p| p.state == strata_deps::ProposalState::Pending)
        .unwrap();
    f.store()
        .set_deps_auto(p.id, DepsAutoState::Installing, None, SystemTime::now())
        .unwrap();
    pass(&f);
    assert_eq!(f.base_of(&s, "tool").deps, old.deps);
    let out = pass(&f);
    assert!(
        matches!(&out[0].1,Ok(pending::CatchUp::Attempted(RebaseReport::Deferred{reason,..})) if reason=="installing")
    );
}
#[test]
fn apply_repo_skips_t2_prewarm() {
    let mut f = fx();
    f.cfg_mut("tool").rebase.deps_changed = strata_types::DepsChanged::Wait;
    let s = f.new_session(&["tool"]);
    let before = f.sb.install_count();
    let base = f.base_of(&s, "tool");
    advance(&f, true);
    let out = pass(&f);
    assert!(matches!(
        &out[0].1,
        Ok(pending::CatchUp::Attempted(RebaseReport::Waiting { .. }))
    ));
    assert_eq!(f.sb.install_count(), before);
    assert_eq!(base, f.base_of(&s, "tool"));
}
#[test]
fn split_branch_repo_not_followed_no_stale_loop() {
    let mut f = fx();
    let s = f.new_session(&["tool"]);
    advance(&f, false);
    f.cfg_mut("tool").publish.branch = "release".into();
    for _ in 0..3 {
        assert!(pass(&f).is_empty());
        assert!(row(&f, &s).is_none());
    }
}
#[test]
fn enroll_skips_untracked_scene_and_follow_main_off() {
    let mut f = fx();
    let s = f.new_session(&["tool"]);
    advance(&f, false);
    f.cfg_mut("tool").sync.follow_main = Some(false);
    f.cfg_mut("tool").sync.deps = SyncDeps::Confirm;
    reconcile(&f);
    assert!(row(&f, &s).is_none());
    // A scene is independently covered by the real failed move fixture above.
}
#[test]
fn reconcile_replaces_discarded_stale_target_same_pass() {
    let f = fx();
    let s = f.new_session(&["tool"]);
    let initial = f.sb.head(&f.main("tool"));
    let old = advance(&f, false);
    reconcile(&f);
    f.sb.git(&f.main("tool"), &["reset", "--hard", &initial]);
    let fork = f.sb.commit(&f.main("tool"), &[("other", b"fork")], "fork");
    f.sb.git(&f.main("tool"), &["push", "--force", "origin", "main"]);
    f.git_of("tool").fetch("origin", "main").unwrap();
    assert_ne!(old.as_str(), fork);
    let out = pass(&f);
    assert!(
        matches!(
            &out[0].1,
            Ok(pending::CatchUp::Attempted(RebaseReport::Moved { .. }))
        ),
        "{out:?}"
    );
    assert_eq!(
        f.store().session(&s).unwrap().unwrap().manifest.repos[&f.rn("tool")]
            .head
            .as_str(),
        fork
    );
}
#[test]
fn deps_only_enrolled_from_deps_main_after_settle() {
    let f = fx();
    let s = f.new_session(&["tool"]);
    let head = advance(&f, true);
    pass(&f);
    let p = strata_deps::open_proposals(f.store(), Some(&f.rn("tool")))
        .unwrap()
        .into_iter()
        .find(|p| p.state == strata_deps::ProposalState::Pending)
        .unwrap();
    f.store()
        .decide_proposal(
            p.id,
            strata_store::ProposalDecision::Applied,
            SystemTime::now(),
        )
        .unwrap();
    reconcile(&f);
    assert!(row(&f, &s).unwrap().to_deps.is_some());
    assert!(
        strata_deps::open_proposals(f.store(), Some(&f.rn("tool")))
            .unwrap()
            .iter()
            .any(|q| q.state == strata_deps::ProposalState::Pending
                && Some(&q.to) == row(&f, &s).unwrap().to_deps.as_ref()
                && q.from_head.as_ref() == Some(&head))
    );
}

fn copy_session(
    f: &Fx,
    s: &strata_types::SessionId,
    name: &str,
    tracked: bool,
    unknown: bool,
) -> strata_types::SessionId {
    copy_session_with(f, s, name, unknown, |w| w.tracked = tracked)
}
fn copy_session_with(
    f: &Fx,
    s: &strata_types::SessionId,
    name: &str,
    unknown: bool,
    change: impl Fn(&mut strata_types::WorkspaceState),
) -> strata_types::SessionId {
    let mut m = f.store().session(s).unwrap().unwrap().manifest;
    m.id = strata_types::SessionId::try_from(name.to_owned()).unwrap();
    m.root = m.root.with_file_name(name);
    for (repo, w) in &mut m.repos {
        w.path = m.root.join(repo.as_str());
        change(w);
    }
    f.store().create_session(&m, SystemTime::now()).unwrap();
    let next = if unknown {
        strata_store::Lifecycle::Unknown
    } else {
        strata_store::Lifecycle::Active
    };
    let scene = unknown.then(|| serde_json::json!({"failed":"creation"}));
    f.store()
        .set_lifecycle(
            &m.id,
            strata_store::Lifecycle::Creating,
            next,
            scene.as_ref(),
            SystemTime::now(),
        )
        .unwrap();
    m.id
}
#[test]
fn settle_counts_unknown_sessions() {
    let f = fx();
    let s = f.new_session(&["tool"]);
    let unknown = copy_session(&f, &s, "s-unknownx", true, true);
    advance(&f, true);
    seal_tip(&f);
    pass(&f);
    let p = strata_deps::open_proposals(f.store(), Some(&f.rn("tool")))
        .unwrap()
        .into_iter()
        .find(|p| p.state == strata_deps::ProposalState::Pending)
        .unwrap();
    assert_eq!(f.base_of(&s, "tool").deps, p.to);
    assert_ne!(f.base_of(&unknown, "tool").deps, p.to);
    assert_ne!(
        f.store().deps_auto(p.id).unwrap().unwrap().state,
        DepsAutoState::Applied
    );
}
#[test]
fn enroll_skips_untracked_workspace() {
    let f = fx();
    let s = f.new_session(&["tool"]);
    let untracked = copy_session(&f, &s, "s-untrackx", false, false);
    advance(&f, false);
    reconcile(&f);
    assert!(row(&f, &s).is_some());
    assert!(row(&f, &untracked).is_none());
}
#[test]
fn all_sessions_follow_in_one_store_write() {
    let f = fx();
    let s = f.new_session(&["tool"]);
    let all = [
        s.clone(),
        copy_session(&f, &s, "s-secondxx", true, false),
        copy_session(&f, &s, "s-thirdxxx", true, false),
    ];
    advance(&f, false);
    reconcile(&f);
    // The commits of a pass that finds `gone` without a row.
    let commits = |gone: &[strata_types::SessionId]| {
        for s in gone {
            let rev = row(&f, s).unwrap().rev;
            assert!(f.store().drop_pending(s, &f.rn("tool"), rev).unwrap());
        }
        let before = f.store().sync_counts().wal_full;
        reconcile(&f);
        let made = f.store().sync_counts().wal_full - before;
        assert!(all.iter().all(|s| row(&f, s).is_some()));
        made
    };
    let none = commits(&[]);
    assert_eq!(commits(&all[..1]), none + 1);
    assert_eq!(commits(&all), none + 1);
}
#[test]
fn a_session_that_fails_takes_nothing_from_those_before_it() {
    let f = fx();
    let s = f.new_session(&["tool"]);
    let broken = copy_session_with(&f, &s, "s-brokenxx", false, |w| {
        w.head = CommitOid::try_from("9".repeat(40)).unwrap();
    });
    advance(&f, false);
    let d = f.deps_ctx("tool");
    let ss = f.sessions();
    assert!(main_follow::reconcile(&f.ctx(&d, &ss)).is_err());
    assert!(row(&f, &s).is_some());
    assert!(row(&f, &broken).is_none());
}
#[test]
fn c2_consumes_row_and_next_reconcile_adds_deps_only() {
    let f = fx();
    let s = f.new_session(&["tool"]);
    advance(&f, true);
    let out = pass(&f);
    assert!(matches!(
        &out[0].1,
        Ok(pending::CatchUp::Attempted(RebaseReport::Moved { .. }))
    ));
    assert!(row(&f, &s).is_none());
    reconcile(&f);
    let r = row(&f, &s).unwrap();
    assert!(r.to_deps.is_some());
    assert_eq!(r.attempts, 0);
}
#[test]
fn own_change_gets_source_only_and_no_deps_only_row() {
    let f = fx();
    let s = f.new_session(&["tool"]);
    let d = f.deps_ctx("tool");
    let old = f.base_of(&s, "tool");
    f.edit(
        &s,
        "tool",
        &[(
            "package.json",
            br#"{"name":"tool","dependencies":{"mine":"1"}}"#,
        )],
    );
    let (inputs, to) = strata_deps::key_of(&d, &f.ws(&s, "tool")).unwrap();
    let from_inputs = strata_deps::find_set(f.store(), d.repo, &old.deps)
        .unwrap()
        .unwrap()
        .inputs_hash;
    f.lock_write(d.repo, || {
        strata_deps::propose(
            &d,
            strata_deps::ProposeArgs {
                origin: strata_deps::ProposalOrigin::Session { session: s.clone() },
                from: old.deps.clone(),
                from_inputs: from_inputs.clone(),
                from_head: None,
                to: to.clone(),
                to_inputs: inputs.clone(),
                tree: None,
                head: None,
            },
        )
        .unwrap();
    })
    .unwrap();
    advance(&f, true);
    seal_tip(&f);
    let out = pass(&f);
    assert!(
        matches!(
            &out[0].1,
            Ok(pending::CatchUp::Attempted(RebaseReport::Moved {
                deps_pending: Some(_),
                ..
            }))
        ),
        "{out:?}"
    );
    assert_eq!(f.base_of(&s, "tool").deps, old.deps);
    for _ in 0..3 {
        reconcile(&f);
        assert!(row(&f, &s).is_none());
    }
}
struct Held(std::process::Child);
impl Drop for Held {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
#[test]
fn c3_defers_on_open_deps_dir() {
    let f = fx();
    let s = f.new_session(&["tool"]);
    advance(&f, true);
    seal_tip(&f);
    let holder = Held(
        std::process::Command::new("/bin/sleep")
            .arg("300")
            .current_dir(f.ws(&s, "tool").join("node_modules"))
            .spawn()
            .unwrap(),
    );
    std::thread::sleep(Duration::from_millis(100));
    let out = pass(&f);
    assert!(
        matches!(&out[0].1,Ok(pending::CatchUp::Attempted(RebaseReport::Deferred{reason,..})) if reason=="open_files"),
        "{out:?}"
    );
    drop(holder);
    let out = pass(&f);
    assert!(
        matches!(
            &out[0].1,
            Ok(pending::CatchUp::Attempted(RebaseReport::Moved { .. }))
        ),
        "{out:?}"
    );
}
fn chain_session(f: &Fx) -> (strata_types::SessionId, CommitOid) {
    let old = CommitOid::try_from(f.sb.head(&f.main("tool"))).unwrap();
    f.git_of("tool").fetch("origin", "main").unwrap();
    let top = CommitOid::try_from(f.sb.commit(
        &f.main("tool"),
        &[("base-only", b"must survive")],
        "local",
    ))
    .unwrap();
    f.git_of("tool")
        .ref_transaction(&[
            strata_gitio::RefUpdate::set("refs/strata/anchor/main", old.clone(), None),
            strata_gitio::RefUpdate::set("refs/strata/publish/main", top, None),
        ])
        .unwrap();
    let s = f.new_session(&["tool"]);
    f.sb.git(
        &f.main("tool"),
        &["update-ref", "-d", "refs/strata/publish/main"],
    );
    (s, old)
}
#[test]
fn diverged_head_not_enrolled_and_reported_with_base_only() {
    let f = fx();
    let (s, old) = chain_session(&f);
    f.sb.git(&f.main("tool"), &["reset", "--hard", old.as_str()]);
    advance(&f, true);
    for _ in 0..3 {
        reconcile(&f);
        assert!(row(&f, &s).is_none());
    }
    assert_eq!(
        std::fs::read(f.ws(&s, "tool").join("base-only")).unwrap(),
        b"must survive"
    );
}
#[test]
fn ahead_only_is_not_diverged() {
    let f = fx();
    let (s, old) = chain_session(&f);
    reconcile(&f);
    assert!(row(&f, &s).is_none());
    let ws = f.store().session(&s).unwrap().unwrap().manifest.repos[&f.rn("tool")].clone();
    assert!(f.git_of("tool").is_ancestor(&old, &ws.head).unwrap());
}
#[test]
fn enroll_insert_only_keeps_descendant() {
    let f = fx();
    let s = f.new_session(&["tool"]);
    let a = advance(&f, false);
    let b = advance(&f, true);
    reconcile(&f);
    f.git_of("tool")
        .ref_transaction(&[strata_gitio::RefUpdate::set(
            "refs/strata/remotes/origin/main",
            a,
            Some(b.clone()),
        )])
        .unwrap();
    reconcile(&f);
    assert_eq!(row(&f, &s).unwrap().head.as_deref(), Some(b.as_str()));
}
fn published_row(f: &mut Fx) -> (strata_types::SessionId, CommitOid) {
    f.cfg_mut("tool").rebase.quiet_secs = 120;
    let s = f.new_session(&["tool"]);
    f.edit(&s, "tool", &[("published", b"work")]);
    let c = f.checkpoint(&s, "tool");
    let d = f.deps_ctx("tool");
    let ss = f.sessions();
    let p = strata_publish::publish(
        &f.ctx(&d, &ss),
        &group(vec![batch(&s, "tool", c.id, &["published"])]),
        None,
    )
    .unwrap();
    assert_eq!(
        row(f, &s).unwrap().source,
        strata_store::PendingSource::Publish
    );
    (s, p.commit)
}
#[test]
fn publish_row_retargeted_to_main_tip_one_move() {
    let mut f = fx();
    let (s, h) = published_row(&mut f);
    f.sb.git(&f.main("tool"), &["reset", "--hard", h.as_str()]);
    let target = advance(&f, false);
    reconcile(&f);
    assert_eq!(row(&f, &s).unwrap().head.as_deref(), Some(target.as_str()));
    f.cfg_mut("tool").rebase.quiet_secs = 0;
    let out = pass(&f);
    assert_eq!(out.len(), 1);
    assert!(row(&f, &s).is_none());
}
#[test]
fn unpushed_publish_row_not_retargeted() {
    let mut f = fx();
    let (s, h) = published_row(&mut f);
    let r = row(&f, &s).unwrap();
    f.store()
        .set_pending_reason(&s, &f.rn("tool"), r.rev, "publish_unfinished")
        .unwrap();
    f.sb.git(&f.main("tool"), &["reset", "--hard", h.as_str()]);
    advance(&f, false);
    reconcile(&f);
    assert_eq!(row(&f, &s).unwrap().head.as_deref(), Some(h.as_str()));
}

#[test]
fn main_key_matches_canonical_checkout_conversions() {
    let f = fx();
    let s = f.new_session(&["tool"]);
    f.sb.commit(
        &f.main("tool"),
        &[(".gitattributes", b"bun.lock text eol=crlf\n")],
        "checkout conversion",
    );
    f.sb.git(&f.main("tool"), &["push", "-q", "origin", "main"]);
    f.git_of("tool").fetch("origin", "main").unwrap();
    let d = f.deps_ctx("tool");
    let p = main_follow::prepare(&d).unwrap().unwrap();
    let tmp = main_follow::TempTree::new(&f.root()).unwrap();
    d.git.export_tree(&p.tree, &tmp.path()).unwrap();
    assert!(
        std::fs::read(tmp.path().join("bun.lock"))
            .unwrap()
            .windows(2)
            .any(|w| w == b"\r\n")
    );
    assert_eq!(p.deps, strata_deps::key_of(&d, &tmp.path()).unwrap().1);
    reconcile(&f);
    assert!(row(&f, &s).is_some());
}

#[test]
fn parked_base_does_not_keep_a_dependency_proposal_pending() {
    let f=fx(); let normal=f.new_session(&["tool"]); let initial=f.sb.head(&f.main("tool"));
    let c=f.sb.commit(&f.main("tool"),&[("only-c",b"C")],"local C");
    let s=f.sessions().new_at(None,&[repo_name("tool")],strata_session::Layout::Only,None,&std::collections::BTreeMap::from([(repo_name("tool"),c.clone())])).unwrap().manifest.id;
    f.sb.git(&f.main("tool"),&["reset","--hard",&initial]);
    advance(&f,true); let target=seal_tip(&f); pass(&f);
    assert_eq!(f.base_of(&normal,"tool").deps,target);
    assert_ne!(f.base_of(&s,"tool").deps,target);
    assert_eq!(f.store().session(&s).unwrap().unwrap().manifest.repos[&repo_name("tool")].head.as_str(),c);
    let d=f.deps_ctx("tool"); main_follow::settle_auto(&d).unwrap();
    assert!(!strata_deps::open_proposals(f.store(),Some(&repo_name("tool"))).unwrap().iter().any(|p|p.state==strata_deps::ProposalState::Pending && p.to==target));
}

#[test]
fn a_workspace_on_the_previous_main_tip_still_needs_the_set_after_a_rewrite() {
    let f = fx();
    let (s, initial) = chain_session(&f);
    let repo = f.rn("tool");
    let ws = f.store().session(&s).unwrap().unwrap().manifest.repos[&repo].clone();
    f.sb.git(&f.main("tool"), &["reset", "--hard", initial.as_str()]);
    let tip = advance(&f, true);
    assert!(!f.git_of("tool").is_ancestor(&ws.head, &tip).unwrap());
    reconcile(&f);
    let p = the_pending(&f);
    assert_eq!(p.from_head, Some(ws.head));
    assert_eq!(seal_tip(&f), p.to);
    reconcile(&f);
    assert!(
        row(&f, &s).is_none(),
        "no automatic main move across histories"
    );
    assert_eq!(the_pending(&f), p);
    assert_eq!(
        f.store().deps_auto(p.id).unwrap().unwrap().state,
        DepsAutoState::Ready
    );
}

/// A replay replaces the commit under the session. Its old head is outside
/// main's history, but the session still has a move to the copy on main.
#[test]
fn a_replay_keeps_the_same_proposal_pending_until_the_session_moves() {
    for mode in [SyncDeps::Apply, SyncDeps::Confirm] {
        let mut f = fx();
        f.cfg_mut("tool").sync.deps = mode;
        f.cfg_mut("tool").rebase.deps_changed = DepsChanged::Wait;
        let (s, initial) = chain_session(&f);
        let repo = f.rn("tool");
        let old = f.store().session(&s).unwrap().unwrap().manifest.repos[&repo].clone();
        f.sb.git(&f.main("tool"), &["reset", "--hard", initial.as_str()]);
        // The last observation before the deps change is on the new line,
        // so only the replay row identifies this session as a consumer.
        let previous = advance(&f, false);
        reconcile(&f);
        advance(&f, true);
        let copy = advance_with(&f, ("base-only", b"must survive"));
        let (d, ss) = (f.deps_ctx("tool"), f.sessions());
        assert!(!d.git.is_ancestor(&old.head, &copy).unwrap());
        let ctx = f.ctx(&d, &ss);
        let sc = pending::Scope::of(&ctx);
        let plans = pending::plan_replay(
            sc,
            &[(old.head.clone(), copy.clone())],
            &[(s.clone(), old.head)],
        )
        .unwrap();
        set_chain(&f, copy.as_str(), copy.as_str());
        pending::adopt_replay(sc, &plans);
        assert_eq!(
            row(&f, &s).unwrap().source,
            strata_store::PendingSource::Replay
        );
        reconcile(&f);
        let p = the_pending(&f);
        assert_eq!(p.head.as_ref(), Some(&copy));
        assert_eq!(p.from_head.as_ref(), Some(&previous));
        assert_eq!(seal_tip(&f), p.to);
        assert_ne!(old.base.deps, p.to);
        let filed = proposals(&f);
        reconcile(&f);
        assert_eq!(
            proposals(&f),
            filed,
            "{mode:?}: the copy still needs its set"
        );
        let out = pass(&f);
        if mode == SyncDeps::Confirm {
            assert!(
                matches!(&out[0].1, Ok(pending::CatchUp::Attempted(RebaseReport::Waiting {
                    proposal
                })) if proposal.id == p.id),
                "{out:?}"
            );
            assert_eq!(proposals(&f), filed);
        } else {
            assert_eq!(f.base_of(&s, "tool").deps, p.to, "{out:?}");
            assert_eq!(proposals(&f).len(), filed.len());
            assert_eq!(
                strata_deps::get_proposal(f.store(), p.id).unwrap().state,
                strata_deps::ProposalState::Applied
            );
            assert_eq!(
                f.store().deps_auto(p.id).unwrap().unwrap().state,
                DepsAutoState::Applied
            );
        }
    }
}

#[test]
fn main_target_that_would_drop_a_parked_base_is_discarded() {
    let f = fx();
    let repo = repo_name("tool");
    let main = f.main("tool");
    let initial = f.sb.head(&main);
    let local =
        f.sb.commit(&main, &[("only-local", b"keep")], "parked base");
    let session = f
        .sessions()
        .new_at(
            None,
            std::slice::from_ref(&repo),
            strata_session::Layout::Only,
            None,
            &std::collections::BTreeMap::from([(repo.clone(), local.clone())]),
        )
        .unwrap()
        .manifest
        .id;
    f.sb.git(&main, &["reset", "--hard", &initial]);
    let target = advance(&f, false);
    let ws = f.store().session(&session).unwrap().unwrap().manifest.repos[&repo].clone();
    f.store()
        .enroll_main(
            &session,
            &repo,
            &ws.base,
            &target,
            &f.git_of("tool").tree_of(&target).unwrap(),
            None,
            SystemTime::now(),
        )
        .unwrap();
    let result = pass(&f);
    assert!(
        result.iter().any(|(s, result)| s == &session
            && matches!(result, Ok(pending::CatchUp::Dropped(reason)) if reason == "base_ahead")),
        "{result:?}"
    );
    assert!(row(&f, &session).is_none());
    assert_eq!(
        f.store().session(&session).unwrap().unwrap().manifest.repos[&repo]
            .head
            .as_str(),
        local
    );
    assert!(f.store().move_intents(&session).unwrap().is_empty());
}

#[test]
fn parked_local_base_follows_when_origin_contains_its_child() {
    let f = fx();
    let c = f.sb.commit(&f.main("tool"), &[("only-c", b"C")], "local C");
    let s = f
        .sessions()
        .new_at(
            None,
            &[repo_name("tool")],
            strata_session::Layout::Only,
            None,
            &std::collections::BTreeMap::from([(repo_name("tool"), c)]),
        )
        .unwrap()
        .manifest
        .id;
    let d = advance(&f, false);
    reconcile(&f);
    assert!(row(&f,&s).is_some(), "the parked base becomes eligible once origin contains it");
    pass(&f);
    assert_eq!(f.store().session(&s).unwrap().unwrap().manifest.repos[&repo_name("tool")].head,d);
    assert_eq!(std::fs::read(f.ws(&s,"tool").join("only-c")).unwrap(),b"C");
}

// ---- a target that main has left ----

fn proposals(f: &Fx) -> Vec<strata_deps::Proposal> {
    let all = f.store().proposals(Some(&f.rn("tool")), false).unwrap();
    all.iter()
        .map(|p| strata_deps::get_proposal(f.store(), p.id).unwrap())
        .collect()
}
fn the_pending(f: &Fx) -> strata_deps::Proposal {
    let open = proposals(f).into_iter();
    let mut open = open.filter(|p| p.state == strata_deps::ProposalState::Pending);
    let p = open.next().expect("a Pending");
    assert_eq!(open.next(), None);
    p
}
/// The last move of `s` stopped half way: main-follow leaves its row alone
/// from now on, and T2 goes on trying it.
fn stop_a_move(f: &Fx, s: &strata_types::SessionId) {
    use strata_store::MoveState::{Preparing, Swapping};
    let (repo, now) = (f.rn("tool"), SystemTime::now());
    let ws = f.store().session(s).unwrap().unwrap().manifest.repos[&repo].clone();
    let staging = ws.path.with_file_name(".stopped");
    let n = f
        .store()
        .begin_move(s, &repo, &ws.base, &ws.head, &staging, now)
        .unwrap();
    let swapping = f
        .store()
        .set_move_state(s, &repo, n, Preparing, Swapping, Some(&[]), now)
        .unwrap();
    assert!(swapping);
    f.store()
        .fail_move(s, &repo, n, &serde_json::json!({ "scene": true }), now)
        .unwrap();
}
/// Main goes on to a third deps set, and its record with it. Returns the tip
/// and the proposal that main's observation filed for it.
fn main_goes_on(f: &Fx) -> (CommitOid, strata_deps::Proposal) {
    let tip = advance_with(f, ("bun.lock", b"lock v3\n"));
    let d = f.deps_ctx("tool");
    let p = main_follow::prepare(&d).unwrap().unwrap();
    let tmp = main_follow::TempTree::new(&f.root()).unwrap();
    d.git.export_tree(&p.tree, &tmp.path()).unwrap();
    let own = strata_deps::observe_main(&d, &p.tree, &p.head, &tmp.path())
        .unwrap()
        .expect("the tip's proposal");
    assert_eq!((own.head.as_ref(), &own.to), (Some(&tip), &p.deps));
    assert_eq!(the_pending(f), own);
    (tip, own)
}

fn set_chain(f: &Fx, top: &str, anchor: &str) {
    for (kind, oid) in [("publish", top), ("anchor", anchor)] {
        let name = format!("refs/strata/{kind}/main");
        f.sb.git(&f.main("tool"), &["update-ref", &name, oid]);
    }
}
/// A publish with a new lock on the chain, for origin to refuse: the commit is
/// main's tip until origin has another one.
fn publish_unpushed(f: &Fx) -> CommitOid {
    let main = f.main("tool");
    let before = f.sb.head(&main);
    let head = f.sb.commit(&main, &[("bun.lock", b"lock v2\n")], "refused");
    f.sb.git(&main, &["reset", "-q", "--hard", &before]);
    set_chain(f, &head, &before);
    CommitOid::try_from(head).unwrap()
}

/// v0.3.19: a session with an unresolved scene keeps its target while main
/// goes on. Each T2 retry filed a proposal for that target again, in place of
/// the tip's own, and nobody could approve it.
fn retries_of_a_stopped_session_file_nothing(
    deps: SyncDeps,
    changed: DepsChanged,
    sealed: bool,
    refused: bool,
) {
    let mode = format!("{deps:?} {changed:?} {sealed} {refused}");
    let mut f = fx();
    f.cfg_mut("tool").sync.deps = deps;
    f.cfg_mut("tool").rebase.deps_changed = changed;
    let s = f.new_session(&["tool"]);
    let first = if refused {
        publish_unpushed(&f)
    } else {
        advance(&f, true)
    };
    if sealed {
        seal_tip(&f);
    }
    reconcile(&f);
    stop_a_move(&f, &s);
    let (_, own) = main_goes_on(&f);
    let filed = proposals(&f);
    for _ in 0..2 {
        let out = pass(&f);
        assert_eq!(row(&f, &s).unwrap().head.as_deref(), Some(first.as_str()));
        assert_eq!(proposals(&f), filed, "{mode}: {out:?}");
        match &out[0].1 {
            // Step 4 says what the session waits for before any gate.
            Ok(pending::CatchUp::Attempted(RebaseReport::Waiting { proposal })) => {
                assert_eq!((changed, proposal), (DepsChanged::Wait, &own), "{mode}");
            }
            Ok(pending::CatchUp::Attempted(RebaseReport::Deferred {
                reason,
                detail,
                proposal,
            })) => {
                assert_eq!((reason.as_str(), &detail["scene"]), ("state", &true.into()));
                // C3 brings the set itself; C2 leaves it to the proposal.
                let c3 = deps == SyncDeps::Apply && sealed;
                assert_eq!(proposal.as_ref(), (!c3).then_some(&own), "{mode}");
            }
            other => panic!("{mode}: {other:?}"),
        }
    }
}
#[test]
fn a_stopped_session_files_nothing_for_a_commit_that_main_left() {
    for (changed, sealed) in [
        (DepsChanged::MoveSource, true),
        (DepsChanged::MoveSource, false),
        // Nobody installs the old set any more: it waits for the tip's.
        (DepsChanged::Wait, false),
    ] {
        retries_of_a_stopped_session_file_nothing(SyncDeps::Apply, changed, sealed, false);
    }
}
#[test]
fn a_stopped_session_files_nothing_for_a_commit_that_main_left_under_confirm() {
    for (changed, refused) in [
        (DepsChanged::MoveSource, false),
        (DepsChanged::Wait, false),
        // Not behind the tip but beside it.
        (DepsChanged::Wait, true),
    ] {
        retries_of_a_stopped_session_file_nothing(SyncDeps::Confirm, changed, true, refused);
    }
}

/// Record a session draft matching the dependency change at the first
/// target, before the session gets a chance to move to that commit.
fn late_draft(f: &Fx, s: &strata_types::SessionId) -> strata_deps::Proposal {
    use strata_deps::{ProposalOrigin, ProposalState, ProposeArgs};
    let old = the_pending(f);
    let d = f.deps_ctx("tool");
    let args = ProposeArgs {
        origin: ProposalOrigin::Session { session: s.clone() },
        from: old.from,
        from_inputs: old.from_inputs,
        from_head: old.from_head,
        to: old.to,
        to_inputs: old.to_inputs,
        tree: None,
        head: None,
    };
    let mut draft = None;
    f.lock_write(d.repo, || {
        draft = Some(strata_deps::propose(&d, args.clone()).unwrap());
    })
    .unwrap();
    let draft = draft.unwrap();
    assert_eq!(draft.state, ProposalState::AwaitingPublish);
    draft
}

#[test]
fn a_refused_publish_cannot_promote_a_draft_over_the_tips_proposal() {
    let mut f = fx();
    f.cfg_mut("tool").sync.deps = SyncDeps::Confirm;
    f.cfg_mut("tool").rebase.deps_changed = DepsChanged::Wait;
    let s = f.new_session(&["tool"]);
    f.edit(&s, "tool", &[("bun.lock", b"lock v2\n")]);
    let first = publish_unpushed(&f);
    reconcile(&f);
    let target = row(&f, &s).unwrap();
    assert_eq!(target.head.as_deref(), Some(first.as_str()));
    late_draft(&f, &s);
    let (d, ss) = (f.deps_ctx("tool"), f.sessions());
    let (tip, own) = main_goes_on(&f);
    assert!(!d.git.is_ancestor(&first, &tip).unwrap());
    let filed = proposals(&f);
    for _ in 0..2 {
        let out = pending::attempt(&f.ctx(&d, &ss), &target, strata_publish::MovePolicy::Auto);
        let Ok(Some(RebaseReport::Waiting { proposal })) = out else {
            panic!("{out:?}");
        };
        assert_eq!(proposal, own);
        assert_eq!(proposals(&f), filed, "the refused change is still a draft");
    }
}

#[test]
fn an_already_landed_draft_cannot_strand_its_owner_after_a_source_move() {
    use strata_deps::ProposalState;
    for same_set in [false, true] {
        let mut f = fx();
        f.cfg_mut("tool").sync.deps = SyncDeps::Confirm;
        let s = f.new_session(&["tool"]);
        f.edit(&s, "tool", &[("bun.lock", b"lock v2\n")]);
        let first = advance(&f, true);
        reconcile(&f);
        let target = row(&f, &s).unwrap();
        let draft = late_draft(&f, &s);
        let tip = if same_set {
            advance(&f, false)
        } else {
            advance_with(&f, ("bun.lock", b"lock v3\n"))
        };
        let (d, ss) = (f.deps_ctx("tool"), f.sessions());
        let prepared = main_follow::prepare(&d).unwrap().unwrap();
        let tmp = main_follow::TempTree::export(&d, &prepared.tree).unwrap();
        let current = strata_deps::observe_main(&d, &prepared.tree, &tip, &tmp.path())
            .unwrap()
            .unwrap();
        assert!(d.git.is_ancestor(&first, &tip).unwrap());
        let out = pending::attempt(&f.ctx(&d, &ss), &target, strata_publish::MovePolicy::Auto);
        let Ok(Some(RebaseReport::Moved {
            deps_pending: Some(proposal),
            ..
        })) = out
        else {
            panic!("{out:?}");
        };
        assert_eq!(proposal.head, Some(tip));
        assert_eq!(the_pending(&f), proposal);
        let after = strata_deps::get_proposal(f.store(), draft.id).unwrap();
        if same_set {
            assert_eq!(after, proposal);
            assert_eq!(after.origin, draft.origin);
        } else {
            assert_eq!(
                proposal, current,
                "keep the valid proposal and its approval ID"
            );
            assert_eq!(after.state, ProposalState::Superseded { by: current.id });
        }
    }
}

#[test]
fn a_reverted_landed_draft_does_not_reopen_a_settled_proposal() {
    use strata_deps::ProposalState;
    let mut f = fx();
    f.cfg_mut("tool").sync.deps = SyncDeps::Confirm;
    let s = f.new_session(&["tool"]);
    f.edit(&s, "tool", &[("bun.lock", b"lock v2\n")]);
    advance(&f, true);
    reconcile(&f);
    let target = row(&f, &s).unwrap();
    let draft = late_draft(&f, &s);
    let tip = advance_with(&f, ("bun.lock", b"lock v1\n"));
    let (d, ss) = (f.deps_ctx("tool"), f.sessions());
    let tree = d.git.tree_of(&tip).unwrap();
    let tmp = main_follow::TempTree::export(&d, &tree).unwrap();
    let reverted = strata_deps::observe_main(&d, &tree, &tip, &tmp.path())
        .unwrap()
        .unwrap();
    assert_eq!(reverted.to, f.base_of(&s, "tool").deps);
    main_follow::settle_auto(&d).unwrap();
    let state = |id| strata_deps::get_proposal(f.store(), id).unwrap().state;
    assert_eq!(state(reverted.id), ProposalState::Applied);
    let out = pending::attempt(&f.ctx(&d, &ss), &target, strata_publish::MovePolicy::Auto);
    assert!(
        matches!(
            out,
            Ok(Some(RebaseReport::Moved {
                deps_pending: None,
                ..
            }))
        ),
        "{out:?}"
    );
    assert_eq!(
        state(draft.id),
        ProposalState::Superseded { by: reverted.id }
    );
    assert_eq!(state(reverted.id), ProposalState::Applied);
    assert!(
        strata_deps::open_proposals(f.store(), Some(d.repo))
            .unwrap()
            .is_empty()
    );
}

/// Origin was taken back to the commit before the target. The chain still has
/// the target, so the row keeps it, but it is ahead of main's tip now.
#[test]
fn a_stopped_session_files_nothing_for_a_commit_that_main_went_back_from() {
    let f = fx();
    let s = f.new_session(&["tool"]);
    let main = f.main("tool");
    let before = f.sb.head(&main);
    let first = advance(&f, true);
    set_chain(&f, first.as_str(), first.as_str());
    reconcile(&f);
    assert_eq!(the_pending(&f).head.as_ref(), Some(&first));
    stop_a_move(&f, &s);

    f.sb.git(&main, &["reset", "-q", "--hard", &before]);
    f.sb.git(&main, &["push", "-q", "--force", "origin", "main"]);
    f.git_of("tool").fetch("origin", "main").unwrap();
    reconcile(&f);
    // The session has main's set, so nothing is left to approve.
    let filed = proposals(&f);
    let last = filed.last().unwrap();
    assert_eq!(last.head.as_ref().unwrap().as_str(), before);
    assert_eq!(last.state, strata_deps::ProposalState::Applied);
    for _ in 0..2 {
        let out = pass(&f);
        assert_eq!(row(&f, &s).unwrap().head.as_deref(), Some(first.as_str()));
        assert_eq!(proposals(&f), filed, "{out:?}");
        let Ok(pending::CatchUp::Attempted(RebaseReport::Deferred {
            detail, proposal, ..
        })) = &out[0].1
        else {
            panic!("{out:?}")
        };
        assert_eq!((&detail["scene"], proposal), (&true.into(), &None));
    }
}

/// The same for a session whose source is on `first` already and that only
/// waited for the install of its deps set.
#[test]
fn a_stopped_deps_only_row_files_nothing_for_a_commit_that_main_left() {
    let f = fx();
    let s = f.new_session(&["tool"]);
    let first = advance(&f, true);
    pass(&f);
    reconcile(&f);
    assert!(row(&f, &s).unwrap().to_deps.is_some());
    stop_a_move(&f, &s);
    let (_, own) = main_goes_on(&f);
    let filed = proposals(&f);
    for _ in 0..2 {
        let out = pass(&f);
        assert_eq!(row(&f, &s).unwrap().head.as_deref(), Some(first.as_str()));
        assert_eq!(proposals(&f), filed, "{out:?}");
        let Ok(pending::CatchUp::Attempted(RebaseReport::Deferred {
            reason,
            detail,
            proposal,
        })) = &out[0].1
        else {
            panic!("{out:?}")
        };
        // Nobody installs that set any more.
        assert_eq!(
            (reason.as_str(), &detail["main_moved"]),
            ("state", &true.into())
        );
        assert_eq!(proposal.as_ref(), Some(&own));
    }
}

/// A target that main has left is still a commit to move to: a replay's copy
/// below the chain's top is one, and no one points its row at the tip.
#[test]
fn a_move_to_a_commit_that_main_left_leaves_the_tips_proposal() {
    for sealed in [true, false] {
        let f = fx();
        let s = f.new_session(&["tool"]);
        let old = f.base_of(&s, "tool");
        let first = advance(&f, true);
        let set = sealed.then(|| seal_tip(&f));
        reconcile(&f);
        let target = row(&f, &s).unwrap();
        let (_, own) = main_goes_on(&f);
        let filed = proposals(&f);
        let (d, ss) = (f.deps_ctx("tool"), f.sessions());
        let out = pending::attempt(&f.ctx(&d, &ss), &target, strata_publish::MovePolicy::Auto);
        let Ok(Some(RebaseReport::Moved { deps_pending, .. })) = out else {
            panic!("{out:?}")
        };
        let ws = f.store().session(&s).unwrap().unwrap().manifest.repos[&f.rn("tool")].clone();
        assert_eq!(ws.head, first);
        // With the set installed all of it moved, otherwise the source alone.
        assert_eq!(ws.base.deps, set.unwrap_or(old.deps));
        assert_eq!(deps_pending, (!sealed).then_some(own));
        assert_eq!(proposals(&f), filed);
    }
}
