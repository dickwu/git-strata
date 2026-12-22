//! The second read of a capture (session.md, "Snapshots"): what it catches,
//! how often a capture starts over, and that nobody sees an unverified one.

mod support;

use std::fs;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::json;
use strata_deps::RepoWriteLock;
use strata_session::{SNAPSHOT_ATTEMPTS, SessionSeam, Sessions};
use strata_store::{ReleaseReason, SnapshotRecord, SnapshotState};
use strata_types::{Code, CommitOid, DepsDrift, RepoName, StrataError, UncapturedKind};
use support::snap::*;
use support::*;

const VERIFY: &str = "snapshot.verify";

fn attempts(record: &SnapshotRecord) -> u32 {
    record.manifest.as_ref().unwrap().capture.attempts
}

fn detail<'e>(e: &'e StrataError, key: &str) -> &'e serde_json::Value {
    &e.detail.as_ref().expect("a detail")[key]
}

fn commit_oid(s: String) -> CommitOid {
    CommitOid::try_from(s).unwrap()
}

/// A shared, writable mapping of a whole file, as an editor or a database
/// holds one.
struct Mapped {
    at: *mut libc::c_void,
    len: usize,
}

impl Mapped {
    fn open(path: &Path) -> Mapped {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        let len = usize::try_from(file.metadata().unwrap().len()).unwrap();
        let prot = libc::PROT_READ | libc::PROT_WRITE;
        // SAFETY: a fresh mapping of `len` bytes of an open file, unmapped
        // once by `drop` and never read through here.
        let at = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                prot,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        assert_ne!(at, libc::MAP_FAILED, "{}", std::io::Error::last_os_error());
        Mapped { at, len }
    }
}

impl Drop for Mapped {
    fn drop(&mut self) {
        // SAFETY: `at` and `len` are the mapping `open` made.
        unsafe { libc::munmap(self.at, self.len) };
    }
}

#[test]
fn an_edit_between_the_reads_is_captured_again() {
    let fx = Fx::new();
    let s = fx.sessions();
    let id = session(&fx, &s, &["front", "tool"]);
    let file = ws(&fx, &id, "tool").join("src/index.ts");
    fs::write(&file, b"first\n").unwrap();

    let got = take_while(&s, &ask(&id), &[VERIFY], |_| {
        let open = open_snapshots(&fx);
        assert_eq!((open.len(), open[0].state), (1, SnapshotState::Capturing));
        assert_eq!(open[0].manifest, None, "invisible until both reads agree");
        assert_eq!(open[0].pins.len(), 2, "yet it protects already");
        fs::write(&file, b"second\n").unwrap();
    })
    .unwrap();

    assert_eq!(attempts(&got), 2);
    let cp = checkpoint_of(&fx, &got, "tool");
    assert_eq!(content(&fx, &cp, "src/index.ts").unwrap(), b"second\n");
}

/// Equal bytes prove nothing about the moment between the reads: a write
/// happened there, and only its result happens to match.
#[test]
fn a_rewrite_with_the_same_bytes_is_captured_again() {
    let fx = Fx::with(&["tool"]);
    let s = fx.sessions();
    let id = session(&fx, &s, &["tool"]);
    let file = ws(&fx, &id, "tool").join("src/index.ts");
    fs::write(&file, b"same\n").unwrap();
    let got = take_while(&s, &ask(&id), &[VERIFY], |_| {
        fs::write(&file, b"other\n").unwrap();
        fs::write(&file, b"same\n").unwrap();
    })
    .unwrap();
    assert_eq!(attempts(&got), 2);
}

#[test]
fn a_sibling_that_changes_between_the_reads_is_read_again() {
    let fx = Fx::new();
    let s = fx.sessions();
    let id = session(&fx, &s, &["tool"]);
    let sibling = ws(&fx, &id, "front");
    let edit = |name: &str| fs::write(sibling.join(name), b"local\n").unwrap();

    let got = take_while(&s, &ask(&id), &[VERIFY], |_| edit("one.txt")).unwrap();
    assert_eq!(attempts(&got), 2);
    let left = &repo(&got, "front").uncaptured;
    assert_eq!(
        (left[0].kind, &left[0].paths),
        (UncapturedKind::UntrackedChanges, &rps(&["one.txt"]))
    );
    s.release_snapshot(&got.request.id, ReleaseReason::Dropped)
        .unwrap();

    // Clean at the first look, so only the second read can refuse it.
    fs::remove_file(sibling.join("one.txt")).unwrap();
    let e = take_while(&s, &strict(&id), &[VERIFY], |_| edit("two.txt")).unwrap_err();
    assert_eq!(
        (e.code, reason(&e)),
        (Code::Dirty, Some("snapshot_incomplete")),
        "{e:?}"
    );
    assert_eq!(
        detail(&e, "uncaptured")["front"][0]["paths"],
        json!(["two.txt"])
    );
    assert_nothing_left(&fx);
}

