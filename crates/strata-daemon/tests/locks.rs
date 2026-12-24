//! daemon.md Task 2: repo write lock, session queue, `Busy` only before the
//! first visible write. These drive `Locks` with stand-in handlers (each
//! thread is one request with its own `RequestScope`, like the server's
//! request threads); the RPC-level versions of the in-flight cases run in
//! tests/daemon.rs against the real handlers.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use strata_daemon::locks::{
    Locks, Origin, RequestScope, mark_visible, request_checkouts, with_subject,
    with_yield_to_others, with_yield_to_requests,
};
use strata_daemon::{DaemonWarning, LockHold};
use strata_session::observe::{self, RequestTag};
use strata_types::{Code, RepoName, SessionId, StrataError};

const WAIT: Duration = Duration::from_millis(300);

fn rn(s: &str) -> RepoName {
    RepoName::try_from(s.to_string()).unwrap()
}

fn sid(s: &str) -> SessionId {
    SessionId::try_from(format!("s-{s}")).unwrap()
}

fn locks() -> Arc<Locks> {
    Arc::new(Locks::new([rn("front"), rn("tool")], WAIT))
}

#[test]
fn acquiring_repo_lock_clears_only_its_expired_long_wait() {
    use strata_deps::RepoWriteLock;
    let locks = locks();
    let session = sid("aaaaaaaa");
    let other = sid("bbbbbbbb");
    let attempt = std::time::SystemTime::now() - Duration::from_secs(60);
    {
        let _scope = RequestScope::begin("sync", Some(session.clone()));
        locks.record_long_wait(&rn("tool"), attempt);
        locks.record_long_wait(&rn("front"), attempt);
    }
    {
        let _scope = RequestScope::begin("sync", Some(other));
        locks.record_long_wait(&rn("tool"), attempt);
    }
    {
        let _scope = RequestScope::begin("publish", Some(session.clone()));
        locks.record_long_wait(&rn("tool"), attempt);
    }
    assert_eq!(locks.long_waits().len(), 4);
    let _scope = RequestScope::begin("sync", Some(session.clone()));
    let error = StrataError::new(Code::Conflict, "operation refused after acquiring lock");
    let result: strata_daemon::Result<()> = locks.with_repo(&rn("tool"), || {
        let waits = locks.long_waits();
        assert_eq!(waits.len(), 3, "{waits:?}");
        assert!(!waits.iter().any(|wait| matches!(wait,
            DaemonWarning::LongWait { repo: Some(repo), session: Some(s), method, .. }
                if repo == &rn("tool") && s == &session && method == "sync"
        )));
        Err(error.clone())
    });
    assert_eq!(result.unwrap_err(), error);
    assert_eq!(
        locks.long_waits().len(),
        3,
        "other waits remain after the lock is released"
    );
}

fn wait_until(what: &str, f: impl Fn() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "timed out waiting for {what}"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

/// A request thread: `RequestScope::begin(method, session)` then `f`.
fn request<T: Send + 'static>(
    method: &'static str,
    session: Option<SessionId>,
    f: impl FnOnce() -> T + Send + 'static,
) -> thread::JoinHandle<T> {
    thread::spawn(move || {
        let _scope = RequestScope::begin(method, session);
        f()
    })
}

#[test]
fn concurrent_checkpoints_same_session_serialize() {
    let l = locks();
    let s = sid("aaaaaaaa");
    let log = Arc::new(Mutex::new(Vec::new()));
    let (l1, s1, g1) = (l.clone(), s.clone(), log.clone());
    let first = request("checkpoint", Some(s.clone()), move || {
        l1.with_sessions(&[s1], || {
            g1.lock().unwrap().push("cp1 start");
            thread::sleep(Duration::from_millis(150));
            g1.lock().unwrap().push("cp1 end");
            Ok(())
        })
    });
    wait_until("cp1 in flight", || l.in_flight(&s).is_some());
    let (l2, s2, g2) = (l.clone(), s.clone(), log.clone());
    let second = request("checkpoint", Some(s.clone()), move || {
        l2.with_sessions(&[s2], || {
            g2.lock().unwrap().push("cp2");
            Ok(())
        })
    });
    // The second queues behind the first (150 ms < the 300 ms bound): it
    // is neither refused nor does it cancel the first.
    wait_until("cp2 queued", || l.queued(&s) == 1);
    first.join().unwrap().unwrap();
    second.join().unwrap().unwrap();
    assert_eq!(*log.lock().unwrap(), ["cp1 start", "cp1 end", "cp2"]);
    // With the request marked visible (a checkpoint whose hook already
    // wrote), the second waits it out and runs in arrival order.
    let log = Arc::new(Mutex::new(Vec::new()));
    let (l1, s1, g1) = (l.clone(), s.clone(), log.clone());
    let first = request("checkpoint", Some(s.clone()), move || {
        l1.with_sessions(&[s1], || {
            g1.lock().unwrap().push(1);
            thread::sleep(Duration::from_millis(600));
            Ok(())
        })
    });
    wait_until("in flight", || l.in_flight(&s).is_some());
    let mut hs = Vec::new();
    for n in 2..=4 {
        let (l2, s2, g2) = (l.clone(), s.clone(), log.clone());
        hs.push(request("checkpoint", Some(s.clone()), move || {
            mark_visible();
            l2.with_sessions(&[s2], || {
                g2.lock().unwrap().push(n);
                Ok(())
            })
        }));
        wait_until("queued", || l.queued(&s) == n - 1);
    }
    first.join().unwrap().unwrap();
    for h in hs {
        h.join().unwrap().unwrap();
    }
    assert_eq!(*log.lock().unwrap(), [1, 2, 3, 4]);
    // types.md has no InFlight code.
    assert!(!format!("{:?}", Code::Busy).contains("InFlight"));
}

