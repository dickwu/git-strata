//! What a snapshot records, what it names as left out, and which sessions it
//! refuses (session.md, "Snapshots").

mod support;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

use serde_json::json;
use strata_overlay::{Base, DEFAULT_DIRTY_CAPACITY, Tracker, WorkspaceRef};
use strata_session::{SessionSeam, SnapshotAsk};
use strata_store::{ReleaseReason, SnapshotRecord, SnapshotState};
use strata_types::{CheckpointReason, Code, DepsDrift, Uncaptured, UncapturedKind};
use support::snap::*;
use support::*;

fn drift(record: &SnapshotRecord, name: &str) -> Vec<DepsDrift> {
    repo(record, name).deps.drift()
}

fn left_out(kind: UncapturedKind, paths: &[&str]) -> Uncaptured {
    Uncaptured {
        kind,
        paths: rps(paths),
        count: paths.len() as u64,
    }
}

#[test]
fn a_snapshot_names_one_verified_version_of_every_repo() {
    let fx = Fx::with(&["api", "front", "tool"]);
    fx.sb
        .commit(&fx.main("tool"), &[("docs/old.md", b"old\n")], "docs");
    fx.sb
        .git(&fx.main("tool"), &["push", "-q", "origin", "main"]);
    let s = fx.sessions();
    let id = session(&fx, &s, &["front", "tool"]);
    let w = ws(&fx, &id, "tool");
    fs::write(w.join("src/index.ts"), b"changed\n").unwrap();
    fx.sb.write(&w, "src/new.ts", b"new\n");
    fs::remove_file(w.join("docs/old.md")).unwrap();
    symlink("index.ts", w.join("src/link.ts")).unwrap();
    let mains: Vec<MainSnap> = fx.names.iter().map(|n| fx.main_snap(n)).collect();

    let got = take(
        &s,
        &SnapshotAsk {
            note: Some("before".into()),
            ..ask(&id)
        },
    )
    .unwrap();

    assert_eq!(got.state, SnapshotState::Ready);
    let manifest = got.manifest.as_ref().unwrap();
    assert_eq!(
        (&manifest.session, manifest.note.as_deref()),
        (&id, Some("before"))
    );
    assert!(manifest.is_complete() && !manifest.strict);
    assert_eq!(manifest.expires, manifest.created + DAY);
    let window = &manifest.capture;
    assert_eq!(
        window.attempts, 1,
        "nothing was written meanwhile, symlinks included"
    );
    assert!(manifest.created <= window.started && window.started <= window.verified);

    let seen = fx.store().session(&id).unwrap().unwrap();
    assert!(manifest.repos.keys().eq(seen.manifest.repos.keys()));
    for (name, row) in &manifest.repos {
        let at = &seen.manifest.repos[name];
        assert_eq!(
            (&row.head, &row.base, row.tracked),
            (&at.head, &at.base, at.tracked),
            "{name}"
        );
        assert_eq!(row.generation, seen.workspaces[name].generation, "{name}");
        assert_eq!(
            row.checkpoint.is_some(),
            at.tracked,
            "{name}: only tracked repos have one"
        );
        assert_eq!(row.deps.sealed.set.as_ref(), Some(&at.base.deps), "{name}");
        assert_eq!(row.deps.drift(), [], "{name}");
        let kept = format!("{} {}", got.request.id, at.head);
        assert_eq!(
            snapshot_refs(&fx, name.as_str()),
            [kept],
            "{name}: siblings are kept too"
        );
    }
    assert!(!repo(&got, "api").tracked);

    let cp = checkpoint_of(&fx, &got, "tool");
    assert_eq!(
        cp.reason,
        CheckpointReason::Manual {
            message: format!("snapshot {}", got.request.id)
        }
    );
    let paths: Vec<&str> = cp.entries.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(
        paths,
        ["docs/old.md", "src/index.ts", "src/link.ts", "src/new.ts"]
    );
    assert_eq!(content(&fx, &cp, "docs/old.md"), None);
    assert_eq!(content(&fx, &cp, "src/index.ts").unwrap(), b"changed\n");
    assert_eq!(content(&fx, &cp, "src/link.ts").unwrap(), b"index.ts");
    assert_eq!(content(&fx, &cp, "src/new.ts").unwrap(), b"new\n");
    assert_eq!(checkpoint_of(&fx, &got, "front").entries, []);

    for (name, before) in fx.names.iter().zip(mains) {
        let after = fx.main_snap(name);
        assert_eq!(
            (after.tree, after.git, after.index),
            (before.tree, before.git, before.index)
        );
    }
    assert_eq!(fx.store().snapshot(&got.request.id).unwrap().unwrap(), got);
}

