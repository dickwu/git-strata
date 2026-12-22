//! §4.6 and §5.2: one attempt of one command. Timing bounds are generous;
//! every test finishes in a few seconds.

use std::collections::BTreeMap;
use std::fs::{self, Permissions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use regex::Regex;
use strata_types::Code;

use crate::exec::{
    After, CAPTURE_AFTER_TIMEOUT, CAPTURE_MAX_BYTES, Exit, Failure, Interrupt, KILL_WAIT, Limits,
    ON_ERROR_TIMEOUT, Outcome, POLL_INTERVAL, Program, READER_GRACE, RunLog, STDOUT_TAIL_BYTES,
    Spec, TERM_GRACE, capture_after, read_pipe, run, run_with,
};
use crate::{CaptureAfter, CaptureMode};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let path =
            std::env::temp_dir().join(format!("strata-flow-exec-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o700)).unwrap();
        Self(path.canonicalize().unwrap())
    }

    fn log(&self) -> RunLog {
        RunLog::open(&self.0.join("run.log")).unwrap()
    }

    fn log_text(&self) -> String {
        fs::read_to_string(self.0.join("run.log")).unwrap()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Kills, on drop, the process groups a test deliberately left running.
#[derive(Default)]
struct Leftovers(Vec<i32>);

impl Drop for Leftovers {
    fn drop(&mut self) {
        for &pgid in &self.0 {
            // SAFETY: a group this test started and confirmed alive.
            unsafe { libc::killpg(pgid, libc::SIGKILL) };
        }
    }
}

fn fast() -> Limits {
    Limits {
        poll: Duration::from_millis(20),
        term_grace: Duration::from_millis(500),
        kill_wait: Duration::from_secs(3),
        reader_grace: Duration::from_millis(300),
    }
}

fn shell(script: &str, dir: &TempDir) -> Spec {
    Spec {
        program: Program::Shell(script.to_owned()),
        cwd: dir.0.clone(),
        env: BTreeMap::new(),
        timeout: Duration::from_secs(20),
        capture: Some(CaptureMode::Stdout),
    }
}

fn go(spec: &Spec, log: &RunLog) -> Outcome {
    run_with(spec, "test", log, &AtomicBool::new(false), |_| {}, &fast())
}

fn group_exists(pgid: i32) -> bool {
    // SAFETY: signal 0 only checks for existence.
    unsafe { libc::killpg(pgid, 0) == 0 }
}

fn process_gone(pid: i32) -> bool {
    // SAFETY: signal 0 only checks for existence.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// A killed member may linger briefly as a zombie of its new parent.
fn eventually_gone(pid: i32) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(3) {
        if process_gone(pid) {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    false
}

fn tail_text(outcome: &Outcome) -> String {
    String::from_utf8(outcome.stdout_tail.clone()).unwrap()
}

fn first_pid(outcome: &Outcome) -> i32 {
    tail_text(outcome)
        .lines()
        .next()
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

fn vars(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|&(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

#[test]
fn production_limits_are_the_design_values() {
    assert_eq!(POLL_INTERVAL, Duration::from_millis(100));
    assert_eq!(TERM_GRACE, Duration::from_secs(10));
    assert_eq!(KILL_WAIT, Duration::from_secs(5));
    assert_eq!(READER_GRACE, Duration::from_secs(2));
    assert_eq!(CAPTURE_AFTER_TIMEOUT, Duration::from_secs(60));
    assert_eq!(ON_ERROR_TIMEOUT, Duration::from_secs(60));
    assert_eq!(CAPTURE_MAX_BYTES, 64 * 1024);
    assert_eq!(STDOUT_TAIL_BYTES, 64 * 1024);
    assert_eq!(
        Limits::DESIGN,
        Limits {
            poll: POLL_INTERVAL,
            term_grace: TERM_GRACE,
            kill_wait: KILL_WAIT,
            reader_grace: READER_GRACE,
        }
    );

    let cwd = PathBuf::from("/tmp");
    let env = vars(&[("K", "v")]);
    let after = Spec::for_capture_after("true".into(), cwd.clone(), env.clone());
    assert!(after.program == Program::Shell("true".into()));
    assert_eq!(
        (after.timeout, after.capture),
        (Duration::from_secs(60), Some(CaptureMode::Stdout))
    );
    assert!(after.cwd == cwd && after.env == env);
    let on_error = Spec::for_on_error("true".into(), cwd.clone(), env.clone());
    assert_eq!(
        (on_error.timeout, on_error.capture),
        (Duration::from_secs(60), None)
    );
    let verify = Spec::for_verify("true".into(), cwd, env, Duration::from_secs(7));
    assert_eq!(
        (verify.timeout, verify.capture),
        (Duration::from_secs(7), None)
    );
}

#[test]
fn shell_form_gets_cwd_env_null_stdin_and_two_pipes() {
    let dir = TempDir::new();
    let log = dir.log();
    let mut spec = shell(
        r#"pwd -P
printf '%s\n' "$FLOW_VALUE"
[ -n "$PATH" ] && echo inherited-path
[ -t 0 ] || [ -t 1 ] || [ -t 2 ] || echo no-terminal
[ "$(stat -L -f %Z /dev/stdin)" = "$(stat -f %Z /dev/null)" ] && echo null-stdin
[ -p /dev/stdout ] && [ -p /dev/stderr ] && echo pipes
cat"#,
        &dir,
    );
    spec.env = vars(&[("FLOW_VALUE", "a b $c 'd'")]);
    let outcome = go(&spec, &log);
    assert!(outcome.succeeded(), "{outcome:?}");
    assert_eq!(outcome.exit, Some(Exit::Code(0)));
    assert_eq!(
        outcome.capture.as_deref().unwrap(),
        format!(
            "{}\na b $c 'd'\ninherited-path\nno-terminal\nnull-stdin\npipes",
            dir.0.display()
        )
    );
}

#[test]
fn argv_form_passes_arguments_verbatim_and_uses_the_child_path() {
    let dir = TempDir::new();
    let log = dir.log();
    let args: Vec<String> = ["%s|", "a b", "$HOME", "it's;", "`x`", ""]
        .map(String::from)
        .to_vec();
    let mut spec = shell("", &dir);
    spec.program = Program::Argv {
        program: "/usr/bin/printf".into(),
        args: args.clone(),
    };
    let outcome = go(&spec, &log);
    assert!(outcome.succeeded(), "{outcome:?}");
    assert_eq!(outcome.capture.as_deref(), Some("a b|$HOME|it's;|`x`||"));

    // A bare name is looked up on the PATH given to the child.
    let bin = dir.0.join("bin");
    fs::create_dir(&bin).unwrap();
    let tool = bin.join("flow-tool");
    fs::write(&tool, "#!/bin/sh\necho \"tool:$1\"\n").unwrap();
    fs::set_permissions(&tool, Permissions::from_mode(0o700)).unwrap();
    spec.program = Program::Argv {
        program: "flow-tool".into(),
        args: vec!["x y".into()],
    };
    spec.env = vars(&[("PATH", &format!("{}:/usr/bin:/bin", bin.display()))]);
    let outcome = go(&spec, &log);
    assert!(outcome.succeeded(), "{outcome:?}");
    assert_eq!(outcome.capture.as_deref(), Some("tool:x y"));
}

#[test]
fn capture_mode_selects_the_stream_and_both_is_stdout_then_stderr() {
    let dir = TempDir::new();
    let log = dir.log();
    let script = "printf 'o1\\n'; printf 'e1\\n' >&2; printf 'o2'; printf 'e2\\n' >&2";
    let mut spec = shell(script, &dir);
    for (mode, expected) in [
        (Some(CaptureMode::Stdout), Some("o1\no2")),
        (Some(CaptureMode::Stderr), Some("e1\ne2")),
        (Some(CaptureMode::Both), Some("o1\no2\ne1\ne2")),
        (None, None),
    ] {
        spec.capture = mode;
        let outcome = go(&spec, &log);
        assert!(outcome.succeeded(), "{outcome:?}");
        assert_eq!(outcome.capture.as_deref(), expected, "{mode:?}");
        // The tail is stdout only, whatever is captured.
        assert_eq!(tail_text(&outcome), "o1\no2");
    }
    // Only one stream has output: no separator is added.
    spec.program = Program::Shell("printf 'only-err\\n' >&2".into());
    spec.capture = Some(CaptureMode::Both);
    assert_eq!(go(&spec, &log).capture.as_deref(), Some("only-err"));
    let text = dir.log_text();
    for piece in ["o1\n", "e1\n", "o2", "e2\n", "only-err\n"] {
        assert!(text.contains(piece), "{piece:?} missing from run.log");
    }
}

#[test]
fn capture_is_cleaned_then_trimmed() {
    let dir = TempDir::new();
    let log = dir.log();
    let spec = shell(
        r"printf '  \n\033[1;32mgreen\033[0m\r\nnext\a\033]0;title\007\tdone \r\n\n'",
        &dir,
    );
    let outcome = go(&spec, &log);
    assert_eq!(outcome.capture.as_deref(), Some("green\nnext\tdone"));
    // run.log keeps the raw bytes.
    assert!(dir.log_text().contains("\u{1b}[1;32mgreen"));
}

#[test]
fn capture_over_64_kib_fails_and_the_limit_applies_after_cleaning() {
    let dir = TempDir::new();
    let log = dir.log();
    let a = |n: usize| format!("head -c {n} /dev/zero | tr '\\0' a");

    // Exactly 64 KiB after trimming is accepted.
    let outcome = go(
        &shell(&format!("echo; {}; echo '  '", a(65536)), &dir),
        &log,
    );
    assert!(outcome.succeeded(), "{outcome:?}");
    assert_eq!(outcome.capture.unwrap().len(), 65536);

    let outcome = go(&shell(&a(65537), &dir), &log);
    assert_eq!(outcome.failure, Some(Failure::CaptureTooLarge));
    assert_eq!(
        outcome.failure.as_ref().unwrap().reason(),
        "capture_too_large"
    );
    assert_eq!(outcome.exit, Some(Exit::Code(0)));
    assert_eq!(outcome.capture, None);
    assert!(dir.log_text().contains("capture exceeds 65536 bytes"));

    // Measured on the selected stream only.
    let mut spec = shell(&format!("{} >&2; echo small", a(70000)), &dir);
    assert_eq!(go(&spec, &log).capture.as_deref(), Some("small"));
    spec.capture = Some(CaptureMode::Stderr);
    assert_eq!(go(&spec, &log).failure, Some(Failure::CaptureTooLarge));

    // 96 KiB of escape sequences clean down to one word.
    let escapes = r#"yes "$(printf '\033[K')" | head -n 32768 | tr -d '\n'"#;
    let probe = go(&shell(escapes, &dir), &log);
    assert_eq!(probe.stdout_tail.len(), STDOUT_TAIL_BYTES);
    assert!(tail_text(&probe).ends_with("\u{1b}[K\u{1b}[K"));
    let outcome = go(&shell(&format!("{escapes}; echo word"), &dir), &log);
    assert!(outcome.succeeded(), "{outcome:?}");
    assert_eq!(outcome.capture.as_deref(), Some("word"));

    // A failing command reports its exit, not the capture.
    let outcome = go(&shell(&format!("{}; exit 2", a(70000)), &dir), &log);
    assert_eq!(outcome.failure, Some(Failure::Exit(Exit::Code(2))));
}

#[test]
fn raw_output_beyond_the_buffer_is_too_large_without_being_kept() {
    let dir = TempDir::new();
    let log = dir.log();
    let outcome = go(
        &shell("head -c 5000000 /dev/zero | tr '\\0' ' '; echo x", &dir),
        &log,
    );
    assert_eq!(outcome.failure, Some(Failure::CaptureTooLarge));
}

#[test]
fn stdout_tail_keeps_the_last_64_kib() {
    let dir = TempDir::new();
    let log = dir.log();
    let mut spec = shell(
        "head -c 200000 /dev/zero | tr '\\0' x; printf END; echo err >&2",
        &dir,
    );
    spec.capture = None;
    let outcome = go(&spec, &log);
    assert!(outcome.succeeded(), "{outcome:?}");
    assert_eq!(outcome.stdout_tail.len(), STDOUT_TAIL_BYTES);
    assert!(outcome.stdout_tail.ends_with(b"xxEND"));
    assert!(
        outcome.stdout_tail[..STDOUT_TAIL_BYTES - 3]
            .iter()
            .all(|&b| b == b'x')
    );
}

#[test]
fn exit_codes_and_signals_are_reported() {
    let dir = TempDir::new();
    let log = dir.log();
    let outcome = go(&shell("echo partial; exit 3", &dir), &log);
    assert_eq!(outcome.failure, Some(Failure::Exit(Exit::Code(3))));
    assert_eq!(outcome.failure.as_ref().unwrap().reason(), "exit_status");
    assert_eq!(outcome.capture, None);
    assert_eq!(tail_text(&outcome), "partial\n");

    let outcome = go(&shell("kill -USR1 $$; sleep 5", &dir), &log);
    assert_eq!(
        outcome.failure,
        Some(Failure::Exit(Exit::Signal(libc::SIGUSR1)))
    );
    let text = dir.log_text();
    assert!(
        text.contains("--- strata-flow: test: exit 3 ---\n"),
        "{text}"
    );
    assert!(text.contains(&format!(
        "--- strata-flow: test: killed by signal {} ---\n",
        libc::SIGUSR1
    )));
}

#[test]
fn spawn_failures_start_nothing_and_name_no_command() {
    let dir = TempDir::new();
    let log = dir.log();
    let called = AtomicBool::new(false);
    let mut spec = shell("", &dir);
    spec.program = Program::Argv {
        program: dir.0.join("missing-secret-canary"),
        args: vec!["arg-secret-canary".into()],
    };
    spec.env = vars(&[("TOKEN", "env-secret-canary")]);
    let outcome = run_with(
        &spec,
        "attempt 1",
        &log,
        &AtomicBool::new(false),
        |_| called.store(true, Ordering::SeqCst),
        &fast(),
    );
    assert_eq!(
        outcome.failure,
        Some(Failure::Spawn {
            errno: Some(libc::ENOENT)
        })
    );
    assert_eq!(outcome.failure.as_ref().unwrap().reason(), "spawn_failed");
    assert_eq!((outcome.pgid, outcome.exit), (None, None));
    assert!(!called.load(Ordering::SeqCst));

    spec.program = Program::Shell("echo script-secret-canary".into());
    spec.cwd = dir.0.join("no-such-dir");
    let outcome = go(&spec, &log);
    assert!(
        matches!(outcome.failure, Some(Failure::Spawn { .. })),
        "{outcome:?}"
    );

    let text = dir.log_text();
    assert!(text.contains("--- strata-flow: attempt 1: could not start"));
    assert!(!text.contains("canary"), "{text}");
}

#[test]
fn on_spawn_gets_the_new_group_before_the_wait() {
    let dir = TempDir::new();
    let log = dir.log();
    let mut seen = None;
    let spec = shell("echo $$; ps -o pgid= -p $$; sleep 0.5", &dir);
    let before = Instant::now();
    let outcome = run_with(
        &spec,
        "test",
        &log,
        &AtomicBool::new(false),
        |pgid| seen = Some((pgid, group_exists(pgid), Instant::now())),
        &fast(),
    );
    let (pgid, existed, at) = seen.unwrap();
    assert!(existed, "the group was not running when on_spawn ran");
    assert!(at.duration_since(before) < Duration::from_millis(400));
    assert!(outcome.elapsed >= Duration::from_millis(500), "{outcome:?}");
    assert_eq!(outcome.pgid, Some(pgid));
    // SAFETY: getpgrp cannot fail.
    assert_ne!(pgid, unsafe { libc::getpgrp() });
    let pid = pgid.to_string();
    assert_eq!(
        outcome
            .capture
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>(),
        [pid.as_str(), pid.as_str()]
    );
    assert!(!group_exists(pgid));
}

/// §5.2: `sleep 600 & sleep 600` with a 1 second timeout, at the production
/// limits.
#[test]
fn timeout_terminates_the_whole_group() {
    let dir = TempDir::new();
    let log = dir.log();
    let mut spec = shell("sleep 600 & echo $!; sleep 600", &dir);
    spec.timeout = Duration::from_secs(1);
    let start = Instant::now();
    let outcome = run(&spec, "attempt 1", &log, &AtomicBool::new(false), |_| {});
    let took = start.elapsed();
    assert_eq!(outcome.failure, Some(Failure::Timeout));
    assert_eq!(outcome.failure.as_ref().unwrap().reason(), "timeout");
    assert_eq!(outcome.exit, Some(Exit::Signal(libc::SIGTERM)));
    let pgid = outcome.pgid.unwrap();
    // SAFETY: signal 0 only checks for existence.
    let rc = unsafe { libc::killpg(pgid, 0) };
    assert_eq!(rc, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
    assert!(eventually_gone(first_pid(&outcome)));
    assert!(!outcome.group_left && !outcome.pipes_open, "{outcome:?}");
    assert_eq!(outcome.capture, None);
    assert!(
        took >= Duration::from_secs(1) && took < Duration::from_secs(8),
        "{took:?}"
    );
    assert!(
        dir.log_text()
            .contains("--- strata-flow: attempt 1: timed out after 1s ---\n")
    );
}

#[test]
fn timeout_sends_sigterm_first_then_sigkill() {
    let dir = TempDir::new();
    let log = dir.log();
    let mut spec = shell(
        "trap 'echo got-term' TERM; echo ready; while :; do sleep 0.1; done",
        &dir,
    );
    spec.timeout = Duration::from_millis(700);
    let start = Instant::now();
    let outcome = go(&spec, &log);
    let took = start.elapsed();
    assert_eq!(outcome.failure, Some(Failure::Timeout));
    assert_eq!(outcome.exit, Some(Exit::Signal(libc::SIGKILL)));
    assert_eq!(tail_text(&outcome), "ready\ngot-term\n");
    assert!(!group_exists(outcome.pgid.unwrap()));
    assert!(
        took >= Duration::from_millis(1200) && took < Duration::from_secs(6),
        "{took:?}"
    );
}

#[test]
fn timeout_kills_members_that_ignore_sigterm() {
    let dir = TempDir::new();
    let log = dir.log();
    let mut spec = shell("trap '' TERM; sleep 600 & echo $!; sleep 600", &dir);
    spec.timeout = Duration::from_millis(700);
    let outcome = go(&spec, &log);
    assert_eq!(outcome.failure, Some(Failure::Timeout));
    assert_eq!(outcome.exit, Some(Exit::Signal(libc::SIGKILL)));
    assert!(!group_exists(outcome.pgid.unwrap()));
    assert!(eventually_gone(first_pid(&outcome)));
    assert!(!outcome.group_left);
}

#[test]
fn interrupt_terminates_the_group_and_reports_interrupted() {
    let dir = TempDir::new();
    let log = dir.log();
    let flag = AtomicBool::new(false);
    let spec = shell("sleep 600 & echo $!; sleep 600", &dir);
    let start = Instant::now();
    let outcome = thread::scope(|s| {
        run_with(
            &spec,
            "test",
            &log,
            &flag,
            |_| {
                s.spawn(|| {
                    thread::sleep(Duration::from_millis(300));
                    flag.store(true, Ordering::SeqCst);
                });
            },
            &fast(),
        )
    });
    assert_eq!(outcome.failure, Some(Failure::Interrupted));
    assert_eq!(outcome.failure.as_ref().unwrap().reason(), "interrupted");
    assert_eq!(outcome.exit, Some(Exit::Signal(libc::SIGTERM)));
    assert!(!group_exists(outcome.pgid.unwrap()));
    assert!(eventually_gone(first_pid(&outcome)));
    assert!(!outcome.group_left);
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(
        dir.log_text()
            .contains("--- strata-flow: test: interrupted ---\n")
    );
}

/// §4.6 step 8: SIGTERM and the grace, no SIGKILL.
#[test]
fn interrupt_never_escalates_to_sigkill() {
    let dir = TempDir::new();
    let log = dir.log();
    let mut leftovers = Leftovers::default();
    let flag = AtomicBool::new(false);
    let spec = shell("trap '' TERM; echo ready; sleep 600", &dir);
    // Late enough for the shell to have installed its trap.
    let outcome = thread::scope(|s| {
        run_with(
            &spec,
            "test",
            &log,
            &flag,
            |_| {
                s.spawn(|| {
                    thread::sleep(Duration::from_millis(700));
                    flag.store(true, Ordering::SeqCst);
                });
            },
            &fast(),
        )
    });
    let pgid = outcome.pgid.unwrap();
    assert!(group_exists(pgid));
    leftovers.0.push(pgid);
    assert_eq!(outcome.failure, Some(Failure::Interrupted));
    assert_eq!(outcome.exit, None);
    assert_eq!(tail_text(&outcome), "ready\n");
    assert!(outcome.group_left && outcome.pipes_open, "{outcome:?}");
    assert!(
        dir.log_text()
            .contains("test: interrupted; processes remain in its group;")
    );
    drop(leftovers);
    // SAFETY: reaping the shell this test started; its Child was dropped.
    assert_eq!(
        unsafe { libc::waitpid(pgid, std::ptr::null_mut(), 0) },
        pgid
    );
}

/// A canceled run gives up its locks, so what an interrupt leaves running is
/// killed: also when the cancel comes during the grace period.
#[test]
fn a_cancel_escalates_to_sigkill() {
    let dir = TempDir::new();
    let log = dir.log();
    let flag = AtomicBool::new(false);
    let script = "trap 'touch cancel' TERM; echo ready; while :; do sleep 0.1; done";
    let outcome = thread::scope(|s| {
        run_with(
            &shell(script, &dir),
            "test",
            &log,
            Interrupt::of_run(&flag, dir.0.join("cancel")),
            |_| {
                s.spawn(|| {
                    thread::sleep(Duration::from_millis(700));
                    flag.store(true, Ordering::SeqCst);
                });
            },
            &fast(),
        )
    });
    assert_eq!(outcome.failure, Some(Failure::Interrupted));
    assert_eq!(outcome.exit, Some(Exit::Signal(libc::SIGKILL)));
    assert!(!group_exists(outcome.pgid.unwrap()));
    assert!(!outcome.group_left);
}

#[test]
fn a_cancel_waits_until_the_group_is_empty() {
    let dir = TempDir::new();
    let log = dir.log();
    let marker = dir.0.join("cancel");
    fs::write(&marker, "").unwrap();
    let (flag, reaping) = (AtomicBool::new(false), AtomicBool::new(false));
    let limits = Limits {
        kill_wait: Duration::from_millis(50),
        ..fast()
    };
    let outcome = thread::scope(|s| {
        run_with(
            &shell("sleep 600", &dir),
            "test",
            &log,
            Interrupt::of_run(&flag, marker),
            |pgid| {
                // A member that outlives SIGKILL until this test reaps it.
                let mut member = Command::new("/bin/sleep")
                    .arg("600")
                    .process_group(pgid)
                    .spawn()
                    .unwrap();
                let (flag, reaping) = (&flag, &reaping);
                s.spawn(move || {
                    flag.store(true, Ordering::SeqCst);
                    thread::sleep(Duration::from_millis(1500));
                    reaping.store(true, Ordering::SeqCst);
                    member.wait().unwrap();
                });
            },
            &limits,
        )
    });
    assert!(reaping.load(Ordering::SeqCst), "returned beside the group");
    assert_eq!(outcome.failure, Some(Failure::Interrupted));
    assert!(!outcome.group_left);
}

#[test]
fn interrupt_before_start_runs_nothing() {
    let dir = TempDir::new();
    let log = dir.log();
    let called = AtomicBool::new(false);
    let spec = shell("touch started", &dir);
    let outcome = run_with(
        &spec,
        "test",
        &log,
        &AtomicBool::new(true),
        |_| called.store(true, Ordering::SeqCst),
        &fast(),
    );
    assert_eq!(outcome.failure, Some(Failure::Interrupted));
    assert_eq!(outcome.pgid, None);
    assert!(!called.load(Ordering::SeqCst));
    assert!(!dir.0.join("started").exists());
    assert!(
        dir.log_text()
            .contains("--- strata-flow: test: interrupted before start ---\n")
    );
}

#[test]
fn normal_exit_leaves_the_group_running() {
    let dir = TempDir::new();
    let log = dir.log();
    let mut leftovers = Leftovers::default();

    // Detached from the pipes: the readers end at once.
    let outcome = go(&shell("sleep 30 >/dev/null 2>&1 & echo $!", &dir), &log);
    let pgid = outcome.pgid.unwrap();
    leftovers.0.push(pgid);
    assert!(outcome.succeeded(), "{outcome:?}");
    assert!(outcome.group_left && !outcome.pipes_open, "{outcome:?}");
    assert!(group_exists(pgid) && !process_gone(first_pid(&outcome)));
    assert!(outcome.elapsed < Duration::from_secs(2), "{outcome:?}");
    assert!(
        dir.log_text()
            .contains("test: exit 0; processes remain in its group ---\n")
    );

    // Still holding stdout: the readers stop after their grace, and the
    // member keeps running with its output drained.
    let outcome = go(&shell("sleep 30 & echo $!", &dir), &log);
    let pgid = outcome.pgid.unwrap();
    leftovers.0.push(pgid);
    assert!(outcome.succeeded(), "{outcome:?}");
    assert!(outcome.group_left && outcome.pipes_open, "{outcome:?}");
    assert!(group_exists(pgid) && !process_gone(first_pid(&outcome)));
    assert!(outcome.elapsed < Duration::from_secs(3), "{outcome:?}");
}

/// A reader that was held up for longer than its grace, by a slow disk for
/// example, still takes what the command wrote before it ended.
#[test]
fn a_reader_that_is_late_takes_what_is_in_the_pipe() {
    let dir = TempDir::new();
    let log = dir.log();
    let late = AtomicBool::new(true);
    // The second size is all a pipe holds.
    for size in [10_000, 64 * 1024] {
        for held_open in [false, true] {
            let (pipe, mut writer) = io::pipe().unwrap();
            writer.write_all(&vec![b'a'; size]).unwrap();
            let _writer = held_open.then_some(writer);
            if !held_open {
                wait_for_hangup(&pipe);
            }
            let got = read_pipe(pipe, &log, true, true, &late, fast().poll);
            assert_eq!(got.capture, vec![b'a'; size]);
            assert_eq!(got.abandoned, held_open);
        }
    }
    // A process that goes on writing does not hold it up.
    let (pipe, mut writer) = io::pipe().unwrap();
    writer.write_all(&[b'a'; 10_000]).unwrap();
    let more = thread::spawn(move || {
        for _ in 0..1000 {
            writer.write_all(&[b'a'; 10_000]).unwrap();
        }
    });
    let got = read_pipe(pipe, &log, true, true, &late, fast().poll);
    more.join().unwrap();
    assert!(got.abandoned);
    assert!((10_000..=2 * 64 * 1024).contains(&got.capture.len()));
}

/// Until nobody can write to `pipe` any more: a child that another test is
/// just spawning holds a copy of every descriptor until its exec.
fn wait_for_hangup(pipe: &io::PipeReader) {
    let mut pfd = libc::pollfd {
        fd: pipe.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let start = Instant::now();
    while pfd.revents & libc::POLLHUP == 0 {
        assert!(start.elapsed() < Duration::from_secs(10), "still open");
        // SAFETY: one valid pollfd for a descriptor that outlives the call.
        unsafe { libc::poll(&mut pfd, 1, 0) };
        thread::sleep(Duration::from_millis(1));
    }
}

/// The documented limit: `set -m` gives the background job its own group,
/// out of reach of `killpg`. The readers stop waiting 2 seconds after the
/// command's group is gone.
#[test]
fn readers_stop_waiting_for_a_process_outside_the_group() {
    let dir = TempDir::new();
    let log = dir.log();
    let mut leftovers = Leftovers::default();
    let mut spec = shell("set -m; sleep 30 & echo $!; set +m; sleep 600", &dir);
    spec.timeout = Duration::from_secs(1);
    let start = Instant::now();
    let outcome = run(&spec, "test", &log, &AtomicBool::new(false), |_| {});
    let took = start.elapsed();
    let escaped = first_pid(&outcome);
    leftovers.0.push(escaped);
    assert_ne!(Some(escaped), outcome.pgid);
    assert!(group_exists(escaped), "the escaped job should still run");
    assert_eq!(outcome.failure, Some(Failure::Timeout));
    assert!(!group_exists(outcome.pgid.unwrap()));
    assert!(!outcome.group_left && outcome.pipes_open, "{outcome:?}");
    assert!(
        took >= Duration::from_secs(3) && took < Duration::from_secs(8),
        "{took:?}"
    );
}

#[test]
fn run_log_appends_attempts_between_separators() {
    let dir = TempDir::new();
    let path = dir.0.join("run.log");
    fs::write(&path, "model note without newline").unwrap();
    fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
    let log = RunLog::open(&path).unwrap();
    let mut spec = shell("echo first; echo first-err >&2", &dir);
    let ok = run_with(
        &spec,
        "implement attempt 1",
        &log,
        &AtomicBool::new(false),
        |_| {},
        &fast(),
    );
    assert!(ok.succeeded());
    spec.program = Program::Shell("printf 'no newline'; exit 1".into());
    drop(log);
    let log = RunLog::open(&path).unwrap();
    go_labeled(&spec, &log, "implement attempt 2");
    let text = dir.log_text();
    let lines: Vec<_> = text.lines().filter(|l| l.starts_with("--- ")).collect();
    assert_eq!(
        lines,
        [
            "--- strata-flow: implement attempt 1 ---",
            "--- strata-flow: implement attempt 1: exit 0 ---",
            "--- strata-flow: implement attempt 2 ---",
            "--- strata-flow: implement attempt 2: exit 1 ---",
        ]
    );
    assert!(
        text.starts_with("model note without newline\n--- strata-flow: implement attempt 1 ---\n")
    );
    assert!(text.contains("first\n") && text.contains("first-err\n"));
    assert!(text.ends_with("no newline\n--- strata-flow: implement attempt 2: exit 1 ---\n"));
    // Control characters cannot forge extra lines.
    log.separator("a\nb");
    assert!(dir.log_text().ends_with("--- strata-flow: a b ---\n"));
}

fn go_labeled(spec: &Spec, log: &RunLog, label: &str) -> Outcome {
    run_with(spec, label, log, &AtomicBool::new(false), |_| {}, &fast())
}

#[test]
fn run_log_is_0600_whoever_created_it() {
    let dir = TempDir::new();
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o7777;
    let path = dir.0.join("run.log");
    let log = RunLog::open(&path).unwrap();
    log.separator("x");
    assert_eq!(mode(&path), 0o600);
    assert!(!log.truncated() && log.error().is_none());

    // A model wrote the file first, world-readable.
    let other = dir.0.join("model.log");
    fs::write(&other, "model\n").unwrap();
    fs::set_permissions(&other, Permissions::from_mode(0o644)).unwrap();
    RunLog::open(&other).unwrap().separator("y");
    assert_eq!(mode(&other), 0o600);
    assert_eq!(
        fs::read_to_string(&other).unwrap(),
        "model\n--- strata-flow: y ---\n"
    );
}

#[test]
fn run_log_refuses_links_fifos_and_directories() {
    let dir = TempDir::new();
    let target = dir.0.join("target");
    fs::write(&target, "keep").unwrap();

    let link = dir.0.join("symlink.log");
    symlink(&target, &link).unwrap();
    let err = RunLog::open(&link).unwrap_err();
    assert_eq!(err.code, Code::InvalidInput, "{err:?}");

    let hard = dir.0.join("hard.log");
    fs::hard_link(&target, &hard).unwrap();
    let err = RunLog::open(&hard).unwrap_err();
    assert_eq!(err.code, Code::InvalidInput);
    assert_eq!(err.detail.as_ref().unwrap()["reason"], "handoff_run_log");

    let fifo = dir.0.join("fifo.log");
    let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: a NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let err = RunLog::open(&fifo).unwrap_err();
    assert_eq!(err.detail.as_ref().unwrap()["reason"], "handoff_run_log");

    let sub = dir.0.join("dir.log");
    fs::create_dir(&sub).unwrap();
    assert!(RunLog::open(&sub).is_err());

    // The caller creates the step directory.
    let err = RunLog::open(&dir.0.join("missing/run.log")).unwrap_err();
    assert_eq!(err.code, Code::NoSuchPath);
    assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
}

#[test]
fn run_log_stops_at_its_cap_with_one_marker_and_the_child_is_unaffected() {
    let dir = TempDir::new();
    let path = dir.0.join("run.log");
    let log = RunLog::open_capped(&path, 300).unwrap();
    let spec = shell(
        "head -c 2000 /dev/zero | tr '\\0' y; echo; echo tail-line",
        &dir,
    );
    let outcome = go(&spec, &log);
    assert!(outcome.succeeded(), "{outcome:?}");
    assert!(outcome.capture.unwrap().ends_with("tail-line"));
    assert!(log.truncated());
    log.separator("after the cap");
    let text = dir.log_text();
    let marker = "--- strata-flow: run.log reached 300 bytes; later output is not logged ---\n";
    assert_eq!(text.matches(marker).count(), 1, "{text}");
    assert!(text.ends_with(marker));
    assert!(text.len() <= 300 + marker.len() + 1);
    assert!(!text.contains("tail-line") && !text.contains("after the cap"));
    drop(log);

    // A later attempt sees the full log and appends nothing.
    let log = RunLog::open_capped(&path, 300).unwrap();
    assert!(log.truncated());
    go(&shell("echo more", &dir), &log);
    assert_eq!(dir.log_text(), text);
}

#[test]
fn capture_after_runs_in_order_with_earlier_values() {
    let dir = TempDir::new();
    let log = dir.log();
    let entries = [
        CaptureAfter {
            name: "first".into(),
            run: "printf '%s\\n' {{ base }}-1; echo noise >&2; pwd -P >&2".into(),
        },
        CaptureAfter {
            name: "second".into(),
            run: "printf '%s' {{ first }}-2-\"$AFTER_ENV\"".into(),
        },
    ];
    let spawned = AtomicUsize::new(0);
    let after = capture_after(
        &entries,
        &vars(&[("base", "x y;z")]),
        &dir.0,
        &vars(&[("AFTER_ENV", "e")]),
        &log,
        &AtomicBool::new(false),
        |_| {
            spawned.fetch_add(1, Ordering::SeqCst);
        },
    )
    .unwrap();
    let After::Captured(values) = after else {
        panic!("{after:?}")
    };
    assert_eq!(
        values,
        [
            ("first".to_owned(), "x y;z-1".to_owned()),
            ("second".to_owned(), "x y;z-1-2-e".to_owned())
        ]
    );
    assert_eq!(spawned.load(Ordering::SeqCst), 2);
    let text = dir.log_text();
    assert!(text.contains("--- strata-flow: capture_after first ---\n"));
    assert!(text.contains("--- strata-flow: capture_after second: exit 0 ---\n"));
    assert!(text.contains("noise\n") && text.contains(&format!("{}\n", dir.0.display())));
}

#[test]
fn capture_after_stops_at_the_first_failure() {
    let dir = TempDir::new();
    let log = dir.log();
    let entries = [
        CaptureAfter {
            name: "ok".into(),
            run: "echo fine".into(),
        },
        CaptureAfter {
            name: "bad".into(),
            run: "exit 4".into(),
        },
        CaptureAfter {
            name: "never".into(),
            run: "touch never-ran".into(),
        },
    ];
    let none = BTreeMap::new();
    let after = capture_after(
        &entries,
        &none,
        &dir.0,
        &none,
        &log,
        &AtomicBool::new(false),
        |_| {},
    )
    .unwrap();
    let After::Failed { name, outcome } = after else {
        panic!("{after:?}")
    };
    assert_eq!(name, "bad");
    assert_eq!(outcome.failure, Some(Failure::Exit(Exit::Code(4))));
    assert!(!dir.0.join("never-ran").exists());

    let after = capture_after(
        &entries,
        &none,
        &dir.0,
        &none,
        &log,
        &AtomicBool::new(true),
        |_| {},
    )
    .unwrap();
    let After::Failed { name, outcome } = after else {
        panic!("{after:?}")
    };
    assert_eq!(
        (name.as_str(), outcome.failure),
        ("ok", Some(Failure::Interrupted))
    );

    let unknown = [CaptureAfter {
        name: "x".into(),
        run: "echo {{ undefined }}".into(),
    }];
    assert!(
        capture_after(
            &unknown,
            &none,
            &dir.0,
            &none,
            &log,
            &AtomicBool::new(false),
            |_| {}
        )
        .is_err()
    );
}

#[test]
fn on_error_and_verify_capture_nothing_and_honour_their_limits() {
    let dir = TempDir::new();
    let log = dir.log();
    let on_error = Spec::for_on_error("echo cleanup".into(), dir.0.clone(), BTreeMap::new());
    let outcome = go(&on_error, &log);
    assert!(outcome.succeeded());
    assert_eq!(outcome.capture, None);
    let verify = Spec::for_verify(
        "sleep 30".into(),
        dir.0.clone(),
        BTreeMap::new(),
        Duration::from_millis(300),
    );
    let outcome = go(&verify, &log);
    assert_eq!(outcome.failure, Some(Failure::Timeout));
}

#[test]
fn outcome_debug_shows_sizes_not_output() {
    let dir = TempDir::new();
    let log = dir.log();
    let outcome = go(&shell("echo capture-secret-canary", &dir), &log);
    assert_eq!(outcome.capture.as_deref(), Some("capture-secret-canary"));
    let debug = format!("{outcome:?}");
    assert!(!debug.contains("canary"), "{debug}");
    assert!(debug.contains("capture_len: Some(21)"), "{debug}");
}

#[test]
fn source_never_allocates_a_terminal_or_inherits_stdio() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    // Split so that this file does not match itself.
    let words = [
        concat!("open", "pty"),
        concat!("fork", "pty"),
        concat!("posix_", "openpt"),
        concat!("login", "_tty"),
        concat!("grant", "pt"),
        concat!("unlock", "pt"),
        concat!("pts", "name"),
        concat!("/dev/", "pt"),
        concat!("TIOC", "SCTTY"),
    ];
    let inherit = Regex::new(concat!(r"Stdio\s*::\s*", "inh", "erit")).unwrap();
    let mut files = Vec::new();
    collect_rs(&src, &mut files);
    assert!(files.len() > 5, "{files:?}");
    for file in &files {
        let text = fs::read_to_string(file).unwrap();
        for (i, line) in text.lines().enumerate() {
            assert!(
                !inherit.is_match(line) && !words.iter().any(|w| line.contains(w)),
                "{}:{}: {}",
                file.display(),
                i + 1,
                line.trim()
            );
        }
    }
    let exec = fs::read_to_string(src.join("exec.rs")).unwrap();
    for required in [
        ".stdin(Stdio::null())",
        ".stdout(Stdio::piped())",
        ".stderr(Stdio::piped())",
        ".process_group(0)",
    ] {
        assert!(exec.contains(required), "exec.rs lacks {required}");
    }
}

fn collect_rs(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_rs(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}
