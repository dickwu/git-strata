//! Lifecycle tests on a fake service manager and clock.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};

use super::launchctl::{
    BootoutTarget, LAUNCHCTL, Outcome, Verb, argv, dispatch_fence, printed_exit_timeout,
    printed_pid, read_stdout,
};
use super::*;
use crate::update::UpdateFuture;

#[derive(Default)]
struct Fake {
    loaded: bool,
    disabled: bool,
    /// Override the successful print output for fixture-specific cases.
    loaded_dump: Option<String>,
    fail: Option<&'static str>,
    calls: Mutex<Vec<Vec<String>>>,
}

impl Fake {
    fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().unwrap().clone()
    }
    fn record(&self, verb: Verb, label: &str, plist: Option<&Path>) -> Result<(), GuiError> {
        self.calls.lock().unwrap().push(argv(verb, label, plist));
        let step = verb.as_str();
        match self.fail {
            Some(s) if s == step => Err(GuiError::launchctl_failed(
                step,
                Some(5),
                "Bootstrap failed: 5: Input/output error\n",
            )),
            _ => Ok(()),
        }
    }
}

impl ServiceManager for Fake {
    fn print(&self, label: &str) -> Result<Option<String>, GuiError> {
        self.record(Verb::Print, label, None)?;
        Ok(self
            .loaded_dump
            .clone()
            .or_else(|| self.loaded.then(|| job_dump(None, Some(42)))))
    }
    fn kickstart(&self, label: &str) -> Result<(), GuiError> {
        self.record(Verb::Kickstart, label, None)
    }
    fn bootstrap(&self, plist: &Path) -> Result<(), GuiError> {
        self.record(Verb::Bootstrap, AGENT_LABEL, Some(plist))
    }
    fn bootout(&self, label: &str) -> Result<(), GuiError> {
        self.record(Verb::Bootout, label, None)
    }
    fn disable(&self, label: &str) -> Result<(), GuiError> {
        self.record(Verb::Disable, label, None)
    }
    fn enable(&self, label: &str) -> Result<(), GuiError> {
        self.record(Verb::Enable, label, None)
    }
    fn print_disabled(&self, label: &str) -> Result<bool, GuiError> {
        self.record(Verb::PrintDisabled, label, None)?;
        Ok(self.disabled)
    }
}

const FAST: WaitPolicy = WaitPolicy {
    interval: Duration::from_millis(5),
    timeout: Duration::from_millis(120),
    cap: Duration::from_secs(60),
};

fn home(with_plist: bool) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    if with_plist {
        let p = plist_for_home(d.path());
        // Codex l2r3 #4: Start bootstraps only a plist naming a program it
        // can verify at dispatch.
        let program = d.path().join("git-stratad");
        std::fs::write(&program, b"daemon").unwrap();
        crate::update::registration::write_test_plist(&p, &program);
    }
    d
}

/// A `launchctl print` service dump shaped like macOS 15's.
fn job_dump(path: Option<&str>, pid: Option<u32>) -> String {
    let uid = unsafe { libc::getuid() };
    let path = path.map(|p| format!("\tpath = {p}\n")).unwrap_or_default();
    let process = match pid {
        Some(pid) => format!("\tpid = {pid}\n\tstate = running\n"),
        None => "\tstate = not running\n".to_owned(),
    };
    format!(
        "gui/{uid}/{AGENT_LABEL} = {{\n\tactive count = 1\n{path}\tstdout path = /tmp/o.log\n\tenvironment = {{\n\t\tpath = /nested\n\t}}\n\texit timeout = 900\n{process}}}\n"
    )
}

/// HOME and the login home are the same directory.
fn starter(home: &Path, fake: Arc<Fake>) -> Starter {
    Starter::new(
        Some(home.to_path_buf()),
        Some(home.to_path_buf()),
        fake,
        FAST,
    )
}

/// The plist path the app uses: under the canonical home (D38).
fn canon_plist(home: &Path) -> PathBuf {
    plist_for_home(&std::fs::canonicalize(home).unwrap())
}

fn down() -> Result<Value, GuiError> {
    Err(GuiError::from(strata_client::daemon_down(Path::new(
        "/x/daemon.sock",
    ))))
}

fn waiting(errno: i64) -> Result<Value, GuiError> {
    Err(GuiError::new(
        strata_types::Code::Busy,
        "git-stratad is waiting for its store: open failed",
        json!({ "reason": "store_unavailable", "state": "store_unavailable",
                "last_error": { "code": "Io", "message": "Operation not permitted", "detail": { "errno": errno } } }),
    ))
}

/// The daemon's answer while it opens its store and recovers sessions.
fn starting() -> Result<Value, GuiError> {
    Err(GuiError::new(
        strata_types::Code::Busy,
        "git-stratad is starting",
        json!({ "state": "starting", "reason": "starting", "since": 1, "attempts": 0 }),
    ))
}

/// A probe that plays `script` then repeats its last entry.
fn scripted(
    script: Vec<Result<Value, GuiError>>,
) -> impl FnMut() -> std::future::Ready<Result<Value, GuiError>> {
    let mut i = 0;
    move || {
        let r = script[i.min(script.len() - 1)].clone();
        i += 1;
        std::future::ready(r)
    }
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

fn collect() -> (Arc<Mutex<Vec<Progress>>>, impl FnMut(Progress) + Send) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s = seen.clone();
    (seen, move |p| s.lock().unwrap().push(p))
}

#[test]
fn loaded_agent_is_kickstarted_then_waited_for() {
    let h = home(true);
    let fake = Arc::new(Fake {
        loaded: true,
        ..Fake::default()
    });
    let (seen, mut on) = collect();
    let r = rt()
        .block_on(
            starter(h.path(), fake.clone())
                .start(scripted(vec![down(), down(), Ok(json!({}))]), &mut on),
        )
        .unwrap();
    assert_eq!(r.action, Action::Kickstart);
    assert_eq!(
        fake.calls(),
        [
            argv(Verb::Print, AGENT_LABEL, None),
            argv(Verb::Kickstart, AGENT_LABEL, None),
        ]
    );
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            Progress::Launching {
                action: Action::Kickstart
            },
            Progress::Waiting,
            Progress::Ready
        ]
    );
}

#[test]
fn unloaded_agent_with_plist_is_bootstrapped_from_that_plist() {
    let h = home(true);
    let fake = Arc::new(Fake::default());
    let (_, mut on) = collect();
    let r = rt()
        .block_on(starter(h.path(), fake.clone()).start(scripted(vec![Ok(json!({}))]), &mut on))
        .unwrap();
    assert_eq!(r.action, Action::Bootstrap);
    assert_eq!(
        fake.calls(),
        [
            argv(Verb::Print, AGENT_LABEL, None),
            argv(Verb::Bootstrap, AGENT_LABEL, Some(&canon_plist(h.path()))),
        ]
    );
}

#[test]
fn no_plist_is_setup_needed_and_runs_nothing_after_print() {
    let h = home(false);
    let fake = Arc::new(Fake::default());
    let (seen, mut on) = collect();
    let e = rt()
        .block_on(starter(h.path(), fake.clone()).start(scripted(vec![Ok(json!({}))]), &mut on))
        .unwrap_err();
    assert_eq!(e.reason(), Some("plist_missing"));
    assert_eq!(
        e.detail["plist"],
        canon_plist(h.path()).to_string_lossy().as_ref()
    );
    assert_eq!(fake.calls(), [argv(Verb::Print, AGENT_LABEL, None)]);
    assert!(seen.lock().unwrap().is_empty());
    assert!(!plist_for_home(h.path()).exists(), "S0 writes no plist");
    let a = rt().block_on(starter(h.path(), fake).agent()).unwrap();
    assert_eq!(a.state, AgentState::NotInstalled);
    assert_eq!(a.command, "git-strata daemon start");
}

#[test]
fn agent_state_reports_each_variant() {
    let with = home(true);
    let without = home(false);
    let loaded = Fake {
        loaded: true,
        ..Fake::default()
    };
    assert_eq!(
        agent_state(&loaded, &plist_for_home(without.path())).unwrap(),
        AgentState::Loaded
    );
    let idle = Fake::default();
    assert_eq!(
        agent_state(&idle, &plist_for_home(with.path())).unwrap(),
        AgentState::Installed
    );
    assert_eq!(
        agent_state(&idle, &plist_for_home(without.path())).unwrap(),
        AgentState::NotInstalled
    );
    assert_eq!(
        serde_json::to_value(AgentState::NotInstalled).unwrap(),
        json!("not_installed")
    );
}

#[test]
fn launchctl_failure_carries_its_stderr() {
    let h = home(true);
    let fake = Arc::new(Fake {
        fail: Some("bootstrap"),
        ..Fake::default()
    });
    let (_, mut on) = collect();
    let e = rt()
        .block_on(starter(h.path(), fake).start(scripted(vec![Ok(json!({}))]), &mut on))
        .unwrap_err();
    assert_eq!(e.reason(), Some("launchctl_failed"));
    assert_eq!(e.detail["step"], "bootstrap");
    assert_eq!(e.detail["status"], 5);
    assert_eq!(
        e.detail["stderr"],
        "Bootstrap failed: 5: Input/output error"
    );
}

#[test]
fn tcc_wait_is_reported_as_the_prompt() {
    let h = home(true);
    let fake = Arc::new(Fake {
        loaded: true,
        ..Fake::default()
    });
    let (seen, mut on) = collect();
    let e = rt()
        .block_on(starter(h.path(), fake).start(scripted(vec![down(), waiting(1)]), &mut on))
        .unwrap_err();
    assert_eq!(e.reason(), Some("tcc_pending"));
    assert!(
        seen.lock()
            .unwrap()
            .contains(&Progress::WaitingStore { tcc: true })
    );
}

#[test]
fn a_store_error_that_is_not_tcc_is_its_own_reason() {
    let h = home(true);
    let fake = Arc::new(Fake {
        loaded: true,
        ..Fake::default()
    });
    let (_, mut on) = collect();
    let e = rt()
        .block_on(starter(h.path(), fake).start(scripted(vec![waiting(2)]), &mut on))
        .unwrap_err();
    assert_eq!(e.reason(), Some("store_unavailable"));
    assert_eq!(e.detail["store_error"], "Operation not permitted");
}

