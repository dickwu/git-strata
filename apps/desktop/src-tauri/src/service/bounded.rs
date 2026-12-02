//! The bounded child runner (Codex r3 #8, mythos plan slice 1). Every
//! deadlined child the app starts (updater probes, `launchctl`) runs through
//! a [`Slot`]: at most one child per kind is outstanding, and a child that
//! outlives its deadline keeps the slot occupied until it is reaped and both
//! pipe readers have returned. Repeated calls against a hung probe are then
//! refused without spawning, instead of piling up children, reapers and
//! reader threads.

use std::io::{self, Read};
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// One kind of child. `const`-constructible so each kind is a `static`.
pub(crate) struct Slot {
    turn: Mutex<()>,
    /// The pid of a child past its deadline that has not settled yet.
    leftover: Mutex<Option<u32>>,
}

impl Slot {
    pub(crate) const fn new() -> Slot {
        Slot {
            turn: Mutex::new(()),
            leftover: Mutex::new(None),
        }
    }

    fn leftover(&self) -> Option<u32> {
        *self.leftover.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn set_leftover(&self, pid: Option<u32>) {
        *self.leftover.lock().unwrap_or_else(|p| p.into_inner()) = pid;
    }

    /// A child of this kind is running (in a call or past its deadline).
    pub(crate) fn busy(&self) -> bool {
        self.leftover().is_some() || self.turn.try_lock().is_err()
    }

    /// Hold this kind's turn (a test standing in for a running child).
    #[cfg(test)]
    pub(crate) fn occupy(&self) -> std::sync::MutexGuard<'_, ()> {
        self.turn.lock().unwrap()
    }

    /// Stand in for a child left past its deadline (tests only).
    #[cfg(test)]
    pub(crate) fn mark_leftover(&self, pid: Option<u32>) {
        self.set_leftover(pid);
    }
}

/// What happens to a child still running at the caller's deadline.
#[derive(Clone, Copy, Debug)]
pub(crate) enum AtDeadline {
    /// Read-only probes: SIGTERM once, never a force-kill (U5 custody rule).
    Sigterm,
    /// Label changes: the request may already be with launchd, so the
    /// child is left to answer; past `term_after` (counted from the spawn)
    /// it gets SIGTERM, and SIGKILL `kill_after` later, so a hung launchctl
    /// can never block launches (or `daemon stop`) without bound.
    Ceiling {
        term_after: Duration,
        kill_after: Duration,
    },
}

#[derive(Debug)]
pub(crate) enum Refusal {
    /// An earlier child of this kind has not settled; nothing was spawned.
    Outstanding {
        pid: Option<u32>,
    },
    Spawn(io::Error),
    /// This child outlived the deadline (it now occupies the slot).
    TimedOut {
        pid: u32,
    },
}

#[derive(Debug)]
pub(crate) struct Finished {
    pub status: ExitStatus,
    /// A reader that failed (or panicked) is an error the caller judges.
    pub stdout: io::Result<Vec<u8>>,
    pub stderr: io::Result<Vec<u8>>,
}

type Reader<P> = Box<dyn FnOnce(P) -> io::Result<Vec<u8>> + Send>;

