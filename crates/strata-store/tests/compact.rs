//! Compaction replaces `store.db` under a running daemon (store.md §5.14):
//! what it must keep, whom it must wait for, and what a crash may cost.
mod support;

use std::fs;
use std::io::Write;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use strata_store::sql::{self, Mode};
use strata_store::{ReleaseReason, Seam, SnapshotState, Store};
use strata_types::{Code, MarkByKind, MarkState, SessionId};
use support::snap;
use support::world::*;
use support::*;

const CHILD_MODE: &str = "COMPACT_CHILD_MODE";

/// Rows of a session with 500 overlay entries come and go.
fn make_free_pages(env: &Env, s: &Store, id: &str) {
    let sid = make_session(env, s, id, None, t(20));
    let blob = s.put_bytes(b"content").unwrap();
    let mut cp = tool_cp("free", Vec::new());
    cp.session = sid.clone();
    cp.entries = (0..500)
        .map(|i| added(&format!("src/{i:04}.ts"), &blob))
        .collect();
    s.record_checkpoint(cp).unwrap();
    remove_session(s, &sid, t(60));
    let report = s.gc(Duration::ZERO).unwrap();
    assert_eq!((report.sessions, report.overlay_entries), (1, 500));
}

/// A store with rows and free pages.
fn holey(env: &Env) -> Store {
    let s = env.open();
    world(env, &s);
    make_free_pages(env, &s, "s-goneaaaa");
    s
}

/// Commit something.
fn write(env: &Env, s: &Store, id: &str) -> SessionId {
    make_session(env, s, id, None, t(70))
}

fn has(s: &Store, id: &SessionId) -> bool {
    s.session(id).unwrap().is_some()
}

fn compact(s: &Store) -> strata_store::Result<bool> {
    s.maybe_compact_hot(0.0, 1, &|| false)
}