#[test]
fn a_daemon_that_never_answers_times_out() {
    let h = home(true);
    let fake = Arc::new(Fake {
        loaded: true,
        ..Fake::default()
    });
    let (seen, mut on) = collect();
    let e = rt()
        .block_on(starter(h.path(), fake).start(scripted(vec![down()]), &mut on))
        .unwrap_err();
    assert_eq!(e.reason(), Some("start_timeout"));
    assert!(!seen.lock().unwrap().contains(&Progress::Ready));
}

#[test]
fn tcc_then_ready_succeeds() {
    let h = home(true);
    let fake = Arc::new(Fake {
        loaded: true,
        ..Fake::default()
    });
    let (seen, mut on) = collect();
    rt().block_on(starter(h.path(), fake).start(
        scripted(vec![waiting(4), waiting(4), Ok(json!({}))]),
        &mut on,
    ))
    .unwrap();
    let s = seen.lock().unwrap();
    assert_eq!(
        s.iter()
            .filter(|p| **p == Progress::WaitingStore { tcc: true })
            .count(),
        1,
        "sent once"
    );
    assert_eq!(s.last(), Some(&Progress::Ready));
}

#[test]
fn time_spent_starting_does_not_count_against_the_start_timeout() {
    let h = home(true);
    let fake = Arc::new(Fake {
        loaded: true,
        ..Fake::default()
    });
    let (seen, mut on) = collect();
    // At least 200 ms of `starting`, against FAST's 120 ms timeout.
    let mut script = vec![down()];
    script.extend((0..40).map(|_| starting()));
    script.push(Ok(json!({})));
    let started = rt()
        .block_on(starter(h.path(), fake).start(scripted(script), &mut on))
        .unwrap();
    assert!(u128::from(started.waited_ms) > FAST.timeout.as_millis());
    assert_eq!(seen.lock().unwrap().last(), Some(&Progress::Ready));
}

/// A daemon that crashes in every start still times out: `starting` answers
/// are free, but they do not give the budget back.
#[test]
fn starting_answers_do_not_reset_the_start_timeout() {
    let mut up = false;
    let started = Instant::now();
    let e = rt()
        .block_on(wait_ready(
            || {
                up = !up;
                std::future::ready(if up { starting() } else { down() })
            },
            FAST,
            &mut |_| {},
        ))
        .unwrap_err();
    assert_eq!(e.reason(), Some("start_timeout"));
    assert!(started.elapsed() < FAST.cap, "ended by the timeout");
}

#[test]
fn a_daemon_that_never_finishes_starting_ends_at_the_cap() {
    let policy = WaitPolicy {
        timeout: Duration::from_millis(20),
        cap: Duration::from_millis(200),
        ..FAST
    };
    let begun = Instant::now();
    let e = rt()
        .block_on(wait_ready(scripted(vec![starting()]), policy, &mut |_| {}))
        .unwrap_err();
    assert_eq!(e.code, "Busy");
    assert_eq!(e.reason(), Some("still_starting"));
    assert!(begun.elapsed() + policy.interval >= policy.cap);
}

#[test]
fn one_start_at_a_time() {
    let h = home(true);
    let fake = Arc::new(Fake {
        loaded: true,
        ..Fake::default()
    });
    let s = Arc::new(Starter::new(
        Some(h.path().to_path_buf()),
        Some(h.path().to_path_buf()),
        fake,
        WaitPolicy {
            interval: Duration::from_millis(20),
            timeout: Duration::from_millis(300),
            ..FAST
        },
    ));
    let rt = rt();
    let first = {
        let s = s.clone();
        rt.spawn(async move {
            let mut on = |_p: Progress| {};
            s.start(scripted(vec![down()]), &mut on).await
        })
    };
    std::thread::sleep(Duration::from_millis(60));
    let mut on = |_p: Progress| {};
    let e = rt
        .block_on(s.start(scripted(vec![Ok(json!({}))]), &mut on))
        .unwrap_err();
    assert_eq!(e.reason(), Some("start_in_flight"));
    assert_eq!(
        rt.block_on(first).unwrap().unwrap_err().reason(),
        Some("start_timeout")
    );
    // The slot is free again.
    let mut on = |_p: Progress| {};
    rt.block_on(s.start(scripted(vec![Ok(json!({}))]), &mut on))
        .unwrap();
}

#[test]
fn no_home_is_no_home() {
    let s = Starter::new(None, None, Arc::new(Fake::default()), FAST);
    let mut on = |_p: Progress| {};
    assert_eq!(
        rt().block_on(s.start(scripted(vec![Ok(json!({}))]), &mut on))
            .unwrap_err()
            .reason(),
        Some("no_home")
    );
}

// ---- D38 (cli.md): login home only, own agent only ----

#[test]
fn a_foreign_home_is_refused_before_any_launchctl() {
    let h = home(true);
    let login = home(true);
    let fake = Arc::new(Fake {
        loaded: true,
        ..Fake::default()
    });
    let s = Starter::new(
        Some(h.path().to_path_buf()),
        Some(login.path().to_path_buf()),
        fake.clone(),
        FAST,
    );
    let (seen, mut on) = collect();
    let e = rt()
        .block_on(s.start(scripted(vec![Ok(json!({}))]), &mut on))
        .unwrap_err();
    assert_eq!(e.code, "InvalidInput");
    assert_eq!(e.reason(), Some("foreign_home"));
    assert_eq!(e.detail["home"], h.path().to_string_lossy().as_ref());
    assert_eq!(
        e.detail["login_home"],
        login.path().to_string_lossy().as_ref()
    );
    assert!(seen.lock().unwrap().is_empty());
    let a = rt().block_on(s.agent()).unwrap();
    assert_eq!(a.state, AgentState::Foreign);
    assert_eq!(a.refusal.unwrap().reason(), Some("foreign_home"));
    assert!(
        fake.calls().is_empty(),
        "no launchctl at all: {:?}",
        fake.calls()
    );
}

#[test]
fn an_unresolvable_login_home_is_refused() {
    let h = home(true);
    let fake = Arc::new(Fake::default());
    let s = Starter::new(Some(h.path().to_path_buf()), None, fake.clone(), FAST);
    let mut on = |_p: Progress| {};
    let e = rt()
        .block_on(s.start(scripted(vec![Ok(json!({}))]), &mut on))
        .unwrap_err();
    assert_eq!(e.reason(), Some("foreign_home"));
    assert!(e.detail["login_home"].is_null());
    let missing = h.path().join("gone");
    let e = scope::lifecycle_scope(&missing, Some(&missing)).unwrap_err();
    assert_eq!(
        e.reason(),
        Some("foreign_home"),
        "a HOME that does not exist"
    );
    assert!(fake.calls().is_empty());
}

#[test]
fn a_symlinked_alias_of_the_login_home_is_the_login_home() {
    let login = home(true);
    let links = tempfile::tempdir().unwrap();
    let alias = links.path().join("alias");
    std::os::unix::fs::symlink(login.path(), &alias).unwrap();
    let fake = Arc::new(Fake::default());
    let s = Starter::new(
        Some(alias),
        Some(login.path().to_path_buf()),
        fake.clone(),
        FAST,
    );
    let mut on = |_p: Progress| {};
    let r = rt()
        .block_on(s.start(scripted(vec![Ok(json!({}))]), &mut on))
        .unwrap();
    assert_eq!(r.action, Action::Bootstrap);
    assert_eq!(
        fake.calls()[1],
        argv(
            Verb::Bootstrap,
            AGENT_LABEL,
            Some(&canon_plist(login.path()))
        ),
        "bootstraps the canonical plist"
    );
}

#[test]
fn an_agent_loaded_from_another_plist_is_foreign_and_not_kickstarted() {
    let h = home(true);
    let other = home(true);
    let loaded = canon_plist(other.path());
    let expected = canon_plist(h.path());
    let dump = job_dump(loaded.to_str(), Some(42));
    for path_key in ["\tpath = ", "\tpath  =  ", "\tpath\t=\t"] {
        let fake = Arc::new(Fake {
            loaded_dump: Some(dump.replacen("\tpath = ", path_key, 1)),
            ..Fake::default()
        });
        let (seen, mut on) = collect();
        let e = rt()
            .block_on(starter(h.path(), fake.clone()).start(scripted(vec![Ok(json!({}))]), &mut on))
            .unwrap_err();
        assert_eq!(e.code, "InvalidInput");
        assert_eq!(e.reason(), Some("foreign_agent"));
        assert_eq!(e.detail["loaded_path"], loaded.to_str().unwrap());
        assert_eq!(e.detail["expected"], expected.to_str().unwrap());
        assert_eq!(fake.calls(), [argv(Verb::Print, AGENT_LABEL, None)]);
        assert!(seen.lock().unwrap().is_empty());
        let a = rt().block_on(starter(h.path(), fake).agent()).unwrap();
        assert_eq!(a.state, AgentState::Foreign);
        assert_eq!(a.refusal.unwrap().reason(), Some("foreign_agent"));
    }
}

#[test]
fn our_own_plist_under_an_alias_or_without_a_path_line_is_ours() {
    let h = home(true);
    let links = tempfile::tempdir().unwrap();
    let alias = links.path().join("alias");
    std::os::unix::fs::symlink(h.path(), &alias).unwrap();
    for from in [
        Some(plist_for_home(&alias).to_string_lossy().into_owned()),
        None,
    ] {
        let fake = Arc::new(Fake {
            loaded_dump: Some(job_dump(from.as_deref(), Some(42))),
            ..Fake::default()
        });
        let mut on = |_p: Progress| {};
        let r = rt()
            .block_on(starter(h.path(), fake).start(scripted(vec![Ok(json!({}))]), &mut on))
            .unwrap();
        assert_eq!(r.action, Action::Kickstart);
    }
}

#[test]
fn loaded_path_reads_only_the_top_level_path() {
    assert_eq!(
        scope::loaded_path(&job_dump(
            Some("/Users/a/Library/LaunchAgents/x.plist"),
            None
        ))
        .as_deref(),
        Some("/Users/a/Library/LaunchAgents/x.plist")
    );
    assert_eq!(
        scope::loaded_path(&job_dump(None, None)),
        None,
        "nested and stdout paths do not count"
    );
    assert_eq!(scope::loaded_path(""), None);
    // A nested dict before the top-level line, and a depth-0 `path =`.
    let t =
        "path = /depth0\nsvc = {\n\tsub = {\n\t\tpath = /nested\n\t}\n\tpath =\n\tpath = /top\n}\n";
    assert_eq!(scope::loaded_path(t).as_deref(), Some("/top"));
    assert_eq!(scope::loaded_path("svc = {\n\tpath => /alien\n}\n"), None);
}