#[test]
fn rm_queued_behind_in_flight_checkpoint() {
    let l = locks();
    let s = sid("bbbbbbbb");
    let done = Arc::new(AtomicU32::new(0));
    let (l1, s1, d1) = (l.clone(), s.clone(), done.clone());
    let cp = request("checkpoint", Some(s.clone()), move || {
        l1.with_sessions(&[s1], || {
            thread::sleep(Duration::from_millis(200));
            d1.store(1, Ordering::SeqCst);
            Ok(())
        })
    });
    wait_until("cp in flight", || l.in_flight(&s).is_some());
    let (l2, s2, d2) = (l.clone(), s.clone(), done.clone());
    let rm = request("rm", Some(s.clone()), move || {
        l2.with_sessions(&[s2], || Ok(d2.load(Ordering::SeqCst)))
    });
    cp.join().unwrap().unwrap();
    // rm ran after the checkpoint completed; it was not Busy (200 ms < wait).
    assert_eq!(rm.join().unwrap().unwrap(), 1);
}

#[test]
fn status_does_not_wait_on_write_lock() {
    let l = locks();
    let (l1, b) = (l.clone(), Arc::new(Barrier::new(2)));
    let b1 = b.clone();
    let holder = request("publish", None, move || {
        l1.with_repo(&rn("tool"), || {
            b1.wait();
            thread::sleep(Duration::from_millis(1500));
            Ok(())
        })
    });
    b.wait();
    // Read-only paths never touch the locks: they only read the holds.
    let t = Instant::now();
    for m in [
        "status",
        "grep",
        "files",
        "diff",
        "deps_list",
        "daemon_status",
    ] {
        let l2 = l.clone();
        let holds = request(m, None, move || l2.holds()).join().unwrap();
        assert_eq!(holds.len(), 1, "{m}");
        assert_eq!(holds[0].method, "publish");
    }
    assert!(t.elapsed() < Duration::from_secs(1));
    holder.join().unwrap().unwrap();
}