#[test]
fn two_snapshots_of_an_unchanged_session_share_a_checkpoint_and_nothing_else() {
    let fx = Fx::new();
    let s = fx.sessions();
    let id = session(&fx, &s, &["front", "tool"]);
    fs::write(ws(&fx, &id, "tool").join("src/index.ts"), b"changed\n").unwrap();
    let first = take(&s, &ask(&id)).unwrap();
    let second = take(&s, &ask(&id)).unwrap();
    assert_ne!(first.request.id, second.request.id);
    assert_eq!(
        repo(&first, "tool").checkpoint,
        repo(&second, "tool").checkpoint
    );
    assert_eq!(snapshot_refs(&fx, "tool").len(), 2);

    s.release_snapshot(&first.request.id, ReleaseReason::Dropped)
        .unwrap();
    collect_everything(&fx);
    assert_eq!(open_snapshots(&fx), [second.clone()]);
    assert_eq!(snapshot_refs(&fx, "tool").len(), 1);
    let cp = checkpoint_of(&fx, &second, "tool");
    assert_eq!(content(&fx, &cp, "src/index.ts").unwrap(), b"changed\n");
}

/// An untracked sibling has no checkpoint, so its local changes are either
/// named beside its base or, in strict mode, the reason to refuse.
#[test]
fn local_changes_in_a_sibling_are_named_or_refused_and_never_counted() {
    let fx = Fx::new();
    let s = fx.sessions();
    let id = session(&fx, &s, &["tool"]);
    let sibling = ws(&fx, &id, "front");
    fs::write(sibling.join("src/index.ts"), b"local\n").unwrap();
    fx.sb.write(&sibling, "src/extra.ts", b"local\n");
    let changes = left_out(
        UncapturedKind::UntrackedChanges,
        &["src/extra.ts", "src/index.ts"],
    );

    let e = take(&s, &strict(&id)).unwrap_err();
    assert_eq!(
        (e.code, reason(&e)),
        (Code::Dirty, Some("snapshot_incomplete")),
        "{e:?}"
    );
    assert_eq!(
        e.detail.as_ref().unwrap()["uncaptured"],
        json!({ "front": [&changes] })
    );
    assert!(e.message.contains("front"), "{}", e.message);
    assert_eq!(
        fx.store().snapshots(None, true).unwrap(),
        [],
        "refused before any write"
    );
    assert!(!fx.store().has_checkpoints(&id, &fx.rn("tool")).unwrap());
    assert_nothing_left(&fx);

    let got = take(&s, &ask(&id)).unwrap();
    assert!(
        !got.manifest.as_ref().unwrap().is_complete(),
        "not the content the workspaces hold"
    );
    let front = repo(&got, "front");
    assert!(!front.tracked);
    assert_eq!(
        (front.checkpoint, &front.uncaptured),
        (None, &vec![changes])
    );
    assert_eq!(repo(&got, "tool").uncaptured, []);

    fs::write(sibling.join("src/index.ts"), b"export {}\n").unwrap();
    fs::remove_file(sibling.join("src/extra.ts")).unwrap();
    let clean = take(&s, &strict(&id)).unwrap().manifest.unwrap();
    assert!(clean.strict && clean.is_complete());
}