#[test]
fn anchored_keeps_a_deleted_tail_under_a_canonical_ancestor() {
    let d = tempfile::tempdir().unwrap();
    let canon = std::fs::canonicalize(d.path()).unwrap();
    assert_eq!(
        scope::anchored(&d.path().join("gone/x.plist")),
        canon.join("gone/x.plist")
    );
}

#[test]
fn the_login_home_resolves_from_the_password_database() {
    let l = scope::login_home().expect("the test user has a passwd entry");
    assert!(l.is_absolute());
}

#[test]
fn only_the_main_window() {
    assert!(main_only("main").is_ok());
    assert_eq!(
        main_only("tray").unwrap_err().reason(),
        Some("not_main_window")
    );
}

#[test]
fn argv_is_fixed_per_verb() {
    let uid = unsafe { libc::getuid() };
    let domain = format!("gui/{uid}");
    let job = format!("{domain}/{AGENT_LABEL}");
    let plist = "/Users/Test Home/Library/LaunchAgents/com.gwd.git-stratad.plist";
    let expected: [&[&str]; 7] = [
        &["print", &job],
        &["print-disabled", &domain],
        &["kickstart", &job],
        &["bootstrap", &domain, plist],
        &["bootout", &job],
        &["disable", &job],
        &["enable", &job],
    ];
    for (verb, expected) in Verb::ALL.into_iter().zip(expected) {
        assert_eq!(argv(verb, AGENT_LABEL, Some(Path::new(plist))), expected);
    }
}

fn fence_call(
    verb: Verb,
    target: Option<BootoutTarget>,
    label: &str,
    home: &Path,
    login: &Path,
    probe: Outcome,
) -> (Result<(), GuiError>, Vec<Vec<String>>) {
    let mut probe = Some(probe);
    let mut calls = Vec::new();
    let result = dispatch_fence(
        verb,
        label,
        target,
        || scope::lifecycle_scope(home, Some(login)),
        |step| {
            calls.push(argv(step, label, None));
            Ok(if step == Verb::Print {
                probe.take().expect("only one preflight print")
            } else {
                outcome(Some(0), "", "")
            })
        },
    );
    (result, calls)
}

#[test]
fn bootout_dispatch_requires_the_verified_pid_or_stopped_job() {
    let h = home(true);
    let plist = plist_for_home(h.path());
    let job = |pid| job_dump(plist.to_str(), pid);
    let dispatch = |target, dump: &str| {
        fence_call(
            Verb::Bootout,
            Some(target),
            AGENT_LABEL,
            h.path(),
            h.path(),
            outcome(Some(0), "", dump),
        )
    };
    let stopped = job(None);
    let scheduled = stopped.replace("\tstate = not running", "\tstate = spawn scheduled");
    for (target, dump) in [
        (BootoutTarget::Sealed(42), job(Some(42))),
        (BootoutTarget::Stopped, stopped),
        (BootoutTarget::Stopped, scheduled),
    ] {
        let (result, calls) = dispatch(target, &dump);
        result.unwrap();
        assert_eq!(
            calls,
            [
                argv(Verb::Print, AGENT_LABEL, None),
                argv(Verb::Bootout, AGENT_LABEL, None)
            ]
        );
    }
    for (target, pid, expected) in [
        (BootoutTarget::Sealed(42), Some(43), Some(42)),
        (BootoutTarget::Sealed(42), None, Some(42)),
        (BootoutTarget::Stopped, Some(43), None),
    ] {
        let (result, calls) = dispatch(target, &job(pid));
        let error = result.unwrap_err();
        assert_eq!(error.reason(), Some("bootout_target_changed"));
        assert_eq!(error.detail["expected_pid"], json!(expected));
        assert_eq!(error.detail["observed_pid"], json!(pid));
        assert_eq!(calls, [argv(Verb::Print, AGENT_LABEL, None)]);
    }
}

#[test]
fn fence_dispatch_handles_explicit_unload_without_bootout() {
    let h = home(false);
    for verb in [Verb::Bootout, Verb::Disable, Verb::Enable] {
        let (result, calls) = fence_call(
            verb,
            Some(BootoutTarget::Stopped),
            AGENT_LABEL,
            h.path(),
            h.path(),
            outcome(Some(113), &missing_job(), ""),
        );
        result.unwrap();
        let mut expected = vec![argv(Verb::Print, AGENT_LABEL, None)];
        if verb != Verb::Bootout {
            expected.push(argv(verb, AGENT_LABEL, None));
        }
        assert_eq!(calls, expected);
    }
}

#[test]
fn fence_dispatch_refuses_foreign_home_label_and_plist() {
    let h = home(true);
    let foreign_home = home(true);
    for verb in [Verb::Bootout, Verb::Disable, Verb::Enable] {
        let stop = Some(BootoutTarget::Stopped);
        let (result, calls) = fence_call(
            verb,
            stop,
            AGENT_LABEL,
            foreign_home.path(),
            h.path(),
            outcome(Some(113), &missing_job(), ""),
        );
        assert_eq!(result.unwrap_err().reason(), Some("foreign_home"));
        assert!(calls.is_empty());

        let (result, calls) = fence_call(
            verb,
            stop,
            "foreign.agent",
            h.path(),
            h.path(),
            outcome(Some(113), &missing_job(), ""),
        );
        assert_eq!(result.unwrap_err().reason(), Some("launchctl_failed"));
        assert!(calls.is_empty());

        let foreign_plist = job_dump(
            Some("/Library/LaunchAgents/com.gwd.git-stratad.plist"),
            None,
        );
        let (result, calls) = fence_call(
            verb,
            stop,
            AGENT_LABEL,
            h.path(),
            h.path(),
            outcome(Some(0), "", &foreign_plist),
        );
        assert_eq!(result.unwrap_err().reason(), Some("foreign_agent"));
        assert_eq!(calls, [argv(Verb::Print, AGENT_LABEL, None)]);
    }
}

#[test]
fn bootout_dispatch_refuses_unverified_or_ambiguous_targets() {
    let h = home(true);
    let (result, calls) = fence_call(
        Verb::Bootout,
        None,
        AGENT_LABEL,
        h.path(),
        h.path(),
        outcome(Some(113), &missing_job(), ""),
    );
    assert_eq!(
        result.unwrap_err().reason(),
        Some("bootout_target_required")
    );
    assert!(calls.is_empty());

    let plist = canon_plist(h.path());
    let stopped_job = job_dump(plist.to_str(), None);
    let unknown = stopped_job.replace("\tstate = not running", "\tstate = unknown");
    for probe in [
        outcome(Some(0), "", &job_dump(None, None)),
        outcome(Some(113), "Could not find domain for user gui", ""),
        outcome(Some(0), "", "truncated dump"),
        outcome(Some(0), "", &unknown),
    ] {
        let (result, calls) = fence_call(
            Verb::Bootout,
            Some(BootoutTarget::Stopped),
            AGENT_LABEL,
            h.path(),
            h.path(),
            probe,
        );
        let error = result.unwrap_err();
        assert_eq!(error.reason(), Some("launchctl_failed"));
        assert_eq!(error.detail["step"], "print");
        assert_eq!(calls, [argv(Verb::Print, AGENT_LABEL, None)]);
    }
}

#[test]
fn bootout_dispatch_observes_a_pid_with_extra_whitespace() {
    let h = home(true);
    let plist = canon_plist(h.path());
    let job = job_dump(plist.to_str(), None).replace(
        "\tstate = not running",
        "\tstate = spawn scheduled\n\tpid  =  42",
    );
    let (result, calls) = fence_call(
        Verb::Bootout,
        Some(BootoutTarget::Stopped),
        AGENT_LABEL,
        h.path(),
        h.path(),
        outcome(Some(0), "", &job),
    );
    let error = result.unwrap_err();
    assert_eq!(error.reason(), Some("bootout_target_changed"));
    assert_eq!(error.detail["observed_pid"], 42);
    assert_eq!(calls, [argv(Verb::Print, AGENT_LABEL, None)]);
}

fn outcome(status: Option<i32>, stderr: &str, out: &str) -> Outcome {
    Outcome {
        status,
        success: status == Some(0),
        stderr: stderr.into(),
        out: out.into(),
    }
}

fn missing_job() -> String {
    let uid = unsafe { libc::getuid() };
    format!("Could not find service \"{AGENT_LABEL}\" in domain for user gui: {uid}\n")
}

#[test]
fn print_requires_the_exact_label_and_domain_to_confirm_unload() {
    let uid = unsafe { libc::getuid() };
    let missing = missing_job();
    assert_eq!(
        outcome(Some(113), &format!("Bad request.\n{missing}"), "").printed_job(AGENT_LABEL),
        Ok(None)
    );
    assert_eq!(
        outcome(Some(113), "Bad request.\n", &missing).printed_job(AGENT_LABEL),
        Ok(None)
    );
    let job = job_dump(None, None);
    assert_eq!(
        outcome(Some(0), "", &job).printed_job(AGENT_LABEL),
        Ok(Some(job))
    );

    for (status, text) in [
        (Some(5), missing.clone()),
        (Some(113), String::new()),
        (
            Some(113),
            format!("Could not find domain for user gui: {uid}"),
        ),
        (Some(113), missing.replace(AGENT_LABEL, "foreign.agent")),
        (Some(113), missing.replace("user gui:", "uid:")),
        (Some(113), format!("{}0\n", missing.trim_end())),
        (
            Some(113),
            missing.replace(&format!("gui: {uid}"), &format!("gui: {}", uid + 1)),
        ),
    ] {
        let error = outcome(status, &text, "")
            .printed_job(AGENT_LABEL)
            .unwrap_err();
        assert_eq!(error.reason(), Some("launchctl_failed"));
        assert_eq!(error.detail["step"], "print");
        assert_eq!(error.detail["status"], json!(status));
    }
}