#[test]
fn busy_only_before_first_write() {
    let l = locks();
    let b = Arc::new(Barrier::new(2));
    let (l1, b1) = (l.clone(), b.clone());
    let holder = request("publish", None, move || {
        l1.with_repo(&rn("tool"), || {
            b1.wait();
            thread::sleep(Duration::from_millis(900));
            Ok(())
        })
    });
    b.wait();
    // Not yet written: Busy after the bound, and `f` never ran.
    let ran = Arc::new(AtomicU32::new(0));
    let (l2, r2) = (l.clone(), ran.clone());
    let t = Instant::now();
    let e = request("assign", None, move || {
        l2.with_repo(&rn("tool"), || {
            r2.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    })
    .join()
    .unwrap()
    .unwrap_err();
    assert_eq!(e.code, Code::Busy);
    assert_eq!(e.detail.as_ref().unwrap()["reason"], "lock_wait");
    assert!(t.elapsed() >= WAIT);
    assert_eq!(ran.load(Ordering::SeqCst), 0);
    // Already written: the same hold is waited out.
    let (l3, r3) = (l.clone(), ran.clone());
    let r = request("new", None, move || {
        mark_visible();
        l3.with_repo(&rn("tool"), || {
            r3.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    })
    .join()
    .unwrap();
    r.unwrap();
    assert_eq!(ran.load(Ordering::SeqCst), 1);
    holder.join().unwrap().unwrap();
    // A second take of the same request is unbounded too (only the first
    // take before a write is bounded).
    let b = Arc::new(Barrier::new(2));
    let (l1, b1) = (l.clone(), b.clone());
    let holder = request("publish", None, move || {
        l1.with_repo(&rn("front"), || {
            b1.wait();
            thread::sleep(Duration::from_millis(700));
            Ok(())
        })
    });
    b.wait();
    let l4 = l.clone();
    request("gc", None, move || {
        l4.with_repo(&rn("tool"), || Ok(()))?;
        l4.with_repo(&rn("front"), || Ok(()))
    })
    .join()
    .unwrap()
    .unwrap();
    holder.join().unwrap().unwrap();
}

#[test]
fn locks_released_on_return_error_and_panic() {
    let l = locks();
    let s = sid("cccccccc");
    // Normal return.
    let _scope = RequestScope::begin("checkpoint", Some(s.clone()));
    l.with_sessions(std::slice::from_ref(&s), || {
        l.with_repo(&rn("tool"), || Ok(()))
    })
    .unwrap();
    // Err: passed through unchanged.
    let orig = StrataError::new(Code::Conflict, "boom");
    let e = l
        .with_sessions(std::slice::from_ref(&s), || {
            l.with_repo(&rn("tool"), || Err::<(), _>(orig.clone()))
        })
        .unwrap_err();
    assert_eq!(e, orig);
    drop(_scope);
    // Panic inside both.
    let (l1, s1) = (l.clone(), s.clone());
    let p = request("checkpoint", Some(s.clone()), move || {
        let _ = l1.with_sessions(&[s1], || {
            l1.with_repo(&rn("tool"), || -> strata_daemon::Result<()> {
                panic!("handler panic")
            })
        });
    })
    .join();
    assert!(p.is_err());
    assert!(l.holds().is_empty());
    assert!(l.in_flight(&s).is_none());
    // Next requests are not Busy (no poison) and get the locks at once.
    let (l2, s2) = (l.clone(), s.clone());
    let t = Instant::now();
    request("rm", Some(s.clone()), move || {
        l2.with_sessions(&[s2], || l2.with_repo(&rn("tool"), || Ok(())))
    })
    .join()
    .unwrap()
    .unwrap();
    assert!(t.elapsed() < WAIT);
}

#[test]
fn repo_write_lock_is_first_come_first_served() {
    let l = locks();
    let order = Arc::new(Mutex::new(Vec::new()));
    let b = Arc::new(Barrier::new(2));
    let (l1, b1) = (l.clone(), b.clone());
    let holder = request("publish", None, move || {
        l1.with_repo(&rn("tool"), || {
            b1.wait();
            thread::sleep(Duration::from_millis(400));
            Ok(())
        })
    });
    b.wait();
    let mut hs = Vec::new();
    for n in 0..5 {
        let (l2, o2) = (l.clone(), order.clone());
        hs.push(request("assign", None, move || {
            mark_visible();
            l2.with_repo(&rn("tool"), || {
                o2.lock().unwrap().push(n);
                Ok(())
            })
        }));
        wait_until("queued", || l.repo_waiting(&rn("tool")) == n + 1);
    }
    holder.join().unwrap().unwrap();
    for h in hs {
        h.join().unwrap().unwrap();
    }
    assert_eq!(*order.lock().unwrap(), [0, 1, 2, 3, 4]);
}

#[test]
fn shutdown_fails_queued_lets_holder_finish() {
    let l = locks();
    let s = sid("dddddddd");
    let b = Arc::new(Barrier::new(2));
    let (l1, s1, b1) = (l.clone(), s.clone(), b.clone());
    let holder = request("checkpoint", Some(s.clone()), move || {
        l1.with_sessions(&[s1], || {
            b1.wait();
            thread::sleep(Duration::from_millis(400));
            Ok("finished")
        })
    });
    b.wait();
    let (l2, s2) = (l.clone(), s.clone());
    let queued = request("rm", Some(s.clone()), move || {
        mark_visible();
        l2.with_sessions(&[s2], || Ok("ran"))
    });
    wait_until("queued", || l.queued(&s) == 1);
    l.shutdown();
    let e = queued.join().unwrap().unwrap_err();
    assert_eq!(e.code, Code::ReadOnly);
    assert_eq!(e.detail.as_ref().unwrap()["reason"], "shutting_down");
    assert_eq!(holder.join().unwrap().unwrap(), "finished");
    // After shutdown every new take is refused.
    let l3 = l.clone();
    let e = request("assign", None, move || l3.with_repo(&rn("tool"), || Ok(())))
        .join()
        .unwrap()
        .unwrap_err();
    assert_eq!(e.code, Code::ReadOnly);
}

#[test]
fn long_hold_named_in_status() {
    let l = locks();
    let b = Arc::new(Barrier::new(2));
    let (l1, b1) = (l.clone(), b.clone());
    let s = sid("eeeeeeee");
    let holder = request("deps_approve", Some(s.clone()), move || {
        l1.with_repo(&rn("tool"), || {
            b1.wait();
            thread::sleep(WAIT + Duration::from_millis(300));
            Ok(())
        })
    });
    b.wait();
    assert!(l.long_holds().is_empty());
    let before = std::time::SystemTime::now();
    thread::sleep(WAIT + Duration::from_millis(100));
    let w = l.long_holds();
    assert_eq!(w.len(), 1);
    match &w[0] {
        DaemonWarning::LongHold {
            repo,
            method,
            since,
            origin,
            session,
        } => {
            assert_eq!(repo, &rn("tool"));
            assert_eq!(method, "deps_approve");
            assert!(*since <= before);
            assert_eq!(*origin, Some(Origin::Request));
            assert_eq!(session.as_ref(), Some(&s));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(l.holds()[0].session.as_ref(), Some(&s));
    holder.join().unwrap().unwrap();
    assert!(l.long_holds().is_empty());
}

#[test]
fn concurrent_sessions_different_files_all_commit() {
    // Different sessions never wait on each other's queues.
    let l = locks();
    let b = Arc::new(Barrier::new(8));
    let hs: Vec<_> = (0..8)
        .map(|n| {
            let (l1, b1) = (l.clone(), b.clone());
            let s = sid(&format!("{}aaaaaaa", (b'a' + n as u8) as char));
            request("checkpoint", Some(s.clone()), move || {
                l1.with_sessions(&[s], || {
                    b1.wait(); // all eight are inside at once
                    Ok(n)
                })
            })
        })
        .collect();
    let mut got: Vec<i32> = hs.into_iter().map(|h| h.join().unwrap().unwrap()).collect();
    got.sort();
    assert_eq!(got, (0..8).collect::<Vec<_>>());
}

#[test]
fn concurrent_sessions_are_not_refused_for_a_sibling() {
    let l = locks();
    let a = sid("ffffffff");
    let b = sid("gggggggg");
    let bar = Arc::new(Barrier::new(2));
    let (l1, a1, bar1) = (l.clone(), a.clone(), bar.clone());
    let sibling = request("rm", Some(a.clone()), move || {
        l1.with_sessions(&[a1], || {
            bar1.wait();
            thread::sleep(Duration::from_millis(800)); // between two steps
            Ok(())
        })
    });
    bar.wait();
    let (l2, b2) = (l.clone(), b.clone());
    let t = Instant::now();
    request("checkpoint", Some(b.clone()), move || {
        l2.with_sessions(&[b2], || Ok(()))
    })
    .join()
    .unwrap()
    .unwrap();
    assert!(t.elapsed() < Duration::from_millis(300));
    sibling.join().unwrap().unwrap();
}

#[test]
fn status_sees_in_flight_without_cancelling() {
    // The hold sleeps 250ms and the queued rm waits on it. With the shared
    // 300ms WAIT, a loaded runner that stretched the hold to 324ms (CI)
    // made rm return Busy. The test only needs rm to run after the
    // checkpoint, so use a wider wait, as the publish test below does.
    let l = Arc::new(Locks::new(
        [rn("front"), rn("tool")],
        Duration::from_secs(2),
    ));
    let s = sid("hhhhhhhh");
    let b = Arc::new(Barrier::new(2));
    let (l1, s1, b1) = (l.clone(), s.clone(), b.clone());
    let cp = request("checkpoint", Some(s.clone()), move || {
        l1.with_sessions(&[s1], || {
            b1.wait();
            thread::sleep(Duration::from_millis(250));
            Ok("committed")
        })
    });
    b.wait();
    let l2 = l.clone();
    let s2 = s.clone();
    assert_eq!(
        request("status", None, move || l2.in_flight(&s2))
            .join()
            .unwrap()
            .as_deref(),
        Some("checkpoint")
    );
    let (l3, s3) = (l.clone(), s.clone());
    let rm = request("rm", Some(s.clone()), move || {
        l3.with_sessions(&[s3], || Ok(()))
    });
    assert_eq!(cp.join().unwrap().unwrap(), "committed");
    rm.join().unwrap().unwrap();
}

#[test]
fn checkpoint_during_publish_does_not_cancel() {
    // publish holds the session's queue place (PublishLocks::with_sessions)
    // and the repo lock while it fetches/checks/commits/pushes; a
    // same-session checkpoint and rm queue and run afterwards, and publish
    // returns its own result.
    use strata_publish::PublishLocks;
    // The shared WAIT is 300ms and the hold sleeps 250ms. On a loaded
    // hosted runner the preamble before that sleep can push the hold
    // past 300ms (CI saw 387ms), so the queued checkpoint returns Busy.
    // This test only needs them to run after publish; use a wider wait.
    let l = Arc::new(Locks::new(
        [rn("front"), rn("tool")],
        Duration::from_secs(2),
    ));
    let s = sid("iiiiiiii");
    let b = Arc::new(Barrier::new(2));
    let (l1, s1, b1) = (l.clone(), s.clone(), b.clone());
    let publish = request("publish", None, move || {
        let pl: &dyn PublishLocks = l1.as_ref();
        pl.with_sessions(&[s1], &mut || {
            pl.with_repo(&rn("tool"), &mut || {
                b1.wait();
                thread::sleep(Duration::from_millis(250));
                Ok(())
            })?
        })
    });
    b.wait();
    let order = Arc::new(Mutex::new(Vec::new()));
    let mut hs = Vec::new();
    for m in ["checkpoint", "rm"] {
        let (l2, s2, o2) = (l.clone(), s.clone(), order.clone());
        hs.push(request(m, Some(s.clone()), move || {
            l2.with_sessions(&[s2], || {
                o2.lock().unwrap().push(m);
                Ok(())
            })
        }));
        wait_until("queued", || l.queued(&s) >= 1);
    }
    publish.join().unwrap().unwrap().unwrap();
    for h in hs {
        h.join().unwrap().unwrap();
    }
    assert_eq!(*order.lock().unwrap(), ["checkpoint", "rm"]);
}

#[test]
fn toolcall_does_not_wait_out_approve_ensure() {
    // deps_approve's cold `ensure_target` runs under the repo write lock
    // and the build lock, not the session queues; a ToolCall checkpoint of
    // an affected session takes only its queue place and runs at once.
    let l = locks();
    let s = sid("jjjjjjjj");
    let b = Arc::new(Barrier::new(2));
    let (l1, b1) = (l.clone(), b.clone());
    let approve = request("deps_approve", None, move || {
        l1.with_repo(&rn("tool"), || {
            b1.wait();
            thread::sleep(Duration::from_millis(800)); // the cold install
            Ok(())
        })
    });
    b.wait();
    let (l2, s2) = (l.clone(), s.clone());
    let t = Instant::now();
    request("checkpoint", Some(s.clone()), move || {
        l2.with_sessions(&[s2], || Ok(()))
    })
    .join()
    .unwrap()
    .unwrap();
    assert!(t.elapsed() < Duration::from_millis(300));
    approve.join().unwrap().unwrap();
}

#[test]
fn reentrant_repo_take_is_refused_not_deadlocked() {
    let l = locks();
    let _scope = RequestScope::begin("publish", None);
    let e = l
        .with_repo(&rn("tool"), || l.with_repo(&rn("tool"), || Ok(())))
        .unwrap_err();
    assert_eq!(e.detail.unwrap()["reason"], "reentrant");
    let e = l.with_repo(&rn("nope"), || Ok(())).unwrap_err();
    assert_eq!(e.code, Code::NoSuchRepo);
}

/// Review-2 N5: `with_sessions_until` bounds every take by the one
/// deadline, also a request's second take (which `with_sessions` leaves
/// unbounded): a queue held past the deadline is `Busy` at the deadline,
/// and `f` never runs.
#[test]
fn with_sessions_until_bounds_a_later_take_by_the_deadline() {
    let l = locks();
    let (a, b) = (sid("aaaaaaaa"), sid("bbbbbbbb"));
    let (l1, b1) = (l.clone(), b.clone());
    let holder = request("checkpoint", Some(b.clone()), move || {
        l1.with_sessions(&[b1], || {
            thread::sleep(Duration::from_millis(1500));
            Ok(())
        })
    });
    wait_until("b held", || l.in_flight(&b).is_some());
    let (l2, a2, b2) = (l.clone(), a.clone(), b.clone());
    let waiter = request("rm", Some(a.clone()), move || {
        // The request's first take (bounded as always).
        l2.with_sessions(&[a2], || Ok(())).unwrap();
        let t = Instant::now();
        let r = l2.with_sessions_until(&[b2], t + Duration::from_millis(200), || Ok(()));
        (r, t.elapsed())
    });
    let (r, took) = waiter.join().unwrap();
    let e: StrataError = r.expect_err("the take times out");
    assert_eq!(e.code, Code::Busy, "{e:?}");
    assert!(
        took < Duration::from_millis(1000),
        "bounded by the deadline, took {took:?}"
    );
    holder.join().unwrap().unwrap();
}

/// Review-3 R5: the guarded step never starts after the deadline. An
/// already expired deadline on a free queue is `Busy` (the zero-bound take
/// alone would succeed), and so is a flag that clears only after the
/// deadline; in both cases `f` does not run.
#[test]
fn guarded_step_does_not_start_after_the_deadline() {
    use strata_daemon::resolve::guarded_until;
    let l = locks();
    let s = sid("dddddddd");
    let ran = AtomicU32::new(0);
    let step = || {
        ran.fetch_add(1, Ordering::SeqCst);
        Ok(())
    };
    let _scope = RequestScope::begin("rm", Some(s.clone()));
    // Expired deadline, free queue, clear flag.
    let past = Instant::now() - Duration::from_millis(1);
    let e = guarded_until(&l, &s, past, || Ok(false), step).unwrap_err();
    assert_eq!(e.code, Code::Busy, "{e:?}");
    assert_eq!(e.detail.as_ref().unwrap()["reason"], "lock_wait");
    // The flag clears only as the deadline passes: the last poll (taken
    // after the deadline) sees it clear, so the flag wait returns Ok late.
    let deadline = Instant::now() + Duration::from_millis(100);
    let flag_late = || {
        thread::sleep(
            deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(5),
        );
        Ok(false)
    };
    let t = Instant::now();
    let e = guarded_until(&l, &s, deadline, flag_late, step).unwrap_err();
    assert_eq!(e.code, Code::Busy, "{e:?}");
    assert_eq!(e.detail.as_ref().unwrap()["reason"], "lock_wait");
    assert!(t.elapsed() < Duration::from_millis(1000));
    assert_eq!(ran.load(Ordering::SeqCst), 0, "the step never ran");
    // Before the deadline, with everything free, it runs.
    guarded_until(&l, &s, Instant::now() + WAIT, || Ok(false), step).unwrap();
    assert_eq!(ran.load(Ordering::SeqCst), 1);
}

#[test]
fn snapshots_expose_waiters_and_unbounded_waits_yield_background_holders() {
    use std::sync::atomic::AtomicBool;
    for repo_wait in [false, true] {
        let l = locks();
        let s = sid("aaaaaaaa");
        let r = rn("tool");
        let yield_to = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let (l1, s1, r1, y1, rel) = (
            l.clone(),
            s.clone(),
            r.clone(),
            yield_to.clone(),
            release.clone(),
        );
        let holder = thread::spawn(move || {
            strata_daemon::locks::with_yield(y1, || {
                l1.try_session(&s1, "old_tree", || {
                    l1.try_repo(&r1, "old_tree", || {
                        while !rel.load(Ordering::SeqCst) {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Ok(())
                    })
                })
                .unwrap()
                .unwrap();
            })
        });
        wait_until("background holder", || {
            l.holds().iter().any(|h| h.method == "old_tree")
        });
        assert!(l.try_repo(&r, "probe", || Ok(())).is_err());
        assert!(l.try_session(&s, "probe", || Ok(())).is_none());
        assert!(
            !yield_to.load(Ordering::SeqCst),
            "zero-bound probes do not yield"
        );
        let (l2, s2, r2) = (l.clone(), s.clone(), r.clone());
        let waiter = request("sync", Some(s.clone()), move || {
            mark_visible();
            if repo_wait {
                l2.with_repo(&r2, || Ok(()))
            } else {
                l2.with_sessions(&[s2], || Ok(()))
            }
        });
        wait_until("yield requested", || yield_to.load(Ordering::SeqCst));
        thread::sleep(WAIT + Duration::from_millis(40));
        let start = Instant::now();
        let snapshot = l.queue_snapshot();
        assert!(start.elapsed() < Duration::from_millis(100));
        assert_eq!(snapshot[0]["holder"], "old_tree");
        if !repo_wait {
            assert_eq!(snapshot[0]["queued"], serde_json::json!(["sync"]));
        }
        assert!(
            l.long_waits()
                .iter()
                .any(|w| matches!(w,DaemonWarning::LongWait{method,..} if method=="sync"))
        );
        release.store(true, Ordering::SeqCst);
        holder.join().unwrap();
        waiter.join().unwrap().unwrap();
        assert!(l.long_waits().is_empty());
    }
}

/// The hold of "tool" as seen from inside it.
fn held(
    l: &Locks,
    take: impl FnOnce(
        &dyn Fn() -> strata_daemon::Result<Vec<LockHold>>,
    ) -> strata_daemon::Result<Vec<LockHold>>,
) -> LockHold {
    let hs = take(&|| Ok(l.holds())).unwrap();
    assert_eq!(hs.len(), 1, "{hs:?}");
    hs[0].clone()
}

/// Status-bar §3.1, §11.1: a hold's origin is whether the taking thread
/// works for a request (its request scope, or only the session layer's
/// request tag on a dispatch worker), never whether the take waits.
#[test]
fn holder_origin_request_vs_background_at_the_locks() {
    let l = locks();
    let tool = rn("tool");
    // A request's zero-wait take (RPC `publish_plan`): request.
    let (l1, t1) = (l.clone(), tool.clone());
    let h = request("publish_plan", None, move || {
        held(&l1, |f| l1.try_repo(&t1, "publish_plan", f))
    })
    .join()
    .unwrap();
    assert_eq!(
        (h.method.as_str(), h.origin),
        ("publish_plan", Some(Origin::Request))
    );
    // Background takes, waiting (main-sync, reconcile gc) or not (catch-up).
    let (l1, t1) = (l.clone(), tool.clone());
    let h = thread::spawn(move || held(&l1, |f| l1.with_repo(&t1, f)))
        .join()
        .unwrap();
    assert_eq!(
        (h.method.as_str(), h.origin, h.session),
        ("daemon", Some(Origin::Background), None)
    );
    let (l1, t1) = (l.clone(), tool.clone());
    let h = thread::spawn(move || held(&l1, |f| l1.try_repo(&t1, "catch_up", f)))
        .join()
        .unwrap();
    assert_eq!(
        (h.method.as_str(), h.origin),
        ("catch_up", Some(Origin::Background))
    );
    // A `new`/`add` worker: no request scope, only the inherited tag.
    let (l1, t1, s) = (l.clone(), tool.clone(), sid("aaaaaaaa"));
    let h = thread::spawn(move || {
        let _tag = observe::enter(
            Some(RequestTag {
                method: "add".into(),
                session: Some(s),
                id: 7,
            }),
            None,
        );
        held(&l1, |f| l1.with_repo(&t1, f))
    })
    .join()
    .unwrap();
    assert_eq!(
        (h.method.as_str(), h.origin, h.session),
        ("add", Some(Origin::Request), Some(sid("aaaaaaaa")))
    );
    assert!(h.elapsed_ms.is_some());
}

/// Status-bar §3.1, §12.7: `with_subject` names the session on the hold, on
/// `LongHold` and on a waiter's Busy, nests and restores; the waiting
/// request's own session stays in `LongWait`.
#[test]
fn subject_names_the_hold_and_nests_without_touching_long_waits() {
    let l = locks();
    let tool = rn("tool");
    let (outer, inner) = (sid("aaaaaaaa"), sid("bbbbbbbb"));
    let (l1, t1, o1, i1) = (l.clone(), tool.clone(), outer.clone(), inner.clone());
    let sessions = thread::spawn(move || {
        let shown = || held(&l1, |f| l1.try_repo(&t1, "catch_up", f)).session;
        let nested = with_subject(Some(o1), || {
            let inner = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                with_subject(Some(i1), || {
                    let s = shown();
                    std::panic::panic_any(s)
                })
            }));
            let inner = *inner.unwrap_err().downcast::<Option<SessionId>>().unwrap();
            (shown(), inner, shown())
        });
        (nested, shown())
    })
    .join()
    .unwrap();
    assert_eq!(
        sessions,
        (
            (
                Some(outer.clone()),
                Some(inner.clone()),
                Some(outer.clone())
            ),
            None
        ),
        "nested subjects restore, also on unwind, and none is left after"
    );

    // A catch-up move of `outer` holds the lock.
    let b = Arc::new(Barrier::new(2));
    let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (l1, t1, o1, b1, r1) = (
        l.clone(),
        tool.clone(),
        outer.clone(),
        b.clone(),
        release.clone(),
    );
    let holder = thread::spawn(move || {
        with_subject(Some(o1), || {
            l1.try_repo(&t1, "catch_up", || {
                b1.wait();
                while !r1.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(2));
                }
                Ok(())
            })
        })
    });
    b.wait();
    // A waiter that has not written gets Busy naming the moved session.
    let (l2, t2) = (l.clone(), tool.clone());
    let e = request("assign", None, move || l2.with_repo(&t2, || Ok(())))
        .join()
        .unwrap()
        .unwrap_err();
    let d = e.detail.unwrap();
    assert_eq!(
        (d["reason"].as_str(), d["holder"].as_str()),
        (Some("lock_wait"), Some("catch_up"))
    );
    assert_eq!(d["holder_session"], outer.as_str());
    // LongHold names it too, once the background max is passed.
    l.set_background_hold_max(Duration::from_millis(1));
    thread::sleep(Duration::from_millis(5));
    let w = l.long_holds();
    assert!(
        matches!(&w[..], [DaemonWarning::LongHold { method, origin: Some(Origin::Background), session: Some(s), .. }]
            if method == "catch_up" && s == &outer),
        "{w:?}"
    );
    l.set_background_hold_max(strata_daemon::locks::BACKGROUND_HOLD_MAX);
    // A post-visible waiter with a subject of its own: its LongWait keeps
    // the request's session; once it holds, the hold shows the subject.
    let (l3, t3, req_s, sub_s) = (l.clone(), tool.clone(), sid("cccccccc"), sid("dddddddd"));
    let waiter = request("sync", Some(req_s.clone()), move || {
        mark_visible();
        with_subject(Some(sub_s), || l3.with_repo(&t3, || Ok(l3.holds())))
    });
    wait_until("long wait", || {
        l.long_waits().iter().any(|w| {
            matches!(w, DaemonWarning::LongWait { method, session: Some(s), .. } if method == "sync" && s == &req_s)
        })
    });
    release.store(true, Ordering::SeqCst);
    holder.join().unwrap().unwrap();
    let hs = waiter.join().unwrap().unwrap();
    assert_eq!(hs[0].session, Some(sid("dddddddd")));
    assert_eq!(hs[0].method, "sync");
    assert!(l.long_waits().is_empty());
}

/// Status-bar §3.1, §12.1, Q16: a hold doing exempt long work raises
/// `LongHold` only once that work's step, counted from the take at the
/// earliest, passes the background max; a background hold once the hold
/// passes it; any other request hold after the lock wait, as before. The
/// exempt work is looked up by the holder's request.
#[test]
fn long_hold_rule_by_origin_and_exempt_work() {
    let l = locks();
    let tool = rn("tool");
    let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hold = |method: Option<&'static str>, repo: RepoName| {
        let (l1, r1) = (l.clone(), release.clone());
        let b = Arc::new(Barrier::new(2));
        let b1 = b.clone();
        let take = move || {
            // A request thread carries its tag (id 7), as `Server::handle` sets.
            let _tag = method.map(|m| {
                observe::enter(
                    Some(RequestTag {
                        method: m.into(),
                        session: None,
                        id: 7,
                    }),
                    None,
                )
            });
            l1.with_repo(&repo, || {
                b1.wait();
                while !r1.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(2));
                }
                Ok(())
            })
        };
        let h = match method {
            Some(m) => request(m, None, take),
            None => thread::spawn(take),
        };
        b.wait();
        h
    };
    let publish = hold(Some("publish"), tool.clone());
    let background = hold(None, rn("front"));
    thread::sleep(WAIT + Duration::from_millis(50));
    // Past the lock wait: the request hold is raised, the background one not.
    let raised = |w: &[DaemonWarning]| -> Vec<(String, Option<Origin>)> {
        w.iter()
            .map(|w| match w {
                DaemonWarning::LongHold { repo, origin, .. } => {
                    (repo.as_str().to_string(), *origin)
                }
                other => panic!("{other:?}"),
            })
            .collect()
    };
    assert_eq!(
        raised(&l.long_holds()),
        [("tool".to_string(), Some(Origin::Request))]
    );
    // Exempt work in flight on tool (a move whose step just began): not raised.
    let young = |r: &RepoName, _: Option<u64>| (r == &tool).then_some(Duration::from_millis(1));
    assert!(raised(&l.long_holds_with(&young)).is_empty());
    // Work of the holder's own request only (a session creation of request
    // 7): another request's work does not exempt the hold.
    let own = |r: &RepoName, req: Option<u64>| {
        (r == &tool && req == Some(7)).then_some(Duration::from_millis(1))
    };
    assert!(raised(&l.long_holds_with(&own)).is_empty());
    let other = |r: &RepoName, req: Option<u64>| {
        (r == &tool && req == Some(8)).then_some(Duration::from_millis(1))
    };
    assert_eq!(
        raised(&l.long_holds_with(&other)),
        [("tool".to_string(), Some(Origin::Request))]
    );
    // A step older than the max does not make this young hold long: the
    // step counts from the take at the earliest.
    let old = |r: &RepoName, _: Option<u64>| (r == &tool).then_some(Duration::from_secs(3600));
    assert!(raised(&l.long_holds_with(&old)).is_empty());
    // Once the hold itself passes a (shortened) max, it is raised, as a
    // request hold, and so is the background hold.
    l.set_background_hold_max(WAIT);
    assert_eq!(
        raised(&l.long_holds_with(&old)),
        [
            ("front".to_string(), Some(Origin::Background)),
            ("tool".to_string(), Some(Origin::Request))
        ]
    );
    assert_eq!(
        raised(&l.long_holds_with(&young)),
        [("front".to_string(), Some(Origin::Background))],
        "exempt tool stays quiet; front is past the max"
    );
    release.store(true, Ordering::SeqCst);
    publish.join().unwrap().unwrap();
    background.join().unwrap().unwrap();
    assert!(l.long_holds().is_empty());
}