#[test]
fn content_no_checkpoint_holds_is_named_unless_git_ignores_it() {
    let fx = Fx::with(&["tool"]);
    let s = fx.sessions();
    let id = session(&fx, &s, &["tool"]);
    let w = ws(&fx, &id, "tool");
    fx.sb.write(
        &w,
        ".gitignore",
        b".DS_Store\nnode_modules/\n.cache/\ntmp/\n",
    );
    for dir in ["", "tmp/"] {
        fx.sb.write(&w, &format!("{dir}dep/a.txt"), b"a\n");
        fx.sb.git(&w.join(format!("{dir}dep")), &["init", "-q"]);
        mkfifo(&w.join(format!("{dir}pipe")));
    }
    let script = w.join("src/index.ts");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o4755)).unwrap();
    let all = [
        left_out(UncapturedKind::EmbeddedRepos, &["dep"]),
        left_out(UncapturedKind::SpecialFiles, &["pipe"]),
        left_out(UncapturedKind::ModeBits, &["src/index.ts"]),
    ];

    let got = take(&s, &ask(&id)).unwrap();
    assert_eq!(repo(&got, "tool").uncaptured, all);
    let e = take(&s, &strict(&id)).unwrap_err();
    assert_eq!(
        (e.code, reason(&e)),
        (Code::Dirty, Some("snapshot_incomplete")),
        "{e:?}"
    );
    assert_eq!(e.detail.unwrap()["uncaptured"], json!({ "tool": all }));

    fs::remove_dir_all(w.join("dep")).unwrap();
    fs::remove_file(w.join("pipe")).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o644)).unwrap();
    let left = take(&s, &strict(&id)).unwrap();
    assert!(
        left.manifest.unwrap().is_complete(),
        "what git ignores is no content of the repo"
    );
}

/// No overlay shows an untracked seed file, because the ones strata copied
/// are ignored. One that is not ignored is somebody's work, and it must not
/// pass for a clean sibling.
#[test]
fn a_seed_file_that_git_does_not_ignore_is_named_or_refused() {
    let fx = Fx::with(&["front", "tool"]);
    let s = fx.sessions();
    let id = session(&fx, &s, &["tool"]);
    let notes = ws(&fx, &id, "front").join("CLAUDE.md");
    fs::write(&notes, b"# notes\n").unwrap();
    let seeds = left_out(UncapturedKind::SeedFiles, &["CLAUDE.md"]);

    let e = take(&s, &strict(&id)).unwrap_err();
    assert_eq!(
        (e.code, reason(&e)),
        (Code::Dirty, Some("snapshot_incomplete")),
        "{e:?}"
    );
    assert_eq!(e.detail.unwrap()["uncaptured"], json!({ "front": [seeds] }));
    let got = take(&s, &ask(&id)).unwrap();
    assert!(!got.manifest.as_ref().unwrap().is_complete());
    assert_eq!(repo(&got, "front").uncaptured, [seeds]);

    fs::remove_file(&notes).unwrap();
    let clean = take(&s, &strict(&id)).unwrap();
    assert!(clean.manifest.unwrap().is_complete());
}

/// Drift is recorded, never refused: the manifest means the sealed set and
/// says how the inputs, the toolchain and the platform compare with it.
#[test]
fn dependencies_that_no_longer_match_the_sealed_set_are_flagged() {
    let fx = Fx::new();
    let s = fx.sessions();
    let id = session(&fx, &s, &["tool"]);
    fx.sb.write(
        &ws(&fx, &id, "tool"),
        "package.json",
        br#"{ "name": "tool", "version": "2.0.0" }"#,
    );

    let got = take(&s, &strict(&id)).unwrap();
    assert!(got.manifest.as_ref().unwrap().is_complete());
    assert_eq!(
        (drift(&got, "tool"), drift(&got, "front")),
        (vec![DepsDrift::Inputs], vec![])
    );
    let deps = &repo(&got, "tool").deps;
    assert!(deps.found.set.is_some() && deps.found.set != deps.sealed.set);
    assert_eq!(deps.found.platform, deps.sealed.platform);

    fx.sb.set_bun_version("9.9.9");
    let got = take(&s, &ask(&id)).unwrap();
    assert_eq!(
        drift(&got, "tool"),
        [DepsDrift::Inputs, DepsDrift::Toolchain]
    );
    assert_eq!(drift(&got, "front"), [DepsDrift::Toolchain]);
    let front = &repo(&got, "front").deps;
    assert!(
        front.found.toolchain.as_ref().unwrap().contains("9.9.9"),
        "{front:?}"
    );
    assert!(
        !front.sealed.toolchain.as_ref().unwrap().contains("9.9.9"),
        "{front:?}"
    );

    fs::remove_file(fx.sb.bin.join("bun")).unwrap();
    let got = take(&s, &ask(&id)).unwrap();
    assert_eq!(
        drift(&got, "front"),
        [DepsDrift::ToolchainUnknown],
        "unread is not a match"
    );
    assert_eq!(repo(&got, "front").deps.found.set, None);
}