#[test]
fn print_does_not_count_a_truncated_diagnostic_as_missing() {
    let missing = missing_job();
    let line = missing.trim_end();
    let padding = "x".repeat(8 * 1024 - line.len() - 1);
    let stderr = format!("{padding}\n{line}0\n");
    // Non-probe stdout and stderr use the same bounded pipe reader.
    let capture =
        String::from_utf8(read_stdout(Verb::Bootout, stderr.as_bytes()).unwrap()).unwrap();
    assert!(
        outcome(Some(113), &capture, "")
            .printed_job(AGENT_LABEL)
            .is_err()
    );
}

#[test]
fn print_disabled_reads_only_the_exact_label_in_a_complete_table() {
    let table = |entries: &str| format!("disabled services = {{\n{entries}\n}}\n");
    for (value, expected) in [
        ("disabled", true),
        ("true", true),
        ("enabled", false),
        ("false", false),
    ] {
        let out = table(&format!(
            "\t\"{AGENT_LABEL}.other\" => disabled\n\t\"{AGENT_LABEL}\" => {value}"
        ));
        assert_eq!(
            outcome(Some(0), "", &out).disabled(AGENT_LABEL),
            Ok(expected)
        );
    }
    let out = table(&format!("\t\"{AGENT_LABEL}.other\" => disabled"));
    assert_eq!(outcome(Some(0), "", &out).disabled(AGENT_LABEL), Ok(false));
    let empty = "disabled services = (no disabled services)\n";
    assert_eq!(outcome(Some(0), "", empty).disabled(AGENT_LABEL), Ok(false));
    assert!(
        outcome(Some(1), "probe failure", empty)
            .disabled(AGENT_LABEL)
            .is_err()
    );

    for out in [
        String::new(),
        "disabled services = {\n".into(),
        table(&format!("\t\"{AGENT_LABEL}\" => unknown")),
        table(&format!(
            "\t\"{AGENT_LABEL}\" => enabled\n\t\"{AGENT_LABEL}\" => disabled"
        )),
    ] {
        let error = outcome(Some(0), "", &out)
            .disabled(AGENT_LABEL)
            .unwrap_err();
        assert_eq!(error.reason(), Some("launchctl_failed"));
        assert_eq!(error.detail["step"], "print-disabled");
    }
    let error = outcome(Some(1), "probe failure", &table(""))
        .disabled(AGENT_LABEL)
        .unwrap_err();
    assert_eq!(error.detail["status"], 1);
}

#[test]
fn large_job_dumps_keep_the_pid_and_closing_brace() {
    let job = job_dump(None, Some(42)).replace(
        "\t\tpath = /nested\n",
        &"\t\tEXTRA => a-long-value\n".repeat(600),
    );
    assert!(job.find("\tpid = 42").unwrap() > 8 * 1024);
    let stdout = String::from_utf8(read_stdout(Verb::Print, job.as_bytes()).unwrap()).unwrap();
    let printed = outcome(Some(0), "", &stdout)
        .printed_job(AGENT_LABEL)
        .unwrap()
        .unwrap();
    assert_eq!(printed_pid(&printed), Some(Some(42)));
    assert_eq!(
        printed_exit_timeout(&printed),
        Some(Duration::from_secs(900))
    );

    let error = outcome(Some(5), "", &stdout)
        .printed_job(AGENT_LABEL)
        .unwrap_err();
    assert!(error.detail["stderr"].as_str().unwrap().len() <= 8 * 1024);
}

#[test]
fn a_large_disabled_table_can_find_the_label_after_eight_kib() {
    let entries: String = (0..400)
        .map(|index| format!("\t\"com.example.long.{index}\" => enabled\n"))
        .collect();
    assert!(entries.len() > 8 * 1024);
    let table = format!("disabled services = {{\n{entries}\t\"{AGENT_LABEL}\" => disabled\n}}\n");
    let stdout =
        String::from_utf8(read_stdout(Verb::PrintDisabled, table.as_bytes()).unwrap()).unwrap();
    assert_eq!(
        outcome(Some(0), "", &stdout).disabled(AGENT_LABEL),
        Ok(true)
    );
}

#[test]
fn a_failed_print_never_falls_back_to_bootstrap() {
    let h = home(true);
    let fake = Arc::new(Fake {
        fail: Some("print"),
        ..Fake::default()
    });
    let (seen, mut on) = collect();
    let error = rt()
        .block_on(starter(h.path(), fake.clone()).start(scripted(vec![Ok(json!({}))]), &mut on))
        .unwrap_err();
    assert_eq!(error.reason(), Some("launchctl_failed"));
    assert!(seen.lock().unwrap().is_empty());
    assert_eq!(fake.calls(), [argv(Verb::Print, AGENT_LABEL, None)]);
}

struct TestClock {
    start: Instant,
    elapsed: Mutex<Duration>,
}

impl Clock for TestClock {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH + *self.elapsed.lock().unwrap()
    }

    fn monotonic(&self) -> Instant {
        self.start + *self.elapsed.lock().unwrap()
    }

    fn sleep(&self, duration: Duration) -> UpdateFuture<'_, ()> {
        Box::pin(async move { *self.elapsed.lock().unwrap() += duration })
    }
}

fn resolve_bootout(
    child: Option<Result<(), GuiError>>,
    exit_timeout: u64,
    probes: Vec<Result<Option<String>, GuiError>>,
) -> (BootoutOutcome, Vec<u64>) {
    let clock = TestClock {
        start: Instant::now(),
        elapsed: Mutex::default(),
    };
    let mut observed_at = Vec::new();
    let mut probes = probes.into_iter();
    let verdict = rt().block_on(wait_for_bootout(
        || {
            observed_at.push(clock.monotonic().duration_since(clock.start).as_secs());
            std::future::ready(probes.next().expect("an unexpected print probe"))
        },
        Path::new(BOOTOUT_PLIST),
        &clock,
        Duration::from_secs(exit_timeout),
        child.as_ref(),
    ));
    assert_eq!(probes.next(), None, "every expected probe was used");
    (verdict, observed_at)
}

const BOOTOUT_PLIST: &str = "/fake-home/Library/LaunchAgents/com.gwd.git-stratad.plist";

fn loaded_job(pid: Option<u32>) -> Result<Option<String>, GuiError> {
    Ok(Some(job_dump(Some(BOOTOUT_PLIST), pid)))
}

#[test]
fn different_pids_remain_visible_after_braces_in_environment_values() {
    let job = |pid| {
        job_dump(Some(BOOTOUT_PLIST), Some(pid)).replace(
            "\t\tpath = /nested\n",
            "\t\tFRAGMENT => prefix {\n\t\tBRACE => {\n\t\tpid => 99\n",
        )
    };
    let before = job(42);
    let after = job(43);
    assert_eq!(printed_pid(&before), Some(Some(42)));
    assert_eq!(printed_pid(&after), Some(Some(43)));

    let child = Err(GuiError::launchctl_failed(
        "bootout",
        Some(5),
        "bootout failed",
    ));
    let probes = vec![Ok(Some(before.clone())), Ok(Some(before)), Ok(Some(after))];
    assert_eq!(
        resolve_bootout(Some(child), 5, probes),
        (BootoutOutcome::Uncertain, vec![0, 5, 10])
    );
}

#[test]
fn an_incomplete_job_dump_cannot_prove_a_stopped_job() {
    let stopped = job_dump(None, None);
    for malformed in [
        stopped.trim_end_matches("}\n").to_owned(),
        stopped.replacen("\t}\n", "", 1),
        format!("{stopped}}}\n"),
        stopped.replace("\tstate = not running", "\tstate = running"),
        stopped.replace("\tstate = not running\n", ""),
        stopped.replace("\tstate = not running", "\tpid => 42"),
    ] {
        assert_eq!(printed_pid(&malformed), None, "{malformed}");
    }
}

#[test]
fn bootout_is_done_when_a_later_print_confirms_unload() {
    let failed_probe = GuiError::launchctl_failed("print", Some(5), "probe failure");
    for child in [
        Ok(()),
        Err(GuiError::launchctl_failed("bootout", None, "timed out")),
    ] {
        assert_eq!(
            resolve_bootout(Some(child), 7, vec![Err(failed_probe.clone()), Ok(None)]),
            (BootoutOutcome::Unloaded, vec![0, 5]),
        );
    }
}

#[test]
fn bootout_definite_failure_requires_nonzero_exit_and_two_stable_reads_after_timeout() {
    let failed = GuiError::launchctl_failed("bootout", Some(5), "bootout failed");
    for pid in [Some(42), None] {
        assert_eq!(
            resolve_bootout(Some(Err(failed.clone())), 7, vec![loaded_job(pid); 4]),
            (BootoutOutcome::DefiniteFailure, vec![0, 5, 7, 12]),
        );
    }
}

#[test]
fn bootout_keeps_uncertain_outcomes_distinct_from_definite_failure() {
    for child in [
        Some(Ok(())),
        Some(Err(GuiError::launchctl_failed(
            "bootout",
            None,
            "timed out",
        ))),
        None,
    ] {
        assert_eq!(
            resolve_bootout(child, 5, vec![loaded_job(Some(42)); 2]),
            (BootoutOutcome::Uncertain, vec![0, 5]),
        );
    }
    let failed = GuiError::launchctl_failed("bootout", Some(5), "bootout failed");
    for later in [
        loaded_job(Some(43)),
        Err(GuiError::launchctl_failed(
            "print",
            Some(5),
            "probe failure",
        )),
        Ok(Some("truncated dump".to_string())),
        Ok(Some(
            job_dump(Some(BOOTOUT_PLIST), Some(42)).replace("\tstate = running", "\tpid = 43"),
        )),
    ] {
        let probes = vec![loaded_job(Some(42)), loaded_job(Some(42)), later];
        assert_eq!(
            resolve_bootout(Some(Err(failed.clone())), 5, probes),
            (BootoutOutcome::Uncertain, vec![0, 5, 10]),
        );
    }
}