/// Drain slice 2: the seal's one source for "background work holds a lock".
/// A repo lock and a session queue place held without a request scope are
/// named; a request's hold is not; a released hold disappears.
#[test]
fn background_holders_name_repo_and_queue_holders_but_not_requests() {
    let l = locks();
    assert!(l.background_holders().is_empty());
    let tool = rn("tool");
    let s = sid("aaaaaaaa");
    let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let spawn_hold = |take: Box<dyn FnOnce() + Send>| thread::spawn(take);
    let (l1, t1, r1) = (l.clone(), tool.clone(), release.clone());
    let repo_hold = spawn_hold(Box::new(move || {
        l1.with_repo(&t1, || {
            while !r1.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        })
        .unwrap();
    }));
    let (l2, s2, r2) = (l.clone(), s.clone(), release.clone());
    let queue_hold = spawn_hold(Box::new(move || {
        l2.with_sessions(&[s2], || {
            while !r2.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        })
        .unwrap();
    }));
    let deadline = Instant::now() + Duration::from_secs(5);
    while l.background_holders().len() < 2 {
        assert!(Instant::now() < deadline, "holders never appeared");
        thread::sleep(Duration::from_millis(5));
    }
    let held = l.background_holders();
    let repo = held.iter().find(|h| h.repo.is_some()).unwrap();
    assert_eq!(repo.repo.as_ref(), Some(&tool));
    let queue = held.iter().find(|h| h.repo.is_none()).unwrap();
    assert_eq!(queue.session.as_ref(), Some(&s));
    let snapshot = l.queue_snapshot();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0]["origin"], "background");
    release.store(true, Ordering::SeqCst);
    repo_hold.join().unwrap();
    queue_hold.join().unwrap();
    assert!(l.background_holders().is_empty());

    // A request's own hold is Origin::Request: not a background holder, and
    // the queue snapshot says so.
    let (l3, s3) = (l.clone(), s.clone());
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let request = thread::spawn(move || {
        let _scope = RequestScope::begin("sync", Some(s3.clone()));
        l3.with_sessions(&[s3], || {
            held_tx.send(()).unwrap();
            go_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(())
        })
        .unwrap();
    });
    held_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(l.background_holders().is_empty());
    assert_eq!(l.queue_snapshot()[0]["origin"], "request");
    go_tx.send(()).unwrap();
    request.join().unwrap();
}