#[test]
fn a_workspace_that_never_holds_still_is_refused() {
    let fx = Fx::new();
    let s = fx.sessions();
    let id = session(&fx, &s, &["front", "tool"]);
    let file = ws(&fx, &id, "tool").join("src/index.ts");
    let every = [VERIFY; SNAPSHOT_ATTEMPTS as usize];
    let e = take_while(&s, &ask(&id), &every, |n| {
        fs::write(&file, format!("edit {n}\n")).unwrap();
    })
    .unwrap_err();

    assert_eq!(
        (e.code, reason(&e)),
        (Code::Busy, Some("workspace_changing")),
        "{e:?}"
    );
    assert_eq!(detail(&e, "attempts"), SNAPSHOT_ATTEMPTS);
    let changed = detail(&e, "repos").as_object().unwrap();
    assert_eq!(
        changed.keys().collect::<Vec<_>>(),
        ["tool"],
        "only what changed"
    );
    assert_eq!(
        (&changed["tool"]["count"], &changed["tool"]["paths"]),
        (&json!(1), &json!(["src/index.ts"]))
    );
    assert_given_up(&fx, ReleaseReason::Failed);
    assert_nothing_left(&fx);
    assert_eq!(
        fs::read(&file).unwrap(),
        b"edit 2\n",
        "the workspace is as its writer left it"
    );
}

/// The gen count of a file mapped writable says nothing, so no number of
/// reads proves its content.
#[test]
fn a_file_mapped_writable_is_never_proven() {
    let fx = Fx::with(&["tool"]);
    let s = fx.sessions();
    let id = session(&fx, &s, &["tool"]);
    let file = ws(&fx, &id, "tool").join("src/index.ts");
    fs::write(&file, b"mapped\n").unwrap();

    let map = Mapped::open(&file);
    let e = take(&s, &ask(&id)).unwrap_err();
    assert_eq!(
        (e.code, reason(&e)),
        (Code::Busy, Some("workspace_changing")),
        "{e:?}"
    );
    assert_eq!(
        detail(&e, "repos")["tool"]["paths"],
        json!(["src/index.ts"])
    );
    assert_given_up(&fx, ReleaseReason::Failed);
    assert_nothing_left(&fx);

    drop(map);
    let got = take(&s, &ask(&id)).unwrap();
    let cp = checkpoint_of(&fx, &got, "tool");
    assert_eq!(content(&fx, &cp, "src/index.ts").unwrap(), b"mapped\n");
}

#[test]
fn a_toolchain_that_changes_between_the_reads_is_read_again() {
    let fx = Fx::with(&["tool"]);
    let s = fx.sessions();
    let id = session(&fx, &s, &["tool"]);
    let got = take_while(&s, &ask(&id), &[VERIFY], |_| fx.sb.set_bun_version("9.9.9")).unwrap();
    assert_eq!(attempts(&got), 2);
    assert_eq!(repo(&got, "tool").deps.drift(), [DepsDrift::Toolchain]);
}

/// Another process moved the ref that keeps the commit: the capture stops,
/// and the ref stays where that process put it.
#[test]
fn a_ref_moved_during_the_capture_stops_it() {
    let fx = Fx::new();
    let other = fx
        .sb
        .commit(&fx.main("front"), &[("later.txt", b"later\n")], "later");
    fx.sb
        .git(&fx.main("front"), &["reset", "-q", "--hard", "HEAD~1"]);
    let s = fx.sessions();
    let id = session(&fx, &s, &["front", "tool"]);
    let e = take_while(&s, &ask(&id), &[VERIFY], |_| {
        let name = strata_store::snapshot_ref(&open_snapshots(&fx)[0].request.id);
        fx.sb.git(&fx.main("front"), &["update-ref", &name, &other]);
    })
    .unwrap_err();

    assert_eq!(
        (e.code, reason(&e)),
        (Code::HeadMoved, Some("snapshot_ref_moved")),
        "{e:?}"
    );
    assert_eq!(
        (detail_str(&e, "repo"), detail_str(&e, "actual")),
        (Some("front"), Some(other.as_str()))
    );
    let gone = assert_given_up(&fx, ReleaseReason::Failed);
    assert_eq!(
        snapshot_refs(&fx, "front"),
        [format!("{gone} {other}")],
        "not ours to delete"
    );
    assert_eq!(snapshot_refs(&fx, "tool"), Vec::<String>::new());
}