#[test]
fn bootout_polling_cannot_confirm_failure_from_an_unknown_state() {
    let stopped = job_dump(Some(BOOTOUT_PLIST), None);
    let unknown = Ok(Some(
        stopped.replace("\tstate = not running", "\tstate = unknown"),
    ));
    let failed = Some(Err(GuiError::launchctl_failed(
        "bootout",
        Some(5),
        "bootout failed",
    )));

    assert_eq!(
        resolve_bootout(
            failed.clone(),
            5,
            vec![
                Ok(Some(stopped.clone())),
                Ok(Some(stopped)),
                unknown.clone()
            ],
        ),
        (BootoutOutcome::Uncertain, vec![0, 5, 10])
    );
    assert_eq!(
        resolve_bootout(failed, 5, vec![unknown; 2]),
        (BootoutOutcome::Uncertain, vec![0, 5])
    );
}

#[test]
fn bootout_polling_requires_owned_plist_in_first_post_timeout_probe() {
    let failed = GuiError::launchctl_failed("bootout", Some(5), "bootout failed");
    for path in [Some("/foreign/agent.plist"), None] {
        let probes = vec![loaded_job(None), Ok(Some(job_dump(path, None)))];
        assert_eq!(
            resolve_bootout(Some(Err(failed.clone())), 5, probes),
            (BootoutOutcome::Uncertain, vec![0, 5]),
            "service dump path: {path:?}"
        );
    }
}

#[test]
fn bootout_polling_requires_owned_plist_in_second_post_timeout_probe() {
    let failed = GuiError::launchctl_failed("bootout", Some(5), "bootout failed");
    for path in [Some("/foreign/agent.plist"), None] {
        let probes = vec![
            loaded_job(None),
            loaded_job(None),
            Ok(Some(job_dump(path, None))),
        ];
        assert_eq!(
            resolve_bootout(Some(Err(failed.clone())), 5, probes),
            (BootoutOutcome::Uncertain, vec![0, 5, 10]),
            "service dump path: {path:?}"
        );
    }
}