/// A catch-up move that holds "tool" until its flag goes up or it is done.
struct Move {
    asked: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    held: thread::JoinHandle<()>,
}

fn a_move(l: &Arc<Locks>) -> Move {
    move_that_frees(l, None)
}

fn move_that_frees(l: &Arc<Locks>, checkout: Option<(SessionId, RepoName)>) -> Move {
    let [asked, done] = [(); 2].map(|()| Arc::new(AtomicBool::new(false)));
    let (l, flag, end) = (l.clone(), asked.clone(), done.clone());
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let held = thread::spawn(move || {
        let hold = || {
            l.try_repo(&rn("tool"), "catch_up", || {
                held_tx.send(()).unwrap();
                wait_until("the move gives way or is done", || {
                    flag.load(Ordering::SeqCst) || end.load(Ordering::SeqCst)
                });
                Ok(())
            })
            .unwrap()
        };
        match checkout {
            Some(checkout) => with_yield_to_others(flag.clone(), checkout, hold),
            None => with_yield_to_requests(flag.clone(), hold),
        }
    });
    held_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    Move { asked, done, held }
}

/// A wait that no take here comes near.
const LONG: Duration = Duration::from_secs(60);

/// A move costs too much to give it up for the daemon's own work.
#[test]
fn a_move_gives_way_to_a_request_and_not_to_background_work() {
    let (l, tool) = (Arc::new(Locks::new([rn("tool")], LONG)), rn("tool"));
    let moving = a_move(&l);
    let (l1, t1) = (l.clone(), tool.clone());
    let background = thread::spawn(move || l1.with_repo(&t1, || Ok(())));
    wait_until("the background take waits", || l.repo_waiting(&tool) == 1);
    thread::sleep(Duration::from_millis(50));
    assert!(!moving.asked.load(Ordering::SeqCst));

    let (l1, t1) = (l.clone(), tool.clone());
    let sync = request("sync", None, move || l1.with_repo(&t1, || Ok(())));
    moving.held.join().unwrap();
    background.join().unwrap().unwrap();
    sync.join().unwrap().unwrap();
}