/// The daemon's session queue keeps strata's own moves out. If one ever got
/// in, the store still refuses the manifest of a generation it left.
#[test]
fn a_move_during_the_capture_never_becomes_a_manifest() {
    let fx = Fx::with(&["tool"]);
    let s = fx.sessions();
    let id = session(&fx, &s, &["tool"]);
    let name = fx.rn("tool");
    let head = commit_oid(
        fx.sb
            .commit(&fx.main("tool"), &[("up.txt", b"up\n")], "upstream"),
    );
    let base = s.ensure_base(&name, &head).unwrap();
    let e = take_while(&s, &ask(&id), &["snapshot.finish"], |_| {
        s.move_workspace(&id, &fx.gits[&name].repo_id(), base.clone(), head.clone())
            .unwrap();
    })
    .unwrap_err();
    assert_eq!(
        (e.code, reason(&e)),
        (Code::Busy, Some("session_changed")),
        "{e:?}"
    );
    assert_eq!(detail(&e, "repos"), &json!(["tool"]));
    assert_given_up(&fx, ReleaseReason::Failed);
    assert_nothing_left(&fx);
}

/// The repo lock of a daemon that can begin to shut down.
struct Closing<'a> {
    lock: &'a TestLock,
    down: AtomicBool,
}

impl RepoWriteLock for Closing<'_> {
    fn with_write(
        &self,
        repo: &RepoName,
        f: &mut dyn FnMut() -> strata_deps::Result<()>,
    ) -> strata_deps::Result<strata_deps::Result<()>> {
        self.lock.with_write(repo, f)
    }
    fn is_shut_down(&self) -> bool {
        self.down.load(Ordering::SeqCst)
    }
}

/// A shutdown writes no further: the capture stops with its pins in place
/// and the next start gives it up.
#[test]
fn a_shutdown_stops_a_capture_and_the_next_start_clears_it() {
    let fx = Fx::new();
    let closing = Closing {
        lock: &fx.lock,
        down: AtomicBool::new(false),
    };
    let s = Sessions::open(
        &fx.config,
        &fx.gits,
        fx.store(),
        &closing,
        &fx.env,
        &fx.before,
    )
    .unwrap();
    let id = session(&fx, &s, &["front", "tool"]);
    let e = take_while(&s, &ask(&id), &[VERIFY], |_| {
        closing.down.store(true, Ordering::SeqCst)
    })
    .unwrap_err();
    assert_eq!(
        (e.code, reason(&e)),
        (Code::ReadOnly, Some("shutting_down")),
        "{e:?}"
    );
    let left = &open_snapshots(&fx)[0];
    assert_eq!((left.state, left.pins.len()), (SnapshotState::Releasing, 2));
    assert_eq!(
        detail(&e, "snapshot_left")["snapshot"],
        json!(left.request.id)
    );
    assert_eq!(snapshot_refs(&fx, "tool").len(), 1);

    assert_eq!(
        swept(&fx.sessions()),
        [(left.request.id.clone(), ReleaseReason::Failed)]
    );
    assert_nothing_left(&fx);
}

/// An I/O error in the middle rolls everything back and stays the answer.
#[test]
fn a_failure_at_any_step_leaves_nothing_protected() {
    let fx = Fx::new();
    let s = fx.sessions();
    let id = session(&fx, &s, &["front", "tool"]);
    let steps = [
        "snapshot.survey@tool",
        "snapshot.begin",
        "snapshot.ref@tool",
        "snapshot.capture@front",
        "snapshot.verify",
        "snapshot.reread@tool",
        "snapshot.finish",
    ];
    for step in steps {
        s.arm(SessionSeam::FailAt {
            phase: step.into(),
            errno: libc::EIO,
        });
        let e = take(&s, &strict(&id)).unwrap_err();
        assert_eq!(
            detail_str(&e, "injected"),
            step.split('@').next(),
            "{step}: {e:?}"
        );
        assert!(
            e.detail.as_ref().unwrap().get("snapshot_left").is_none(),
            "{step}: {e:?}"
        );
        assert_nothing_left(&fx);
    }
    let all = fx.store().snapshots(None, true).unwrap();
    assert_eq!(
        all.len(),
        steps.len() - 2,
        "the first two stop before the first row"
    );
    assert!(
        all.iter().all(|r| r.reason == Some(ReleaseReason::Failed)),
        "{all:?}"
    );
    take(&s, &strict(&id)).unwrap();
}