/// The code of a Rust file without comments and without its test module.
fn code(src: &str) -> String {
    let body = src.split("#[cfg(test)]").next().unwrap();
    body.lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn literals(code: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur: Option<String> = None;
    let mut esc = false;
    for c in code.chars() {
        match (&mut cur, c) {
            (None, '"') => cur = Some(String::new()),
            (Some(_), _) if esc => esc = false,
            (Some(_), '\\') => esc = true,
            (Some(s), '"') => {
                out.push(std::mem::take(s));
                cur = None;
            }
            (Some(s), ch) => s.push(ch),
            _ => {}
        }
    }
    out
}

/// §6.1: the service uses fixed launchctl verbs and cannot force a restart.
#[test]
fn service_uses_only_fixed_launchctl_verbs() {
    let files = [
        ("mod.rs", include_str!("mod.rs")),
        ("launchctl.rs", include_str!("launchctl.rs")),
        ("scope.rs", include_str!("scope.rs")),
        (
            "commands/service.rs",
            include_str!("../commands/service.rs"),
        ),
    ];
    let forbidden = [
        "stop", "kill", "remove", "unload", "-k", "signal", "sigterm",
    ];
    // Keys `launchctl print` writes, read by the dump parser, never argv.
    let parsed_keys = ["last terminating signal"];
    for (name, src) in files {
        let c = code(src);
        for lit in literals(&c) {
            if name == "scope.rs" && parsed_keys.contains(&lit.as_str()) {
                continue;
            }
            for token in lit.split_whitespace() {
                assert!(
                    !forbidden.iter().any(|arg| token.eq_ignore_ascii_case(arg)),
                    "{name}: forbidden argv token {token:?}"
                );
            }
        }
        for f in ["fn stop", "fn kill", "fn remove", "fn unregister", ".kill("] {
            assert!(!c.contains(f), "{name} has {f}");
        }
    }
    let lc = code(include_str!("launchctl.rs"));
    assert!(lc.contains("Command::new(LAUNCHCTL)"));
    assert!(lc.contains("pub const LAUNCHCTL: &str = \"/bin/launchctl\";"));
    assert_eq!(LAUNCHCTL, "/bin/launchctl");
    assert!(lc.contains(".env_clear()"));
    assert!(!lc.contains(".arg("));
    assert_eq!(lc.matches(".args(").count(), 1);
    assert!(lc.contains(".args(argv(verb, label, plist))"));
    let verbs: Vec<_> = lc
        .lines()
        .filter(|line| line.trim_start().starts_with("Verb::"))
        .flat_map(literals)
        .collect();
    assert_eq!(
        verbs,
        [
            "print",
            "print-disabled",
            "kickstart",
            "bootstrap",
            "bootout",
            "disable",
            "enable"
        ]
    );
}

const UPDATER_COMMAND_BUILDER: &str = r"
    fn command(operation: Operation<'_>, login_home: &Path) -> Command {
        let (program, args) = operation.argv();
        let mut command = Command::new(program);
        command.args(args).env_clear().envs(environment(login_home));
        command
    }
";

fn without_whitespace(source: &str) -> String {
    source.chars().filter(|c| !c.is_whitespace()).collect()
}

fn uses_fixed_updater_command(source: &str) -> bool {
    source.contains(&without_whitespace(UPDATER_COMMAND_BUILDER))
        && ["Command::new(", ".args(", ".env_clear(", ".envs("]
            .into_iter()
            .all(|call| source.matches(call).count() == 1)
        && [".arg(", ".env(", ".env_remove(", ".pre_exec("]
            .into_iter()
            .all(|call| !source.contains(call))
}

#[test]
fn updater_spawn_guard_checks_the_builder_and_refuses_later_changes() {
    let allowed = without_whitespace(UPDATER_COMMAND_BUILDER);
    assert!(uses_fixed_updater_command(&allowed));
    for (checked, replacement) in [
        ("Command::new(program)", "Command::new(\"/usr/bin/false\")"),
        (".args(args)", ".args(other_args)"),
        (".env_clear()", ""),
        ("environment(login_home)", "environment(other_home)"),
    ] {
        assert!(!uses_fixed_updater_command(
            &allowed.replace(checked, replacement)
        ));
    }
    assert!(!uses_fixed_updater_command(&format!(
        "{allowed}command.arg(extra);"
    )));
    assert!(!uses_fixed_updater_command(&format!(
        "{allowed}command.env(key,value);"
    )));
}

/// Process constructors are confined to the launchctl, autostart, and updater runners.
#[test]
fn nothing_else_spawns_a_process() {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let launchctl = src.join("service/launchctl.rs");
    let update_exec = src.join("update/exec.rs");
    let autostart = src.join("autostart.rs");
    let mut files = Vec::new();
    walk(&src, &mut files);
    for f in files {
        let text = std::fs::read_to_string(&f).unwrap();
        let c = without_whitespace(&code(&text));
        let n = c.matches("Command::new(").count();
        if f == launchctl {
            assert_eq!(n, 1);
        } else if f == autostart {
            // Open at login may only run /bin/launchctl for print-disabled
            // and enable of io.github.dickwu.git-strata.login.
            assert_eq!(n, 1, "{} spawns a process", f.display());
            assert!(
                c.contains("Command::new(launchctl::LAUNCHCTL)"),
                "autostart.rs must spawn only {LAUNCHCTL}",
                LAUNCHCTL = crate::service::launchctl::LAUNCHCTL
            );
        } else if f == update_exec {
            // T00 has only the operation list and environment. Once the
            // runner lands, its sole constructor must apply both to the
            // actual command, without subsequent argument or env changes.
            let has_runner = c.contains("Command") || c.contains("fncommand(");
            assert_eq!(n, usize::from(has_runner));
            if has_runner {
                assert!(
                    uses_fixed_updater_command(&c),
                    "update/exec.rs must use {UPDATER_COMMAND_BUILDER}"
                );
            }
        } else {
            assert_eq!(n, 0, "{} spawns a process", f.display());
            assert!(
                !c.contains("process::Command"),
                "{} uses process::Command",
                f.display()
            );
        }
    }
}

#[test]
fn reregister_stopped_job_goes_through_the_dispatch_fence() {
    let h = home(true);
    let plist = plist_for_home(h.path());
    let dump = job_dump(plist.to_str(), None);

    struct Fence {
        home: PathBuf,
        dump: String,
        trace: Mutex<Vec<&'static str>>,
    }

    impl ServiceManager for Fence {
        fn print(&self, _: &str) -> Result<Option<String>, GuiError> {
            Ok(Some(self.dump.clone()))
        }
        fn kickstart(&self, _: &str) -> Result<(), GuiError> {
            panic!("re-register must not kickstart")
        }
        fn bootstrap(&self, _: &Path) -> Result<(), GuiError> {
            self.trace.lock().unwrap().push("bootstrap");
            Ok(())
        }
        fn bootout(&self, label: &str) -> Result<(), GuiError> {
            fence_call(
                Verb::Bootout,
                None,
                label,
                &self.home,
                &self.home,
                outcome(Some(0), "", &self.dump),
            )
            .0
        }
        fn bootout_targeted(&self, label: &str, target: BootoutTarget) -> Result<(), GuiError> {
            let result = fence_call(
                Verb::Bootout,
                Some(target),
                label,
                &self.home,
                &self.home,
                outcome(Some(0), "", &self.dump),
            )
            .0;
            if result.is_ok() {
                self.trace.lock().unwrap().push("bootout");
            }
            result
        }
        fn disable(&self, _: &str) -> Result<(), GuiError> {
            self.trace.lock().unwrap().push("disable");
            Ok(())
        }
        fn enable(&self, _: &str) -> Result<(), GuiError> {
            self.trace.lock().unwrap().push("enable");
            Ok(())
        }
    }

    let stopped = Fence {
        home: h.path().to_path_buf(),
        dump: dump.clone(),
        trace: Mutex::new(Vec::new()),
    };
    reregister_stopped_job(&stopped, &plist).unwrap();
    assert_eq!(
        *stopped.trace.lock().unwrap(),
        ["disable", "bootout", "enable", "bootstrap"]
    );
    assert_eq!(
        stopped.bootout(AGENT_LABEL).unwrap_err().reason(),
        Some("bootout_target_required")
    );

    let running = job_dump(plist.to_str(), Some(41));
    let live = Fence {
        home: h.path().to_path_buf(),
        dump: running,
        trace: Mutex::new(Vec::new()),
    };
    let error = reregister_stopped_job(&live, &plist).unwrap_err();
    assert_eq!(error.reason(), Some("bootout_target_changed"));
    assert_eq!(*live.trace.lock().unwrap(), ["disable", "enable"]);
}

/// Codex r3 #5 (mythos plan slice 5): a launchd job whose process stays up
/// for the first `running_prints` prints, then exits; bootout unloads it and
/// bootstrap loads and starts it again.
struct OldProcess {
    running_prints: Mutex<u32>,
    loaded: Mutex<bool>,
    calls: Mutex<Vec<Verb>>,
    /// Codex l2r2 #5: inside the launch gate, right before dispatch (its
    /// settle check), the plist is rewritten to name this other program.
    swap_on_settle: Mutex<Option<(PathBuf, PathBuf)>>,
    /// Codex l2r3 #1: at the first `mutation_outstanding` (the journal
    /// reconciliation Start runs after the click), a current CLI's
    /// `daemon stop` records its intent at this path.
    stop_on_outstanding: Mutex<Option<PathBuf>>,
    /// Codex l2r3 #1: `enable` outlasts the CLI stop's gate wait; the stop
    /// goes ahead without the gate and records its intent at this path.
    stop_on_enable: Mutex<Option<PathBuf>>,
    /// Codex l2r3 #4: set at the first `mutation_outstanding` (the settle
    /// probe inside the launch gate): the bundled build is replaced then.
    replaced_on_settle: Arc<std::sync::atomic::AtomicBool>,
}

impl OldProcess {
    fn new(running_prints: u32) -> Arc<OldProcess> {
        Arc::new(OldProcess {
            running_prints: Mutex::new(running_prints),
            loaded: Mutex::new(true),
            calls: Mutex::new(Vec::new()),
            swap_on_settle: Mutex::new(None),
            stop_on_outstanding: Mutex::new(None),
            stop_on_enable: Mutex::new(None),
            replaced_on_settle: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        })
    }
    fn calls(&self) -> Vec<Verb> {
        self.calls.lock().unwrap().clone()
    }
    fn count(&self, verb: Verb) -> usize {
        self.calls().iter().filter(|v| **v == verb).count()
    }
    fn record(&self, verb: Verb) {
        self.calls.lock().unwrap().push(verb);
    }
}

impl ServiceManager for OldProcess {
    fn print(&self, _label: &str) -> Result<Option<String>, GuiError> {
        self.record(Verb::Print);
        if !*self.loaded.lock().unwrap() {
            return Ok(None);
        }
        let mut left = self.running_prints.lock().unwrap();
        let pid = (*left > 0).then_some(42);
        *left = left.saturating_sub(1);
        Ok(Some(job_dump(None, pid)))
    }
    fn kickstart(&self, _label: &str) -> Result<(), GuiError> {
        self.record(Verb::Kickstart);
        Ok(())
    }
    fn bootstrap(&self, _plist: &Path) -> Result<(), GuiError> {
        self.record(Verb::Bootstrap);
        *self.loaded.lock().unwrap() = true;
        *self.running_prints.lock().unwrap() = u32::MAX;
        Ok(())
    }
    fn bootout(&self, _label: &str) -> Result<(), GuiError> {
        self.record(Verb::Bootout);
        *self.loaded.lock().unwrap() = false;
        Ok(())
    }
    fn disable(&self, _label: &str) -> Result<(), GuiError> {
        self.record(Verb::Disable);
        Ok(())
    }
    fn enable(&self, _label: &str) -> Result<(), GuiError> {
        self.record(Verb::Enable);
        if let Some(intent) = self.stop_on_enable.lock().unwrap().take() {
            std::fs::create_dir_all(intent.parent().unwrap()).unwrap();
            std::fs::write(intent, b"{\"pid\":8}\n").unwrap();
        }
        Ok(())
    }
    fn print_disabled(&self, _label: &str) -> Result<bool, GuiError> {
        self.record(Verb::PrintDisabled);
        Ok(false)
    }
    fn mutation_outstanding(&self, _label: &str) -> Result<bool, GuiError> {
        if let Some((plist, other)) = self.swap_on_settle.lock().unwrap().take() {
            crate::update::registration::write_test_plist(&plist, &other);
        }
        self.replaced_on_settle
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(intent) = self.stop_on_outstanding.lock().unwrap().take() {
            std::fs::create_dir_all(intent.parent().unwrap()).unwrap();
            std::fs::write(intent, b"{\"pid\":7}\n").unwrap();
        }
        Ok(false)
    }
}

/// Codex l2r2 #5: the plist is replaced after Start read it, inside the
/// gate right before dispatch: the bootstrap is refused, nothing loads.
#[test]
fn start_never_bootstraps_a_plist_replaced_before_dispatch() {
    let h = home(true);
    let plist = plist_for_home(h.path());
    let ours = h.path().join("git-stratad");
    let other = h.path().join("other-daemon");
    std::fs::write(&ours, b"daemon").unwrap();
    std::fs::write(&other, b"other").unwrap();
    crate::update::registration::write_test_plist(&plist, &ours);
    let old = OldProcess::new(0);
    *old.loaded.lock().unwrap() = false;
    *old.swap_on_settle.lock().unwrap() = Some((plist.clone(), other));
    let starter = Starter::new(
        Some(h.path().to_path_buf()),
        Some(h.path().to_path_buf()),
        old.clone(),
        FAST,
    )
    .with_lifecycle(Arc::new(tokio::sync::Mutex::new(())));
    let mut on = |_p: Progress| {};
    let error = rt()
        .block_on(starter.start(|| std::future::ready(down()), &mut on))
        .unwrap_err();
    assert_eq!(error.reason(), Some("agent_program_mismatch"));
    assert_eq!(old.count(Verb::Bootstrap), 0, "{:?}", old.calls());
}

/// A Start with the lifecycle lock and a build check reporting a change.
fn changed_build_starter(home: &Path, sm: Arc<OldProcess>) -> Starter {
    Starter::new(Some(home.to_path_buf()), Some(home.to_path_buf()), sm, FAST)
        .with_lifecycle(Arc::new(tokio::sync::Mutex::new(())))
        .with_build_check(Arc::new(|| true))
}

/// Codex l2r1 #5: a release app opened outside /Applications has no build
/// check (no installed build identity). Unknown is changed: a stopped job
/// is re-registered, never kickstarted on a possibly replaced executable.
#[test]
fn start_without_a_build_check_reregisters_instead_of_kickstarting() {
    let h = home(true);
    let old = OldProcess::new(0);
    let watched = old.clone();
    let probe = move || {
        std::future::ready(if watched.count(Verb::Bootstrap) > 0 {
            Ok(json!({}))
        } else {
            down()
        })
    };
    let starter = Starter::new(
        Some(h.path().to_path_buf()),
        Some(h.path().to_path_buf()),
        old.clone(),
        FAST,
    )
    .with_lifecycle(Arc::new(tokio::sync::Mutex::new(())));
    let mut on = |_p: Progress| {};
    rt().block_on(starter.start(probe, &mut on)).unwrap();
    assert_eq!(old.count(Verb::Kickstart), 0, "{:?}", old.calls());
    assert_eq!(old.count(Verb::Bootstrap), 1, "{:?}", old.calls());
}

#[test]
fn start_never_kickstarts_a_changed_build_whose_process_is_still_running() {
    let h = home(true);
    let old = OldProcess::new(u32::MAX);
    let mut on = |_p: Progress| {};
    let r = rt()
        .block_on(
            changed_build_starter(h.path(), old.clone())
                .start(scripted(vec![down(), down(), Ok(json!({}))]), &mut on),
        )
        .unwrap();
    // The old process answered: Start is done, and nothing was dispatched.
    assert_eq!(r.action, Action::Observed);
    for verb in [
        Verb::Kickstart,
        Verb::Bootstrap,
        Verb::Disable,
        Verb::Bootout,
        Verb::Enable,
    ] {
        assert_eq!(old.count(verb), 0, "{verb:?} in {:?}", old.calls());
    }
}

#[test]
fn start_reregisters_once_the_old_process_is_gone() {
    let h = home(true);
    // Running for Start's own print and the first observation's two.
    let old = OldProcess::new(5);
    let watched = old.clone();
    let probe = move || {
        std::future::ready(if watched.count(Verb::Bootstrap) > 0 {
            Ok(json!({}))
        } else {
            down()
        })
    };
    let mut on = |_p: Progress| {};
    let r = rt()
        .block_on(changed_build_starter(h.path(), old.clone()).start(probe, &mut on))
        .unwrap();
    assert_eq!(r.action, Action::Observed);
    assert_eq!(old.count(Verb::Kickstart), 0, "{:?}", old.calls());
    assert_eq!(old.count(Verb::Disable), 1, "{:?}", old.calls());
    assert_eq!(old.count(Verb::Bootout), 1, "{:?}", old.calls());
    assert_eq!(old.count(Verb::Bootstrap), 1, "{:?}", old.calls());
}

#[test]
fn start_times_out_without_dispatching_when_the_process_never_serves() {
    let h = home(true);
    let old = OldProcess::new(u32::MAX);
    let mut on = |_p: Progress| {};
    let e = rt()
        .block_on(
            changed_build_starter(h.path(), old.clone()).start(scripted(vec![down()]), &mut on),
        )
        .unwrap_err();
    assert_eq!(e.reason(), GuiError::start_waited(&Seen::Down, 0).reason());
    for verb in [
        Verb::Kickstart,
        Verb::Bootstrap,
        Verb::Disable,
        Verb::Bootout,
        Verb::Enable,
    ] {
        assert_eq!(old.count(verb), 0, "{verb:?} in {:?}", old.calls());
    }
}

#[test]
fn an_old_process_that_is_still_starting_is_observed_past_the_timeout() {
    let h = home(true);
    let old = OldProcess::new(u32::MAX);
    let mut on = |_p: Progress| {};
    let mut script: Vec<_> = (0..40).map(|_| starting()).collect();
    script.push(Ok(json!({})));
    let r = rt()
        .block_on(changed_build_starter(h.path(), old.clone()).start(scripted(script), &mut on))
        .unwrap();
    assert_eq!(r.action, Action::Observed);
    assert_eq!(old.count(Verb::Bootstrap), 0, "{:?}", old.calls());
}

/// Start holds the lifecycle lock while it watches the old process and while
/// it waits for the new one, so both use up the same cap.
#[test]
fn watching_the_old_process_leaves_the_new_one_the_rest_of_the_cap() {
    let h = home(true);
    // Gone by the time the first observation has its answer.
    let old = OldProcess::new(3);
    let policy = WaitPolicy {
        cap: Duration::from_millis(100),
        ..FAST
    };
    let probes = Arc::new(Mutex::new(0));
    let counted = probes.clone();
    let probe = move || {
        let mut n = counted.lock().unwrap();
        *n += 1;
        let answer = if *n == 1 { policy.cap } else { Duration::ZERO };
        async move {
            tokio::time::sleep(answer).await;
            starting()
        }
    };
    let e = rt()
        .block_on(
            Starter::new(
                Some(h.path().to_path_buf()),
                Some(h.path().to_path_buf()),
                old.clone(),
                policy,
            )
            .with_lifecycle(Arc::new(tokio::sync::Mutex::new(())))
            .with_build_check(Arc::new(|| true))
            .start(probe, &mut |_| {}),
        )
        .unwrap_err();
    assert_eq!(e.reason(), Some("still_starting"));
    assert_eq!(old.count(Verb::Bootstrap), 1, "{:?}", old.calls());
    assert_eq!(*probes.lock().unwrap(), 2, "one per wait");
}

/// Codex l2r2 #5: the bundled daemon is replaced by a same-version build
/// while Start waits for the launch gate. The build check runs once Start
/// holds the gate (right before dispatch), so the stopped job is
/// re-registered, never kickstarted on the old registration. The check
/// here sees the replacement only when the gate is held.
#[test]
fn a_build_replaced_while_start_waits_for_the_gate_is_never_kickstarted() {
    let h = home(true);
    let old = OldProcess::new(0);
    let watched = old.clone();
    let probe = move || {
        std::future::ready(if watched.count(Verb::Bootstrap) > 0 {
            Ok(json!({}))
        } else {
            down()
        })
    };
    let dir = crate::update::registration::config_dir_for_home(h.path());
    let starter = Starter::new(
        Some(h.path().to_path_buf()),
        Some(h.path().to_path_buf()),
        old.clone(),
        FAST,
    )
    .with_lifecycle(Arc::new(tokio::sync::Mutex::new(())))
    .with_build_check(Arc::new(move || {
        crate::update::registration::LaunchGate::acquire(&dir, Duration::ZERO).is_err()
    }));
    let mut on = |_p: Progress| {};
    rt().block_on(starter.start(probe, &mut on)).unwrap();
    assert_eq!(old.count(Verb::Kickstart), 0, "{:?}", old.calls());
    assert_eq!(old.count(Verb::Bootstrap), 1, "{:?}", old.calls());
}

/// Codex l2r3 #1: a current CLI's `daemon stop` lands after the Start
/// click, while Start reconciles an earlier bootstrap record. Only the stop
/// observed at the click is lifted: this one holds (`cli_stopped`), its
/// intent stays, nothing is dispatched.
#[test]
fn a_cli_stop_after_the_start_click_holds() {
    let h = home(true);
    let plist = plist_for_home(h.path());
    let dir = crate::update::registration::config_dir_for_home(h.path());
    let intent = dir.join(crate::update::registration::STOP_INTENT);
    let store = crate::update::txn::TxnStore::new(crate::update::cache::path(h.path()));
    std::fs::create_dir_all(crate::update::cache::path(h.path()).parent().unwrap()).unwrap();
    crate::update::reregister_journal::begin_bootstrap(&store, &plist, &dir).unwrap();
    let old = OldProcess::new(0);
    *old.loaded.lock().unwrap() = false;
    *old.stop_on_outstanding.lock().unwrap() = Some(intent.clone());
    let starter = Starter::new(
        Some(h.path().to_path_buf()),
        Some(h.path().to_path_buf()),
        old.clone(),
        FAST,
    )
    .with_lifecycle(Arc::new(tokio::sync::Mutex::new(())));
    let mut on = |_p: Progress| {};
    let error = rt()
        .block_on(starter.start(|| std::future::ready(down()), &mut on))
        .unwrap_err();
    assert_eq!(error.reason(), Some("cli_stopped"), "{error:?}");
    assert!(intent.exists(), "the stop issued after the click stands");
    assert_eq!(old.count(Verb::Bootstrap), 0, "{:?}", old.calls());
    assert_eq!(old.count(Verb::Kickstart), 0, "{:?}", old.calls());
}

/// The stop recorded before the click is the one Start lifts.
#[test]
fn a_cli_stop_before_the_start_click_is_lifted() {
    let h = home(true);
    let dir = crate::update::registration::config_dir_for_home(h.path());
    let intent = dir.join(crate::update::registration::STOP_INTENT);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(&intent, b"{\"pid\":6}\n").unwrap();
    let old = OldProcess::new(0);
    *old.loaded.lock().unwrap() = false;
    let watched = old.clone();
    let probe = move || {
        std::future::ready(if watched.count(Verb::Bootstrap) > 0 {
            Ok(json!({}))
        } else {
            down()
        })
    };
    let starter = Starter::new(
        Some(h.path().to_path_buf()),
        Some(h.path().to_path_buf()),
        old.clone(),
        FAST,
    )
    .with_lifecycle(Arc::new(tokio::sync::Mutex::new(())));
    let mut on = |_p: Progress| {};
    rt().block_on(starter.start(probe, &mut on)).unwrap();
    assert!(!intent.exists());
    assert_eq!(old.count(Verb::Bootstrap), 1, "{:?}", old.calls());
}

/// Codex l2r3 #1: a changed build is re-registered (disable, bootout,
/// enable, bootstrap under the gate). The `enable` is slow enough for a
/// CLI stop to go ahead without the gate: its intent is re-read right
/// before `bootstrap`, which is never sent.
#[test]
fn a_cli_stop_during_a_slow_enable_holds_the_reregister() {
    let h = home(true);
    let dir = crate::update::registration::config_dir_for_home(h.path());
    let intent = dir.join(crate::update::registration::STOP_INTENT);
    let old = OldProcess::new(0);
    *old.stop_on_enable.lock().unwrap() = Some(intent.clone());
    let mut on = |_p: Progress| {};
    let error = rt()
        .block_on(
            changed_build_starter(h.path(), old.clone())
                .start(|| std::future::ready(down()), &mut on),
        )
        .unwrap_err();
    assert_eq!(error.reason(), Some("cli_stopped"), "{error:?}");
    // The re-register's enable, then the unwind's (the label stays enabled).
    assert!(old.count(Verb::Enable) >= 1, "{:?}", old.calls());
    assert_eq!(old.count(Verb::Bootstrap), 0, "{:?}", old.calls());
    assert!(intent.exists());
}

/// Codex l2r3 #3: Start bootstraps an installed, unloaded plist with launch
/// evidence and its shutdown baseline, like the supervisor's own first
/// bootstrap. A 0.3.4-0.3.6 CLI that boots the new job out before the
/// daemon records anything is then recognised (`external_unload`), so the
/// supervisor leaves it stopped.
#[test]
fn start_journals_its_bootstrap_of_an_unloaded_job() {
    let h = home(true);
    let dir = crate::update::registration::config_dir_for_home(h.path());
    std::fs::create_dir_all(crate::update::cache::path(h.path()).parent().unwrap()).unwrap();
    let old = OldProcess::new(0);
    *old.loaded.lock().unwrap() = false;
    let watched = old.clone();
    let probe = move || {
        std::future::ready(if watched.count(Verb::Bootstrap) > 0 {
            Ok(json!({}))
        } else {
            down()
        })
    };
    let starter = Starter::new(
        Some(h.path().to_path_buf()),
        Some(h.path().to_path_buf()),
        old.clone(),
        FAST,
    )
    .with_lifecycle(Arc::new(tokio::sync::Mutex::new(())));
    let mut on = |_p: Progress| {};
    let started = rt().block_on(starter.start(probe, &mut on)).unwrap();
    assert_eq!(started.action, Action::Bootstrap);
    assert_eq!(old.count(Verb::Bootstrap), 1, "{:?}", old.calls());
    let store = crate::update::txn::TxnStore::new(crate::update::cache::path(h.path()));
    assert!(crate::update::reregister_journal::external_unload(
        &store, &dir
    ));
    assert_eq!(
        crate::update::reregister_journal::pending(&store).unwrap(),
        None,
        "the record closed once the child settled"
    );
}

/// Codex l2r3 #3: Start watches a changed build's old process. A frozen
/// CLI boots the whole job out meanwhile: that is a stop, not a process
/// exit (which leaves the registration loaded), so nothing is re-registered.
/// Codex l3r1 #3: Start cleared the earlier unload evidence, so it keeps
/// this stop as evidence: with an older non-SIGTERM shutdown record the
/// next supervisor pass leaves the job stopped too.
#[test]
fn start_never_reregisters_a_job_booted_out_while_it_observed() {
    let h = home(true);
    let dir = crate::update::registration::config_dir_for_home(h.path());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("last_shutdown.json"),
        r#"{"mode":"hold","epoch":"e1"}"#,
    )
    .unwrap();
    let old = OldProcess::new(u32::MAX);
    let watched = old.clone();
    let probe = move || {
        *watched.loaded.lock().unwrap() = false;
        std::future::ready(down())
    };
    let mut on = |_p: Progress| {};
    let error = rt()
        .block_on(changed_build_starter(h.path(), old.clone()).start(probe, &mut on))
        .unwrap_err();
    assert_eq!(error.reason(), Some("cli_stopped"), "{error:?}");
    for verb in [Verb::Kickstart, Verb::Bootstrap, Verb::Enable] {
        assert_eq!(old.count(verb), 0, "{verb:?} in {:?}", old.calls());
    }
    // The next supervisor pass (as after a relaunch: only disk state).
    let decision = crate::update::registration::recover_sync(
        h.path(),
        &crate::socket::socket_for_home(h.path()),
        old.as_ref(),
        crate::update::registration::RegistrationStamp::from_bundle("0.3.7", None),
        &h.path().join("git-stratad"),
        Duration::ZERO,
    )
    .unwrap();
    assert_eq!(
        decision,
        crate::update::registration::Supervise::StayStopped
    );
    for verb in [Verb::Kickstart, Verb::Bootstrap, Verb::Enable] {
        assert_eq!(old.count(verb), 0, "{verb:?} in {:?}", old.calls());
    }
}