/// An agent's hook sends a checkpoint after every command. It waits until the
/// move is done, whatever that is for. The one that a publish begins with does
/// not: somebody waits for that publish.
#[test]
fn a_checkpoint_waits_for_a_move_unless_it_is_for_a_publish() {
    let (l, tool) = (Arc::new(Locks::new([rn("tool")], LONG)), rn("tool"));
    let [mine, other] = ["aaaaaaaa", "bbbbbbbb"].map(|s| (sid(s), rn("tool")));
    let checkpoint = |publishes: Vec<(SessionId, RepoName)>| {
        let (l, tool) = (l.clone(), tool.clone());
        request("checkpoint", None, move || {
            request_checkouts(publishes);
            l.with_repo(&tool, || Ok(()))
        })
    };
    for frees in [None, Some(mine)] {
        let moving = move_that_frees(&l, frees);
        let after_command = checkpoint(Vec::new());
        wait_until("the checkpoint waits", || l.repo_waiting(&tool) == 1);
        thread::sleep(Duration::from_millis(50));
        assert!(!moving.asked.load(Ordering::SeqCst), "it was stopped");
        let before_publish = checkpoint(vec![other.clone()]);
        moving.held.join().unwrap();
        assert!(!moving.done.load(Ordering::SeqCst));
        after_command.join().unwrap().unwrap();
        before_publish.join().unwrap().unwrap();
    }
}