#[test]
fn a_lent_tracker_spares_the_cold_read_and_stays_warm() {
    let fx = Fx::new();
    let s = fx.sessions();
    let id = session(&fx, &s, &["tool"]);
    let w = ws(&fx, &id, "tool");
    fs::write(w.join("src/index.ts"), b"changed\n").unwrap();
    let name = fx.rn("tool");
    let base = fx.store().session(&id).unwrap().unwrap().manifest.repos[&name]
        .base
        .clone();
    let base = Base {
        manifest: fx
            .store()
            .manifest(&name, &base.tree)
            .unwrap()
            .unwrap()
            .into(),
        dir: fx.store().base_dir(&base),
        r#gen: base,
    };
    let at = WorkspaceRef {
        session: &id,
        repo: &name,
        root: &w,
        config: &fx.config.repos[&name],
        git: &fx.gits[&name],
        store: fx.store(),
    };
    let mut tracker = Tracker::new(&w, DEFAULT_DIRTY_CAPACITY);
    let cold = strata_overlay::compute(&at, &base, &mut tracker, None).unwrap();
    assert!(cold.stats.cold);

    let lent = BTreeMap::from([(name.clone(), &mut tracker)]);
    let got = s.take_snapshot(&ask(&id), lent).unwrap();
    let cp = checkpoint_of(&fx, &got, "tool");
    assert_eq!(cp.entries, cold.overlay.entries);
    let warm = strata_overlay::compute(&at, &base, &mut tracker, None).unwrap();
    assert!(!warm.stats.cold, "{:?}", warm.stats);
    assert_eq!(warm.stats.files_hashed, 0, "{:?}", warm.stats);
}

#[test]
fn only_an_active_session_whose_workspaces_are_there_can_be_taken() {
    let fx = Fx::with(&["tool"]);
    let s = fx.sessions();
    let id = session(&fx, &s, &["tool"]);
    let refused = |ask: &SnapshotAsk| {
        let e = take(&s, ask).unwrap_err();
        (e.code, reason(&e).map(str::to_owned))
    };
    let why = |code: Code, reason: &str| (code, Some(reason.to_owned()));

    assert_eq!(refused(&ask(&sid("s-aaaaaaaa"))).0, Code::NoSuchSession);
    let blank = SnapshotAsk {
        note: Some(String::new()),
        ..ask(&id)
    };
    assert_eq!(refused(&blank), why(Code::InvalidInput, "note"));

    let w = ws(&fx, &id, "tool");
    let aside = fx.sb.path("aside");
    fs::rename(&w, &aside).unwrap();
    assert_eq!(
        refused(&ask(&id)),
        why(Code::NoSuchPath, "workspace_missing")
    );
    fs::rename(&aside, &w).unwrap();

    let broken = sid("s-bbbbbbbb");
    s.set_next_id(broken.clone());
    s.arm(SessionSeam::FailKeepAt {
        phase: "new.workspace@tool".into(),
        errno: libc::ENOSPC,
    });
    s.new(None, &fx.all()).unwrap_err();
    assert_eq!(
        refused(&ask(&broken)),
        why(Code::Unknown, "session_unknown")
    );

    s.remove(&id, false, None).unwrap();
    assert_eq!(refused(&ask(&id)).0, Code::NoSuchSession);
    assert_eq!(
        fx.store().snapshots(None, true).unwrap(),
        [],
        "each refused before any write"
    );
    assert_nothing_left(&fx);
}