/// Codex l2r3 #4: the plist names an executable that is missing when Start
/// reads it, and is replaced (naming another, existing program) while the
/// launch settles. The program Start read is kept as the identity: the
/// bootstrap is refused, never sent unverified.
#[test]
fn start_never_bootstraps_a_replacement_of_a_plist_whose_program_was_missing() {
    let h = home(true);
    let plist = plist_for_home(h.path());
    let ours = h.path().join("missing-daemon");
    let other = h.path().join("other-daemon");
    std::fs::write(&other, b"other").unwrap();
    crate::update::registration::write_test_plist(&plist, &ours);
    let old = OldProcess::new(0);
    *old.loaded.lock().unwrap() = false;
    *old.swap_on_settle.lock().unwrap() = Some((plist.clone(), other));
    let starter = Starter::new(
        Some(h.path().to_path_buf()),
        Some(h.path().to_path_buf()),
        old.clone(),
        FAST,
    )
    .with_lifecycle(Arc::new(tokio::sync::Mutex::new(())));
    let mut on = |_p: Progress| {};
    let error = rt()
        .block_on(starter.start(|| std::future::ready(down()), &mut on))
        .unwrap_err();
    assert_eq!(error.reason(), Some("agent_program_mismatch"), "{error:?}");
    assert_eq!(old.count(Verb::Bootstrap), 0, "{:?}", old.calls());
}