/// Every row of every table, and the counters behind the ids.
fn dump(db: &Path) -> Vec<(String, Vec<String>)> {
    let c = sql::open(db, Mode::Shared).unwrap();
    let names: Vec<String> = c
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(names.iter().any(|n| n == "sqlite_sequence"));
    let rows = |t: &String| {
        c.prepare(&format!("SELECT rowid, * FROM {t} ORDER BY rowid"))
            .unwrap()
            .query_map([], |r| Ok(format!("{r:?}")))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    names.iter().map(|t| (t.clone(), rows(t))).collect()
}

fn schema(env: &Env) -> Vec<String> {
    let c = bare(&env.db());
    let q = "SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY type, name";
    let mut st = c.prepare(q).unwrap();
    let rows = st.query_map([], |r| Ok(format!("{r:?}"))).unwrap();
    rows.collect::<Result<_, _>>().unwrap()
}

fn pages(env: &Env) -> i64 {
    let c = bare(&env.db());
    c.query_row("PRAGMA page_count", [], |r| r.get(0)).unwrap()
}

fn tmp_is_empty(env: &Env) -> bool {
    listing(&env.store_dir().join("tmp")).is_empty()
}

/// The file with this extension among those of the copy being made.
fn copy_file(env: &Env, ext: &str) -> Option<PathBuf> {
    let tmp = env.store_dir().join("tmp");
    let mut files = listing(&tmp).into_iter().map(|f| tmp.join(f));
    files.find(|f| f.extension().is_some_and(|e| e == ext))
}

/// Until the exchange keeps read-only opens out, for up to 30 s.
fn wait_for_exchange(env: &Env) {
    let readers = fs::File::open(env.store_dir().join("READERS")).unwrap();
    for _ in 0..3000 {
        if readers.try_lock_shared().is_err() {
            break;
        }
        readers.unlock().unwrap();
        thread::sleep(Duration::from_millis(10));
    }
}

/// The handle still reads and writes, and the store opens again.
fn assert_healthy(env: &Env, s: Store) {
    assert!(!s.is_poisoned());
    let id = write(env, &s, "s-afteraaa");
    s.quick_check().unwrap();
    s.close().unwrap();
    let s = env.open();
    assert!(has(&s, &id) && has(&s, &sid()));
    s.close().unwrap();
}

#[test]
fn a_compacted_store_keeps_every_row_and_opens_again() {
    let env = env();
    let s = holey(&env);
    // The second one shares the list of the first.
    let blob = s.put_bytes(b"kept").unwrap();
    for call in ["1", "2"] {
        s.record_checkpoint(tool_cp(call, vec![added("a.txt", &blob)]))
            .unwrap();
    }
    let shared = "SELECT count(*) FROM checkpoint_overlay_refs";
    assert_eq!(val(&ro(&env.db()), shared), Value::Integer(1));
    // The guards take only the first state of a snapshot as a new row.
    let seen = snap::session(&env, &s, "cccccccc");
    let cp = snap::checkpoint(&s, &seen, b"snapshot");
    snap::ready(&s, "aaaaaaaa", &seen, cp);
    snap::ready(&s, "bbbbbbbb", &seen, cp);
    snap::release(&s, "bbbbbbbb", ReleaseReason::Dropped, 300);
    // The attempts 1 to 7 are gone. Their numbers must not be given out again.
    bare(&env.db())
        .execute_batch("INSERT INTO sqlite_sequence (name, seq) VALUES ('deps_attempts', 7)")
        .unwrap();
    let (rows, texts, before) = (dump(&env.db()), schema(&env), pages(&env));
    let synced = s.sync_counts().dir_barriers;

    assert!(compact(&s).unwrap());
    // Both directories before and after the exchange, and `store/` once more
    // when the new WAL is in it.
    assert_eq!(s.sync_counts().dir_barriers - synced, 5);
    assert!(pages(&env) < before, "{before} -> {}", pages(&env));
    assert!(tmp_is_empty(&env));
    assert_eq!(dump(&env.db()), rows);
    assert_eq!(schema(&env), texts);
    assert!(!compact(&s).unwrap(), "nothing is left to give back");
    s.close().unwrap();

    // The first release candidate left a store here that nothing could open.
    let ro = Store::open_read_only(&env.root).unwrap();
    assert!(has(&ro, &sid()));
    assert_eq!(ro.checkpoint(&sid(), cid(2)).unwrap().entries.len(), 1);
    let states = [
        ("aaaaaaaa", SnapshotState::Ready),
        ("bbbbbbbb", SnapshotState::Released),
    ];
    for (id, state) in states {
        let kept = ro.snapshot(&snap::snap(id)).unwrap().unwrap();
        assert_eq!(kept.state, state);
        assert_eq!(kept.manifest.unwrap().repos.len(), 2);
    }
    drop(ro);
    let s = env.open();
    make_free_pages(&env, &s, "s-gonebbbb");
    assert!(compact(&s).unwrap());
    let e = bare(&env.db()).execute_batch("DELETE FROM sessions");
    let e = e.unwrap_err().to_string();
    assert!(e.contains("delete outside gc"), "the guards are back: {e}");
    assert_healthy(&env, s);
}

/// The engine holds a whole transaction in memory when it commits, so the
/// size of the store must not decide the size of a transaction. Nor may the
/// WAL of the copy take as much room again as the copy.
#[test]
fn a_large_store_is_copied_in_small_transactions() {
    const MIB: u64 = 1 << 20;
    let env = env();
    let s = env.open();
    world(&env, &s);
    let c = bare(&env.db());
    c.execute_batch("BEGIN IMMEDIATE").unwrap();
    for id in 0..1128 {
        // Small rows do not tell how large the next ones are.
        let detail = "x".repeat(if id < 1000 { 1 } else { 256 << 10 });
        c.execute(
            "INSERT INTO refs_audit (id, at_ns, repo, op, ref_name, new_oid, outcome, detail) \
             VALUES (?1, 1, 'r', 'push', 'refs/heads/main', '0123456789012345678901234567890123456789', 'pushed', ?2)",
            params![id + 1, detail],
        )
        .unwrap();
    }
    c.execute_batch("COMMIT").unwrap();
    drop(c);
    make_free_pages(&env, &s, "s-goneaaaa");
    let largest = AtomicU64::new(0);
    let done = s.maybe_compact_hot(0.0, 1, &|| {
        let wal = copy_file(&env, "db-wal").map_or(0, |f| fs::metadata(f).unwrap().len());
        largest.fetch_max(wal, Ordering::SeqCst);
        false
    });
    assert!(done.unwrap());
    let (copied, largest) = (fs::metadata(env.db()).unwrap().len(), largest.into_inner());
    assert!(copied > 32 * MIB, "{copied}");
    assert!((1..20 * MIB).contains(&largest), "{largest}");
    assert_healthy(&env, s);
}

#[test]
fn another_schema_is_still_refused_after_a_compaction() {
    let env = env();
    let s = holey(&env);
    assert!(compact(&s).unwrap());
    s.close().unwrap();
    bare(&env.db())
        .execute_batch("ALTER TABLE deps_proposals ADD COLUMN extra TEXT")
        .unwrap();
    assert_reason(&env.try_open().err().unwrap(), Code::Corrupt, "schema");
    let e = Store::open_read_only(&env.root).err().unwrap();
    assert_reason(&e, Code::Corrupt, "schema");
}

#[test]
fn a_read_only_handle_keeps_the_file_in_place() {
    let env = env();
    let s = holey(&env);
    // A child spawned meanwhile would keep the lock of the closed handle.
    let no_spawns = spawn_window();
    let ro = Store::open_read_only(&env.root).unwrap();
    assert!(!compact(&s).unwrap());
    let id = write(&env, &s, "s-writable");
    assert!(has(&ro, &id));
    drop(ro);
    assert!(compact(&s).unwrap());
    drop(no_spawns);
    assert_healthy(&env, s);
}

#[test]
fn a_read_only_handle_of_another_process_keeps_the_file_in_place() {
    if is_child() {
        let ro = Store::open_read_only(&env_path("STRATA_ROOT")).unwrap();
        for _ in 0..2 {
            assert!(has(&ro, &sid()));
            say("READ");
            wait_go();
        }
        return;
    }
    let env = env();
    let s = holey(&env);
    let vars = child_env(&env);
    let vars: Vec<(&str, &str)> = vars.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let name = "a_read_only_handle_of_another_process_keeps_the_file_in_place";
    let mut child = spawn_child(name, &vars);
    child.wait_for("READ");
    assert!(!compact(&s).unwrap());
    child.go();
    child.wait_for("READ");
    child.go();
    child.finish();
    assert!(compact(&s).unwrap());
    assert_healthy(&env, s);
}

/// A command has the store open while the daemon writes something for it.
#[test]
fn a_command_can_write_while_the_exchange_waits_for_it() {
    let env = env();
    let s = Arc::new(holey(&env));
    let no_spawns = spawn_window();
    // On a slow disk the write can take longer than the exchange waits.
    let compacted = (0..10).any(|_| {
        s.arm(Seam::CompactPauseAfterCopy);
        let done = thread::spawn({
            let s = s.clone();
            move || compact(&s).unwrap()
        });
        s.wait_paused();
        let command = Store::open_read_only(&env.root).unwrap();
        s.release();
        thread::sleep(Duration::from_millis(50));
        s.set_mark(&sid(), MarkState::Done, None, MarkByKind::Agent, t(80))
            .unwrap();
        drop(command);
        done.join().unwrap()
    });
    drop(no_spawns);
    assert!(compacted);
    assert_healthy(&env, Arc::into_inner(s).unwrap());
}

/// The exchange has to wait for a write that is under way. A command that only
/// reads does not.
#[test]
fn a_command_can_read_during_a_long_write() {
    let env = env();
    let s = holey(&env);
    let no_spawns = spawn_window();
    let read = || {
        wait_for_exchange(&env);
        let read = Store::open_read_only(&env.root).map(|ro| has(&ro, &sid()));
        s.release();
        assert!(read.unwrap());
    };
    let asked = AtomicU64::new(0);
    let done = thread::scope(|scope| {
        s.maybe_compact_hot(0.0, 1, &|| {
            if asked.fetch_add(1, Ordering::SeqCst) == 2 {
                s.arm(Seam::PauseBeforeCommit);
                scope.spawn(|| write(&env, &s, "s-duringaa"));
                s.wait_paused();
                scope.spawn(read);
            }
            false
        })
    });
    drop(no_spawns);
    assert!(done.unwrap());
    assert!(has(
        &s,
        &SessionId::try_from("s-duringaa".to_string()).unwrap()
    ));
    assert_healthy(&env, s);
}

#[test]
fn a_reader_in_flight_keeps_the_file_in_place() {
    let env = env();
    let s = Arc::new(holey(&env));
    s.arm(Seam::PauseInRead);
    let reader = thread::spawn({
        let s = s.clone();
        move || has(&s, &sid())
    });
    s.wait_paused();
    assert!(!compact(&s).unwrap());
    write(&env, &s, "s-writable");
    s.release();
    assert!(reader.join().unwrap());
    assert!(compact(&s).unwrap());
    assert_healthy(&env, Arc::into_inner(s).unwrap());
}

#[test]
fn a_write_during_the_copy_is_kept() {
    let env = env();
    let s = Arc::new(holey(&env));
    let run = |s: &Arc<Store>| {
        let s = s.clone();
        thread::spawn(move || compact(&s).unwrap())
    };
    // One write: the copy is made again.
    s.arm(Seam::CompactPauseAfterCopy);
    let done = run(&s);
    s.wait_paused();
    let first = write(&env, &s, "s-duringaa");
    s.release();
    assert!(done.join().unwrap());
    assert!(has(&s, &first));

    // A write into every copy: it gives up, and the store is as it was.
    make_free_pages(&env, &s, "s-gonebbbb");
    (0..3).for_each(|_| s.arm(Seam::CompactPauseAfterCopy));
    let done = run(&s);
    let written: Vec<_> = ["s-duringba", "s-duringbb", "s-duringbc"]
        .into_iter()
        .map(|id| {
            s.wait_paused();
            let id = write(&env, &s, id);
            s.release();
            id
        })
        .collect();
    assert!(!done.join().unwrap());
    assert!(tmp_is_empty(&env));
    assert!(written.iter().all(|id| has(&s, id)));
    assert_healthy(&env, Arc::into_inner(s).unwrap());
}

/// A copy that a write has outdated is given up at once, not completed.
#[test]
fn a_write_ends_the_copy_it_outdates() {
    let env = env();
    let s = holey(&env);
    let files = Mutex::new(Vec::new());
    let done = s.maybe_compact_hot(0.0, 1, &|| {
        let mut files = files.lock().unwrap();
        files.push(copy_file(&env, "db"));
        if files.len() == 3 {
            write(&env, &s, "s-duringaa");
        }
        false
    });
    assert!(done.unwrap());
    let files = files.into_inner().unwrap();
    // The fourth question is whether to stop or to start again.
    let first = files.iter().filter(|f| **f == files[0]).count();
    assert!(first == 4 && files.len() > 8, "{files:?}");
    assert!(has(
        &s,
        &SessionId::try_from("s-duringaa".to_string()).unwrap()
    ));
    assert_healthy(&env, s);
}

/// Readers see a commit a moment before it is counted. A copy that lacks it
/// must not take the place of the store in that moment.
#[test]
fn a_write_that_is_not_counted_yet_is_kept() {
    let env = env();
    let s = holey(&env);
    let asked = AtomicU64::new(0);
    let done = thread::scope(|scope| {
        s.maybe_compact_hot(0.0, 1, &|| {
            if asked.fetch_add(1, Ordering::SeqCst) == 2 {
                s.arm(Seam::PauseAfterCommit);
                scope.spawn(|| write(&env, &s, "s-duringaa"));
                s.wait_paused();
                scope.spawn(|| {
                    // Counted while the exchange waits for the writer.
                    wait_for_exchange(&env);
                    thread::sleep(Duration::from_millis(100));
                    s.release();
                });
            }
            false
        })
    });
    assert!(done.unwrap());
    assert!(has(
        &s,
        &SessionId::try_from("s-duringaa".to_string()).unwrap()
    ));
    assert_healthy(&env, s);
}

#[test]
fn a_file_that_does_not_open_is_taken_back() {
    let env = env();
    let s = holey(&env);
    let rows = dump(&env.db());
    s.arm(Seam::CompactReopenFails);
    assert_eq!(compact(&s).unwrap_err().code, Code::Unknown);
    assert!(tmp_is_empty(&env));
    assert_eq!(dump(&env.db()), rows);
    write(&env, &s, "s-writable");
    assert!(compact(&s).unwrap(), "the next pass succeeds");
    assert_healthy(&env, s);
}

/// During the exchange the handle has no connection to the store. When it
/// does not get one again, nothing may be written through it, and both files
/// stay for whoever has to repair this.
#[test]
fn a_handle_without_its_store_refuses_writes() {
    let reopen_fails = [Seam::CompactReopenFails, Seam::CompactReopenFails];
    for (seams, message) in [
        (&reopen_fails[..], Some("put_back")),
        (&[Seam::CompactPanics], None),
    ] {
        let env = env();
        let s = holey(&env);
        let rows = dump(&env.db());
        seams.iter().for_each(|seam| s.arm(seam.clone()));
        let done = panic::catch_unwind(AssertUnwindSafe(|| compact(&s)));
        match message {
            Some(key) => assert!(detail(&done.unwrap().unwrap_err(), key).is_some()),
            None => assert!(done.is_err()),
        }
        let mark = s.set_mark(&sid(), MarkState::Done, None, MarkByKind::Agent, t(80));
        assert_reason(&mark.unwrap_err(), Code::Unknown, "poisoned");
        assert!(has(&s, &sid()));
        assert!(!tmp_is_empty(&env));
        s.close().unwrap();
        assert_eq!(dump(&env.db()), rows);
        assert_healthy(&env, env.open());
    }
}

#[test]
fn opens_and_reads_wait_for_the_exchange() {
    let env = env();
    let s = Arc::new(holey(&env));
    s.arm(Seam::CompactPauseInExchange);
    let done = thread::spawn({
        let s = s.clone();
        move || compact(&s).unwrap()
    });
    s.wait_paused();
    assert_eq!(s.writer_status().hold.unwrap().op, "compact");
    let root = env.root.clone();
    let open = thread::spawn(move || has(&Store::open_read_only(&root).unwrap(), &sid()));
    let read = thread::spawn({
        let s = s.clone();
        move || has(&s, &sid())
    });
    let mark = thread::spawn({
        let s = s.clone();
        move || {
            s.set_mark(&sid(), MarkState::Done, None, MarkByKind::Agent, t(80))
                .unwrap()
        }
    });
    thread::sleep(Duration::from_millis(200));
    assert!(!open.is_finished() && !read.is_finished() && !mark.is_finished());
    s.release();
    assert!(done.join().unwrap());
    assert!(open.join().unwrap() && read.join().unwrap());
    mark.join().unwrap();
    assert!(s.mark(&sid()).unwrap().is_some());
    assert_healthy(&env, Arc::into_inner(s).unwrap());
}

#[test]
fn a_stop_ends_the_compaction_and_leaves_nothing_behind() {
    let env = env();
    let s = holey(&env);
    let rows = dump(&env.db());
    let asked = AtomicU64::new(0);
    // Each table is copied first, and later compared.
    let tables = rows.len() as u64;
    for n in [0, tables / 2, tables + tables / 2] {
        asked.store(0, Ordering::SeqCst);
        let stop = || asked.fetch_add(1, Ordering::SeqCst) >= n;
        assert!(!s.maybe_compact_hot(0.0, 1, &stop).unwrap());
        assert!(tmp_is_empty(&env));
        assert_eq!(dump(&env.db()), rows);
    }
    assert_healthy(&env, s);
}

/// What is committed after the exchange has to go into the WAL that belongs
/// to the new file: a crash leaves nothing else.
#[test]
fn a_commit_after_the_exchange_survives_a_crash() {
    if is_child() {
        let root = env_path("STRATA_ROOT");
        let s = Store::open(&root, &[&env_path("STRATA_CHECKOUT")]).unwrap();
        assert!(compact(&s).unwrap());
        s.set_mark(&sid(), MarkState::Done, None, MarkByKind::Agent, t(80))
            .unwrap();
        std::process::abort();
    }
    let env = env();
    holey(&env).close().unwrap();
    let before = fs::metadata(env.db()).unwrap().len();
    let vars = child_env(&env);
    let vars: Vec<(&str, &str)> = vars.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let out = run_child("a_commit_after_the_exchange_survives_a_crash", &vars);
    assert!(out.status.code().is_none(), "{out:?}");
    assert!(fs::metadata(env.db()).unwrap().len() < before);

    let s = env.open();
    assert!(s.mark(&sid()).unwrap().is_some());
    assert_healthy(&env, s);
}

/// `abort()` after each step of the exchange, in a child process.
#[test]
fn a_crash_in_the_exchange_loses_nothing() {
    if is_child() {
        let n = std::env::var(CHILD_MODE).unwrap().parse().unwrap();
        let s = Store::open(&env_path("STRATA_ROOT"), &[&env_path("STRATA_CHECKOUT")]).unwrap();
        s.arm(Seam::CompactAbortAfter { n });
        let _ = compact(&s);
        let _ = std::io::stderr().write_all(b"the child did not abort\n");
        std::process::exit(3);
    }
    for step in 1..=4u32 {
        let env = env();
        holey(&env).close().unwrap();
        let rows = dump(&env.db());
        let before = fs::metadata(env.db()).unwrap().len();
        let step_text = step.to_string();
        let vars = child_env(&env);
        let mut vars: Vec<(&str, &str)> = vars.iter().map(|(k, v)| (*k, v.as_str())).collect();
        vars.push((CHILD_MODE, &step_text));
        let out = run_child("a_crash_in_the_exchange_loses_nothing", &vars);
        assert!(out.status.code().is_none(), "step {step}: {out:?}");
        assert!(!tmp_is_empty(&env), "step {step}: the other file is there");

        let s = env.open();
        assert_eq!(dump(&env.db()), rows, "step {step}");
        let swapped = fs::metadata(env.db()).unwrap().len() < before;
        assert_eq!(swapped, step >= 3, "step {step}");
        // The next pass clears what the crash left, and compacts if needed.
        assert_eq!(compact(&s).unwrap(), !swapped, "step {step}");
        assert!(tmp_is_empty(&env), "step {step}");
        assert_eq!(dump(&env.db()), rows, "step {step}");
        assert_healthy(&env, s);
    }
}