/// A move that frees a checkout gives way to every request but one for that
/// checkout. Once such a request waits, the move is finished, whoever else comes.
#[test]
fn a_move_is_finished_for_the_request_that_needs_it() {
    let (l, tool) = (Arc::new(Locks::new([rn("tool")], LONG)), rn("tool"));
    let [mine, other] = ["aaaaaaaa", "bbbbbbbb"].map(|s| (sid(s), rn("tool")));
    let plan = |checkout: &(SessionId, RepoName)| {
        let (l, tool, checkout) = (l.clone(), tool.clone(), checkout.clone());
        request("publish_plan", None, move || {
            request_checkouts(vec![checkout]);
            l.try_repo_yielded(&tool, "publish_plan", || Ok(()))
        })
    };
    let sync = |checkout: &(SessionId, RepoName)| {
        let (l, tool, checkout) = (l.clone(), tool.clone(), checkout.clone());
        request("sync", None, move || {
            request_checkouts(vec![checkout]);
            l.with_repo(&tool, || Ok(()))
        })
    };
    let moving = move_that_frees(&l, Some(mine.clone()));
    plan(&other).join().unwrap().unwrap();
    assert!(moving.asked.load(Ordering::SeqCst));
    moving.held.join().unwrap();

    let moving = move_that_frees(&l, Some(mine.clone()));
    let needs_it = plan(&mine);
    wait_until("the plan waits", || l.repo_waiting(&tool) == 1);
    let next = sync(&other);
    wait_until("the sync waits", || l.repo_waiting(&tool) == 2);
    assert!(!moving.asked.load(Ordering::SeqCst), "it was not finished");
    moving.done.store(true, Ordering::SeqCst);
    moving.held.join().unwrap();
    needs_it.join().unwrap().unwrap();
    next.join().unwrap().unwrap();
}