/// Codex l2r3 #4: a plist Start cannot read a program from is never
/// bootstrapped (no identity to verify at dispatch).
#[test]
fn start_never_bootstraps_a_plist_without_a_readable_program() {
    let h = home(true);
    std::fs::write(plist_for_home(h.path()), "<plist/>").unwrap();
    let old = OldProcess::new(0);
    *old.loaded.lock().unwrap() = false;
    let starter = Starter::new(
        Some(h.path().to_path_buf()),
        Some(h.path().to_path_buf()),
        old.clone(),
        FAST,
    )
    .with_lifecycle(Arc::new(tokio::sync::Mutex::new(())));
    let mut on = |_p: Progress| {};
    let error = rt()
        .block_on(starter.start(|| std::future::ready(down()), &mut on))
        .unwrap_err();
    assert_eq!(error.reason(), Some("agent_program_mismatch"), "{error:?}");
    assert_eq!(old.count(Verb::Bootstrap), 0, "{:?}", old.calls());
}

/// Codex l2r3 #4: the bundled build is replaced while Start's kickstart
/// waits for an earlier label change to settle (inside the gate, after the
/// first build check). The final decision is made after settlement: the
/// stopped job is re-registered, never kickstarted.
#[test]
fn a_build_replaced_during_settlement_is_never_kickstarted() {
    let h = home(true);
    let old = OldProcess::new(0);
    let watched = old.clone();
    let probe = move || {
        std::future::ready(if watched.count(Verb::Bootstrap) > 0 {
            Ok(json!({}))
        } else {
            down()
        })
    };
    let replaced = old.replaced_on_settle.clone();
    let starter = Starter::new(
        Some(h.path().to_path_buf()),
        Some(h.path().to_path_buf()),
        old.clone(),
        FAST,
    )
    .with_lifecycle(Arc::new(tokio::sync::Mutex::new(())))
    .with_build_check(Arc::new(move || {
        replaced.load(std::sync::atomic::Ordering::SeqCst)
    }));
    let mut on = |_p: Progress| {};
    rt().block_on(starter.start(probe, &mut on)).unwrap();
    assert_eq!(old.count(Verb::Kickstart), 0, "{:?}", old.calls());
    assert_eq!(old.count(Verb::Bootstrap), 1, "{:?}", old.calls());
}

thread_local! {
    /// Codex l3r1 #2: runs in [`journaled_bootstrap`] after its first
    /// check, before the journal's evidence write.
    static AFTER_FIRST_CHECK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
}

pub(super) fn after_first_check() {
    if let Some(hook) = AFTER_FIRST_CHECK.with(|hook| hook.borrow_mut().take()) {
        hook();
    }
}

/// Codex l3r1 #2: the journal's evidence write waits on its interprocess
/// lock (held here) after the first program and stop check. The plist is
/// replaced, or a CLI stop recorded, during that wait: the final check
/// right before the service call refuses, nothing is bootstrapped, and the
/// launch counts as undispatched.
#[test]
fn a_change_during_the_journal_write_is_never_bootstrapped() {
    for (change, reason) in [("plist", "agent_program_mismatch"), ("stop", "cli_stopped")] {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("cfg");
        std::fs::create_dir_all(&config).unwrap();
        let plist = dir.path().join("agent.plist");
        let ours = dir.path().join("git-stratad");
        let other = dir.path().join("other-daemon");
        std::fs::write(&ours, b"ours").unwrap();
        std::fs::write(&other, b"other").unwrap();
        crate::update::registration::write_test_plist(&plist, &ours);
        let update_json = dir.path().join("update.json");
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(update_json.with_extension("lock"))
            .unwrap();
        lock.lock().unwrap();
        let old = OldProcess::new(0);
        let (checked, first_check) = std::sync::mpsc::channel::<()>();
        let dispatch = {
            let (old, plist, ours, config) =
                (old.clone(), plist.clone(), ours.clone(), config.clone());
            let journal = crate::update::txn::TxnStore::new(update_json.clone());
            std::thread::spawn(move || {
                AFTER_FIRST_CHECK.with(|hook| {
                    *hook.borrow_mut() = Some(Box::new(move || checked.send(()).unwrap()));
                });
                let dispatched = std::cell::Cell::new(false);
                let result = journaled_bootstrap(
                    old.as_ref(),
                    &plist,
                    Some(&ours),
                    &config,
                    &journal,
                    &dispatched,
                );
                (result, dispatched.get())
            })
        };
        first_check.recv().unwrap();
        match change {
            "plist" => crate::update::registration::write_test_plist(&plist, &other),
            _ => std::fs::write(
                config.join(crate::update::registration::STOP_INTENT),
                b"{\"pid\":9}\n",
            )
            .unwrap(),
        }
        lock.unlock().unwrap();
        let (result, dispatched) = dispatch.join().unwrap();
        let error = result.unwrap_err();
        assert_eq!(error.reason(), Some(reason), "{change}: {error:?}");
        assert!(
            !dispatched,
            "{change}: a failed final check is undispatched"
        );
        assert_eq!(old.count(Verb::Bootstrap), 0, "{change}: {:?}", old.calls());
    }
}

/// Codex l3r3 #2: a failure of the bootout call itself (its child timed out
/// or exited non-zero) can follow an unload that landed, so it is marked
/// `dispatched: true`; a refusal before the call (the preflight print) is
/// not.
#[test]
fn a_failed_bootout_call_is_marked_dispatched_and_a_preflight_refusal_is_not() {
    let h = home(true);
    let plist = plist_for_home(h.path());
    let dump = job_dump(plist.to_str(), None);
    let call = |fail_print: bool| {
        dispatch_fence(
            Verb::Bootout,
            AGENT_LABEL,
            Some(BootoutTarget::Stopped),
            || scope::lifecycle_scope(h.path(), Some(h.path())),
            |step| match step {
                Verb::Print if fail_print => {
                    Err(GuiError::launchctl_failed("print", Some(1), "probe failed"))
                }
                Verb::Print => Ok(outcome(Some(0), "", &dump)),
                _ => Err(GuiError::launchctl_failed(
                    "bootout",
                    None,
                    "no answer within 30 s",
                )),
            },
        )
        .unwrap_err()
    };
    assert_eq!(call(false).detail["dispatched"], json!(true));
    assert_ne!(call(true).detail["dispatched"], json!(true));
}

#[tokio::test]
async fn wait_ready_forwards_startup_progress_and_tolerates_older_daemons() {
    let policy = WaitPolicy {
        interval: Duration::from_millis(5),
        timeout: Duration::from_secs(2),
        ..FAST
    };
    let step = std::sync::atomic::AtomicUsize::new(0);
    let mut seen = Vec::new();
    wait_ready(
        || {
            let n = step.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                match n {
                    // Older daemon without startup_progress
                    0 => Err(GuiError::new(
                        strata_types::Code::Busy,
                        "git-stratad is starting",
                        json!({ "reason": "starting" }),
                    )),
                    // Newer daemon reporting quick_check
                    1 => Err(GuiError::new(
                        strata_types::Code::Busy,
                        "git-stratad is starting",
                        json!({
                            "reason": "starting",
                            "startup_progress": {
                                "stage": "quick_check",
                                "label": "Checking store integrity",
                                "detail": "2.3 GiB store.db",
                                "elapsed_ms": 4200,
                                "indeterminate": true
                            }
                        }),
                    )),
                    // Determinate session scan
                    2 => Err(GuiError::new(
                        strata_types::Code::Busy,
                        "git-stratad is starting",
                        json!({
                            "reason": "starting",
                            "startup_progress": {
                                "stage": "scanning_sessions",
                                "label": "Scanning sessions",
                                "current": 12,
                                "total": 48,
                                "percent": 25,
                                "elapsed_ms": 5000,
                                "indeterminate": false
                            }
                        }),
                    )),
                    _ => Ok(json!({ "ok": true })),
                }
            }
        },
        policy,
        &mut |p| seen.push(p),
    )
    .await
    .unwrap();

    assert_eq!(
        seen.len(),
        5,
        "expected Waiting + 3 Recovering + Ready: {seen:?}"
    );
    assert_eq!(seen[0], Progress::Waiting);
    assert_eq!(
        seen[1],
        Progress::Recovering {
            startup_progress: None
        }
    );
    match &seen[2] {
        Progress::Recovering {
            startup_progress: Some(p),
        } => {
            assert_eq!(p.stage, "quick_check");
            assert!(p.indeterminate);
            assert_eq!(p.detail.as_deref(), Some("2.3 GiB store.db"));
        }
        other => panic!("unexpected progress[2]: {other:?}"),
    }
    match &seen[3] {
        Progress::Recovering {
            startup_progress: Some(p),
        } => {
            assert_eq!(p.stage, "scanning_sessions");
            assert_eq!(p.current, Some(12));
            assert_eq!(p.total, Some(48));
            assert_eq!(p.percent, Some(25));
            assert!(!p.indeterminate);
        }
        other => panic!("unexpected progress[3]: {other:?}"),
    }
    assert_eq!(seen[4], Progress::Ready);
}