/// Read a pipe to its end.
pub(crate) fn read_all<P: Read>(mut pipe: P) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    pipe.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Run `command` with stdin from /dev/null and both pipes read on their own
/// threads, within `deadline` (the wait for this kind's turn included).
pub(crate) fn run(
    slot: &'static Slot,
    command: &mut Command,
    deadline: Duration,
    at: AtDeadline,
    out: Reader<ChildStdout>,
    err: Reader<ChildStderr>,
) -> Result<Finished, Refusal> {
    if let Some(pid) = slot.leftover() {
        return Err(Refusal::Outstanding { pid: Some(pid) });
    }
    let began = Instant::now();
    let turn = loop {
        match slot.turn.try_lock() {
            Ok(turn) => break turn,
            Err(std::sync::TryLockError::Poisoned(p)) => break p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) if began.elapsed() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                return Err(Refusal::Outstanding {
                    pid: slot.leftover(),
                });
            }
        }
    };
    // The previous holder may have left a child behind while we waited.
    if let Some(pid) = slot.leftover() {
        return Err(Refusal::Outstanding { pid: Some(pid) });
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(Refusal::Spawn)?;
    let spawned = Instant::now();
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let out = thread::spawn(move || out(stdout));
    let err = thread::spawn(move || err(stderr));
    let left = deadline.saturating_sub(began.elapsed());
    loop {
        let reaped = match child.try_wait() {
            Ok(status) => status,
            Err(_) => None,
        };
        if let Some(status) = reaped
            && out.is_finished()
            && err.is_finished()
        {
            let join = |h: JoinHandle<io::Result<Vec<u8>>>| {
                h.join()
                    .unwrap_or_else(|_| Err(io::Error::other("pipe reader panicked")))
            };
            return Ok(Finished {
                status,
                stdout: join(out),
                stderr: join(err),
            });
        }
        if spawned.elapsed() >= left {
            let pid = child.id();
            // Occupied before the turn is released: no caller can slip in.
            slot.set_leftover(Some(pid));
            if reaped.is_none()
                && let AtDeadline::Sigterm = at
            {
                signal(&mut child, libc::SIGTERM);
            }
            settle(slot, child, reaped.is_some(), spawned, at, out, err);
            drop(turn);
            return Err(Refusal::TimedOut { pid });
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Signal our own child only while it is unreaped (its pid cannot have been
/// reused before we wait on it).
fn signal(child: &mut Child, signal: libc::c_int) {
    if matches!(child.try_wait(), Ok(None)) {
        // SAFETY: an unreaped child of this process; kill has no memory effects.
        unsafe {
            libc::kill(child.id() as libc::pid_t, signal);
        }
    }
}

/// One thread owns the leftover child and both readers; the slot frees once
/// all three are done.
fn settle(
    slot: &'static Slot,
    mut child: Child,
    reaped: bool,
    spawned: Instant,
    at: AtDeadline,
    out: JoinHandle<io::Result<Vec<u8>>>,
    err: JoinHandle<io::Result<Vec<u8>>>,
) {
    thread::spawn(move || {
        if !reaped {
            match at {
                AtDeadline::Sigterm => {
                    let _ = child.wait();
                }
                AtDeadline::Ceiling {
                    term_after,
                    kill_after,
                } => {
                    let mut termed = None;
                    loop {
                        if !matches!(child.try_wait(), Ok(None)) {
                            break;
                        }
                        match termed {
                            None if spawned.elapsed() >= term_after => {
                                signal(&mut child, libc::SIGTERM);
                                termed = Some(Instant::now());
                            }
                            Some(at) if at.elapsed() >= kill_after => {
                                signal(&mut child, libc::SIGKILL);
                                let _ = child.wait();
                                break;
                            }
                            _ => {}
                        }
                        thread::sleep(Duration::from_millis(20));
                    }
                }
            }
        }
        let _ = out.join();
        let _ = err.join();
        slot.set_leftover(None);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn sh(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        command
    }

    fn go(
        slot: &'static Slot,
        script: &str,
        deadline: Duration,
        at: AtDeadline,
    ) -> Result<Finished, Refusal> {
        run(
            slot,
            &mut sh(script),
            deadline,
            at,
            Box::new(read_all),
            Box::new(read_all),
        )
    }

    fn wait_free(slot: &Slot, within: Duration) -> bool {
        let began = Instant::now();
        while slot.busy() {
            if began.elapsed() >= within {
                return false;
            }
            thread::sleep(Duration::from_millis(20));
        }
        true
    }

    #[test]
    fn a_second_probe_is_refused_without_spawning_while_the_first_is_past_its_deadline() {
        static SLOT: Slot = Slot::new();
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("second-ran");
        let first = go(
            &SLOT,
            "trap '' TERM; /bin/sleep 2",
            Duration::from_millis(200),
            AtDeadline::Sigterm,
        );
        assert!(matches!(first, Err(Refusal::TimedOut { .. })), "{first:?}");
        let second = go(
            &SLOT,
            &format!("/usr/bin/touch '{}'", marker.display()),
            Duration::from_secs(5),
            AtDeadline::Sigterm,
        );
        assert!(
            matches!(second, Err(Refusal::Outstanding { pid: Some(_) })),
            "{second:?}"
        );
        assert!(!marker.exists(), "nothing was spawned");
        assert!(wait_free(&SLOT, Duration::from_secs(10)));
        go(
            &SLOT,
            &format!("/usr/bin/touch '{}'", marker.display()),
            Duration::from_secs(5),
            AtDeadline::Sigterm,
        )
        .unwrap();
        assert!(marker.exists());
    }

    #[test]
    fn the_slot_stays_occupied_while_a_descendant_holds_a_pipe() {
        static SLOT: Slot = Slot::new();
        // The direct child exits at once; its background sleep keeps stdout.
        let first = go(
            &SLOT,
            "/bin/sleep 2 & echo out",
            Duration::from_millis(200),
            AtDeadline::Sigterm,
        );
        assert!(matches!(first, Err(Refusal::TimedOut { .. })), "{first:?}");
        thread::sleep(Duration::from_millis(400));
        assert!(SLOT.busy(), "the reader is still open");
        assert!(wait_free(&SLOT, Duration::from_secs(10)));
    }

    #[test]
    fn repeated_calls_against_a_hung_probe_spawn_one_child() {
        static SLOT: Slot = Slot::new();
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("count");
        let script = format!(
            "echo x >> '{}'; trap '' TERM; /bin/sleep 2",
            counter.display()
        );
        for _ in 0..20 {
            let _ = go(
                &SLOT,
                &script,
                Duration::from_millis(50),
                AtDeadline::Sigterm,
            );
        }
        let lines = std::fs::read_to_string(&counter).unwrap().lines().count();
        assert_eq!(lines, 1);
        assert!(wait_free(&SLOT, Duration::from_secs(10)));
    }

    #[test]
    fn a_label_change_left_at_its_deadline_is_not_signalled_before_its_ceiling() {
        static SLOT: Slot = Slot::new();
        let dir = tempfile::tempdir().unwrap();
        let termed = dir.path().join("termed");
        let script = format!(
            "trap 'echo t > \"{}\"; exit 0' TERM; /bin/sleep 1 & wait",
            termed.display()
        );
        let at = AtDeadline::Ceiling {
            term_after: Duration::from_secs(30),
            kill_after: Duration::from_secs(30),
        };
        let first = go(&SLOT, &script, Duration::from_millis(100), at);
        assert!(matches!(first, Err(Refusal::TimedOut { .. })), "{first:?}");
        assert!(wait_free(&SLOT, Duration::from_secs(10)));
        assert!(!termed.exists(), "left alone until it answered");
    }

    #[test]
    fn a_hung_label_change_is_killed_at_its_ceiling() {
        static SLOT: Slot = Slot::new();
        let at = AtDeadline::Ceiling {
            term_after: Duration::from_millis(300),
            kill_after: Duration::from_millis(300),
        };
        let began = Instant::now();
        // Ignores SIGTERM; only the SIGKILL ends it (exec keeps the pid, so
        // no descendant holds the pipes).
        let first = go(
            &SLOT,
            "trap '' TERM; exec /bin/sleep 30",
            Duration::from_millis(100),
            at,
        );
        assert!(matches!(first, Err(Refusal::TimedOut { .. })), "{first:?}");
        assert!(wait_free(&SLOT, Duration::from_secs(10)));
        assert!(began.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn callers_take_turns_and_keep_their_output() {
        static SLOT: Slot = Slot::new();
        let handles: Vec<_> = (0..4)
            .map(|n| {
                thread::spawn(move || {
                    go(
                        &SLOT,
                        &format!("/bin/sleep 0.1; echo {n}"),
                        Duration::from_secs(10),
                        AtDeadline::Sigterm,
                    )
                    .unwrap()
                })
            })
            .collect();
        for (n, handle) in handles.into_iter().enumerate() {
            let finished = handle.join().unwrap();
            assert!(finished.status.success());
            assert_eq!(finished.stdout.unwrap(), format!("{n}\n").into_bytes());
        }
        let _ = Path::new("/");
    }
}