/// `try_repo_yielded` waits for a holder that lets go for it, and is refused
/// at once behind any other.
#[test]
fn a_plan_waits_for_a_move_and_for_nothing_else() {
    let (l, tool) = (Arc::new(Locks::new([rn("tool")], LONG)), rn("tool"));
    let plan = || {
        let (l, tool) = (l.clone(), tool.clone());
        request("publish_plan", None, move || {
            l.try_repo_yielded(&tool, "publish_plan", || Ok(()))
        })
    };
    let refused = || {
        let start = Instant::now();
        assert_eq!(plan().join().unwrap().unwrap_err().code, Code::Busy);
        assert!(start.elapsed() < LONG / 4, "it waited");
    };
    plan().join().unwrap().expect("a free lock");
    // Another writer holds the lock.
    l.try_repo(&tool, "publish", || {
        refused();
        Ok(())
    })
    .unwrap();
    // A move holds it: the plan has it as soon as the move lets go.
    let moving = a_move(&l);
    plan().join().unwrap().unwrap();
    moving.held.join().unwrap();
    // A move holds it, but another writer is next.
    let moving = a_move(&l);
    let (l1, t1) = (l.clone(), tool.clone());
    let next = thread::spawn(move || l1.with_repo(&t1, || Ok(())));
    wait_until("the next writer waits", || l.repo_waiting(&tool) == 1);
    refused();
    moving.held.join().unwrap();
    next.join().unwrap().unwrap();
}
