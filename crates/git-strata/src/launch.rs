//! `daemon start` / `daemon stop` (cli.md §3.2, D15, D16, D38): `launchctl`
//! in the per-user `gui/<uid>` domain with the agent plist at
//! `~/Library/LaunchAgents/com.gwd.git-stratad.plist`. Neither touches the
//! socket.
//!
//! D38: both act only when the resolved HOME is the login home
//! (`plist::lifecycle_scope`), checked before any `launchctl`, and only on
//! an agent loaded from this home's plist. The `gui/<uid>` domain is per
//! user, not per HOME, so a temp HOME must never reach it.
//!
//! `launchctl` is looked up on `PATH` here on purpose (strata-daemon's
//! installer runs `/bin/launchctl`): the integration tests run the binary
//! with a recorder-only PATH. Unit tests inject [`Launchctl`] through the
//! `_with` variants; [`start`]/[`stop`] themselves are never called by a test.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::json;
use strata_daemon::plist::{agent_plist_path, anchored, lifecycle_scope, login_home};
use strata_types::{Code, StrataError};

use crate::Result;
use crate::envelope::Envelope;

/// How long `stop` waits for launchd to drop the service after bootout.
const STOP_WAIT: Duration = Duration::from_secs(10);
const STOP_POLL: Duration = Duration::from_millis(100);

/// The one place a `launchctl` process is spawned.
pub trait Launchctl {
    /// The exit code (none on signal) and combined stdout and stderr.
    fn run(&self, args: &[&str]) -> Result<(Option<i32>, String)>;
}

/// Production: `launchctl` from `PATH`.
pub struct PathLaunchctl;

impl Launchctl for PathLaunchctl {
    fn run(&self, args: &[&str]) -> Result<(Option<i32>, String)> {
        let out = Command::new("launchctl")
            .args(args)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .output()
            .map_err(|e| StrataError::new(Code::Unknown, format!("cannot run launchctl: {e}")).with_detail(json!({ "reason": "launchctl" })))?;
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        Ok((out.status.code(), text))
    }
}

fn uid() -> u32 {
    // SAFETY: getuid has no failure mode.
    unsafe { libc::getuid() }
}

fn target() -> String {
    format!("gui/{}/{}", uid(), strata_daemon::AGENT_LABEL)
}

fn failed(what: &str, text: &str) -> StrataError {
    StrataError::new(Code::Unknown, format!("launchctl {what} failed: {}", text.trim()))
        .with_detail(json!({ "reason": "launchctl", "step": what }))
}

/// The top-level `path = <p>` of a `launchctl print` service dump: the plist
/// launchd loaded the agent from. Nested dicts and `stdout path` /
/// `stderr path` do not count. `None` when absent (format change).
pub(crate) fn loaded_path(text: &str) -> Option<String> {
    service_field(text, "path").map(str::to_owned)
}

fn service_field<'a>(text: &'a str, field: &str) -> Option<&'a str> {
    let mut depth = 0i32;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('}') {
            depth -= 1;
            continue;
        }
        if depth == 1
            && let Some((k, v)) = t.split_once(" = ")
            && k.trim() == field
        {
            let v = v.trim();
            if !v.is_empty() && !v.ends_with('{') {
                return Some(v);
            }
        }
        if t.ends_with('{') {
            depth += 1;
        }
    }
    None
}

/// Only launchd's explicit service-not-found reply proves it is unloaded.
fn print_agent(lc: &dyn Launchctl) -> Result<Option<String>> {
    let (status, text) = lc.run(&["print", &target()])?;
    if status == Some(0) {
        return Ok(Some(text));
    }
    if status == Some(113) {
        let missing = format!(
            "Could not find service \"{}\" in domain for user gui:",
            strata_daemon::AGENT_LABEL
        );
        if text.lines().any(|line| {
            line.trim()
                .strip_prefix(&missing)
                .and_then(|uid| uid.trim().trim_end_matches('.').parse::<u32>().ok())
                == Some(uid())
        }) {
            return Ok(None);
        }
    }
    Err(failed("print", &text))
}

/// `print`: is the agent loaded, and (D38) was it loaded from `home`'s plist?
fn loaded_owned(lc: &dyn Launchctl, home: &Path) -> Result<Option<String>> {
    let Some(text) = print_agent(lc)? else {
        return Ok(None);
    };
    let expected = agent_plist_path(home);
    if let Some(lp) = loaded_path(&text)
        && anchored(Path::new(&lp)) != anchored(&expected)
    {
        let t = target();
        return Err(StrataError::new(
            Code::InvalidInput,
            format!(
                "the loaded agent {t} comes from {lp}, not this home's plist {}; nothing was done. If that agent is stale, the human can remove it with `launchctl bootout {t}`.",
                expected.display()
            ),
        )
        .with_detail(json!({ "reason": "foreign_agent", "loaded_path": lp, "expected": expected.to_string_lossy() })));
    }
    Ok(Some(text))
}

fn check_enabled(lc: &dyn Launchctl, domain: &str) -> Result<()> {
    let (status, text) = lc.run(&["print-disabled", domain])?;
    if status != Some(0) {
        return Err(failed("print-disabled", &text));
    }
    let Some(entries) = text.trim_start().strip_prefix("disabled services = {") else {
        return Err(failed("print-disabled", &text));
    };
    let mut disabled = false;
    for line in entries
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        if line == "}" {
            // launchd can print other blocks after the disabled services.
            return if disabled {
                Err(StrataError::new(
                    Code::Unsupported,
                    "The daemon's launch agent is disabled (an app update may be in progress; open GIT STRATA)",
                )
                .with_detail(json!({ "reason": "agent_disabled" })))
            } else {
                Ok(())
            };
        }
        let Some((label, value)) = line.split_once("=>") else {
            return Err(failed("print-disabled", &text));
        };
        if label.trim().trim_matches('"') != strata_daemon::AGENT_LABEL {
            continue;
        }
        match value.trim() {
            "enabled" | "false" => {}
            "disabled" | "true" => disabled = true,
            _ => return Err(failed("print-disabled", &text)),
        }
    }
    Err(failed("print-disabled", &text))
}

pub fn start(home: &Path) -> Result<Envelope> {
    start_with(home, login_home().as_deref(), &PathLaunchctl).inspect_err(|e| {
        if e.detail.as_ref().and_then(|d| d["reason"].as_str()) == Some("agent_disabled") {
            eprintln!("An app update is in progress; open GIT STRATA to finish it");
        }
    })
}

pub fn stop(home: &Path) -> Result<Envelope> {
    stop_with(home, login_home().as_deref(), &PathLaunchctl)
}

/// `daemon stop`'s recorded intent, next to `last_shutdown.json`. The app's
/// supervisor never starts the daemon while it exists, whatever the job's
/// state (a stop against an already-unloaded job, or a daemon that exits
/// while waiting for volume permission, leaves nothing else to see).
/// `daemon start` and the app's Start remove it.
pub const STOP_INTENT: &str = strata_client::launch_gate::STOP_INTENT;

#[cfg(test)]
fn stop_intent_path(home: &Path) -> std::path::PathBuf {
    strata_daemon::config_dir_for_home(home).join(STOP_INTENT)
}

/// How long `start`/`stop` wait for the app to finish a launch dispatch.
const GATE_WAIT: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_secs(30)
};

type Gate = strata_client::launch_gate::LaunchGate;

/// Codex r3 #1: the cross-process launch gate the app also takes around
/// every launch it dispatches on its own.
fn launch_gate(home: &Path) -> Result<Gate> {
    let dir = strata_daemon::config_dir_for_home(home);
    Gate::acquire(&dir, GATE_WAIT).map_err(|e| {
        let reason = if e.kind() == std::io::ErrorKind::WouldBlock {
            "launch_in_flight"
        } else {
            "launch_gate"
        };
        StrataError::new(Code::Busy, format!("could not take the daemon launch gate: {e}"))
            .with_detail(json!({ "reason": reason }))
    })
}

use strata_client::launch_gate::{Inflight, LAUNCH_CEILING};

/// How long `stop` waits on a fresh in-flight marker before it goes ahead.
const LAUNCH_BOUND: Duration = if cfg!(test) {
    Duration::from_millis(300)
} else {
    LAUNCH_CEILING
};
/// How long a stop that went ahead of an app launch keeps re-checking.
const RECHECK: Duration = if cfg!(test) {
    Duration::from_millis(300)
} else {
    Duration::from_secs(15)
};
/// The bound on the one `pgrep` for a launch child past the ceiling.
const PROBE_WAIT: Duration = Duration::from_secs(5);

/// A bounded look for a label-changing launchctl of this login (`None`
/// when it fails); tests inject their own.
pub(crate) type LaunchProbe<'a> = &'a dyn Fn() -> Option<bool>;

fn launch_child_running() -> Option<bool> {
    strata_client::launch_gate::agent_mutation_running(PROBE_WAIT)
}

/// Why a stop went ahead without the app's launch having settled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ahead {
    /// The marker stayed fresh for the whole [`LAUNCH_BOUND`].
    Unsettled,
    /// Past the app's ceiling and its launchctl child still runs (the app
    /// no longer polices it, e.g. it died).
    Overdue,
    /// The app held the launch gate for all of [`GATE_WAIT`] (Codex l2r1
    /// #2): stop goes ahead without the gate instead of refusing.
    GateHeld,
    /// Past the app's ceiling and the probe for its launchctl child failed
    /// (Codex l2r2 #3): nothing waited on, but the recheck still runs.
    ChildUnknown,
}

impl Ahead {
    fn as_str(self) -> &'static str {
        match self {
            Ahead::Unsettled => "launch_unsettled",
            Ahead::Overdue => "launch_child_overdue",
            Ahead::GateHeld => "launch_gate_held",
            Ahead::ChildUnknown => "launch_child_unknown",
        }
    }
}

/// For `stop`: the gate, once no app launch child can still land (the app's
/// [`INFLIGHT`](strata_client::launch_gate::INFLIGHT) marker). The gate is
/// let go between polls so the app's next launch can clear the marker.
/// Never longer than `bound` (peilin's decision, mythos plan slice 4): past
/// it, or with a child past the app's ceiling, the stop goes ahead (and
/// [`recheck`]s afterwards) instead of refusing. An app that holds the gate
/// itself for all of [`GATE_WAIT`] is no refusal either (Codex l2r1 #2): the
/// stop goes ahead without it (`None`).
fn settled_launch_gate(
    home: &Path,
    probe: LaunchProbe<'_>,
    bound: Duration,
) -> Result<(Option<Gate>, Option<Ahead>)> {
    let deadline = Instant::now() + bound;
    loop {
        let gate = match launch_gate(home) {
            Ok(gate) => gate,
            Err(e) if e.detail.as_ref().is_some_and(|d| d["reason"] == "launch_in_flight") => {
                return Ok((None, Some(Ahead::GateHeld)));
            }
            Err(e) => return Err(e),
        };
        match gate.inflight(probe) {
            Inflight::Settled => return Ok((Some(gate), None)),
            Inflight::Overdue => return Ok((Some(gate), Some(Ahead::Overdue))),
            Inflight::Unknown => return Ok((Some(gate), Some(Ahead::ChildUnknown))),
            Inflight::Fresh if Instant::now() >= deadline => {
                return Ok((Some(gate), Some(Ahead::Unsettled)));
            }
            Inflight::Fresh => {}
        }
        drop(gate);
        std::thread::sleep(STOP_POLL);
    }
}

/// What one look for an app launch child found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Child {
    Gone,
    Running,
    /// The probe failed (Codex l2r2 #3): treated as possibly running, so
    /// the recheck keeps looking for its whole window.
    Unknown,
}

fn sample(probe: LaunchProbe<'_>) -> Child {
    match probe() {
        Some(false) => Child::Gone,
        Some(true) => Child::Running,
        None => Child::Unknown,
    }
}

/// After a stop that went ahead of an app launch: a late `bootstrap` can
/// still load the job, so keep looking (with the intent held) until no
/// launch child is seen or `window` ends, booting out whatever loads
/// meanwhile. Each pass samples the child first and the job after it
/// (Codex l2r1 #2): a child that lands and exits in between is seen as
/// loaded, so the pass that sees no child has already made the final
/// observation. Codex l2r2 #3: every bootout is confirmed by launchd
/// dropping the job (within `wait`, else `bootout_wait`), a job loaded at
/// the final observation is a `bootout_wait` failure, never a success, and
/// a failed probe keeps the recheck going. Returns the extra bootouts and
/// the child's state at the end.
fn recheck(
    home: &Path,
    lc: &dyn Launchctl,
    probe: LaunchProbe<'_>,
    window: Duration,
    wait: Duration,
) -> Result<(u32, Child)> {
    let deadline = Instant::now() + window;
    let mut bootouts = 0;
    loop {
        let child = sample(probe);
        let loaded = loaded_owned(lc, home)?.is_some();
        let over = Instant::now() >= deadline;
        if loaded {
            if over {
                // A job that keeps reloading: fail rather than loop.
                return Err(StrataError::new(
                    Code::Unknown,
                    "the agent loaded again after `git-strata daemon stop` booted it out; run `git-strata daemon stop` again",
                )
                .with_detail(json!({ "reason": "launchctl", "step": "bootout_wait", "rebootouts": bootouts })));
            }
            bootout_and_wait(lc, wait)?;
            bootouts += 1;
            continue;
        }
        if child == Child::Gone || over {
            return Ok((bootouts, child));
        }
        std::thread::sleep(STOP_POLL);
    }
}

fn intent_error(e: std::io::Error, what: &str) -> StrataError {
    StrataError::new(Code::Unknown, format!("could not {what}: {e}"))
        .with_detail(json!({ "reason": "stop_intent_unwritable" }))
}

/// Recorded durably before anything changes; a stop whose intent cannot be
/// written does not run (the app could otherwise start the daemon again).
/// Atomic, so it needs no gate (a stop gone ahead of a held gate).
fn record_stop_intent(home: &Path) -> Result<()> {
    let at = strata_types::serde_rfc3339::format(&std::time::SystemTime::now()).ok();
    let dir = strata_daemon::config_dir_for_home(home);
    strata_client::launch_gate::record_stop_intent(&dir, &format!("{}\n", json!({ "by": "cli", "at": at })))
        .map_err(|e| intent_error(e, "record the stop for the app"))
}

fn clear_stop_intent(gate: &Gate) -> Result<()> {
    gate.clear_stop_intent()
        .map_err(|e| intent_error(e, "remove the recorded stop"))
}

pub fn start_with(home: &Path, login: Option<&Path>, lc: &dyn Launchctl) -> Result<Envelope> {
    let home = lifecycle_scope(home, login)?;
    let gate = launch_gate(&home)?;
    clear_stop_intent(&gate)?;
    // The canonical spelling, so launchd records a canonical `path`.
    let p = agent_plist_path(&home);
    if !p.is_file() {
        return Err(StrataError::new(Code::InvalidInput, format!("no agent plist at {}", p.display()))
            .with_detail(json!({ "reason": "no_plist", "path": p.to_string_lossy() })));
    }
    let loaded = loaded_owned(lc, &home)?;
    let domain = format!("gui/{}", uid());
    check_enabled(lc, &domain)?;
    let service = target();
    let plist = p.to_string_lossy();
    let bootstrap = ["bootstrap", domain.as_str(), plist.as_ref()];
    let kickstart = ["kickstart", service.as_str()];
    let args: &[&str] = match loaded {
        None => &bootstrap,
        Some(text) => {
            if service_field(&text, "pid")
                .is_some_and(|pid| pid.parse::<u32>().is_ok_and(|pid| pid > 0))
            {
                return Ok(Envelope::ok(json!({ "already": true })));
            }
            if loaded_path(&text).is_none() {
                return Err(failed(
                    "print",
                    "could not confirm the loaded agent's plist path",
                ));
            }
            &kickstart
        }
    };
    let (status, text) = lc.run(args)?;
    if status != Some(0) {
        return Err(failed(args[0], &text));
    }
    Ok(Envelope::ok(json!({})))
}

/// No plist needed: an agent loaded from a since-deleted plist still stops.
pub fn stop_with(home: &Path, login: Option<&Path>, lc: &dyn Launchctl) -> Result<Envelope> {
    stop_probed(home, login, lc, STOP_WAIT, &launch_child_running)
}

#[cfg(test)]
fn stop_wait(home: &Path, login: Option<&Path>, lc: &dyn Launchctl, wait: Duration) -> Result<Envelope> {
    stop_probed(home, login, lc, wait, &|| Some(false))
}

fn stop_probed(
    home: &Path,
    login: Option<&Path>,
    lc: &dyn Launchctl,
    wait: Duration,
    probe: LaunchProbe<'_>,
) -> Result<Envelope> {
    let home = lifecycle_scope(home, login)?;
    // Recorded first, also when the job is already unloaded, so the app
    // never starts the daemon behind this stop. The gate is held until
    // launchd dropped the job, so no app launch interleaves.
    let (gate, ahead) = settled_launch_gate(&home, probe, LAUNCH_BOUND)?;
    record_stop_intent(&home)?;
    let mut data = if loaded_owned(lc, &home)?.is_none() {
        json!({ "already": true })
    } else {
        bootout_and_wait(lc, wait)?;
        json!({})
    };
    if let Some(ahead) = ahead {
        // Without the gate, an app still holding it may yet dispatch: that
        // counts as a launch child for the recheck.
        let dir = strata_daemon::config_dir_for_home(&home);
        let held = || Gate::acquire(&dir, Duration::ZERO).is_err();
        let child = || if gate.is_none() && held() { Some(true) } else { probe() };
        let (bootouts, child) = recheck(&home, lc, &child, RECHECK, wait)?;
        data["ahead_of_launch"] = json!(ahead.as_str());
        data["rebootouts"] = json!(bootouts);
        match child {
            Child::Gone => {}
            Child::Running => {
                data["launch_child_running"] = json!(true);
                eprintln!(
                    "An earlier launchctl change by GIT STRATA is still running; if the daemon comes back, run `git-strata daemon stop` again"
                );
            }
            Child::Unknown => {
                data["launch_child_unknown"] = json!(true);
                eprintln!(
                    "Could not check for an earlier launchctl change by GIT STRATA; if the daemon comes back, run `git-strata daemon stop` again"
                );
            }
        }
    }
    drop(gate);
    Ok(Envelope::ok(data))
}

fn bootout_and_wait(lc: &dyn Launchctl, wait: Duration) -> Result<()> {
    let (status, text) = lc.run(&["bootout", &target()])?;
    if status != Some(0) {
        return Err(failed("bootout", &text));
    }
    // bootout can return before launchd drops the service (D24).
    let deadline = Instant::now() + wait;
    loop {
        let message = match print_agent(lc) {
            Ok(None) => return Ok(()),
            Ok(Some(_)) => "launchctl bootout returned but the agent is still loaded".into(),
            Err(e) => format!(
                "launchctl bootout returned but unloading could not be confirmed: {}",
                e.message
            ),
        };
        if Instant::now() >= deadline {
            return Err(StrataError::new(Code::Unknown, message)
                .with_detail(json!({ "reason": "launchctl", "step": "bootout_wait" })));
        }
        std::thread::sleep(STOP_POLL);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::fs;
    use std::path::PathBuf;

    use serde_json::Value;

    use super::*;

    /// Records every call; `reply(verb, n)` answers the n-th call (0-based).
    struct Mock<F: Fn(&str, usize) -> (i32, String)> {
        log: RefCell<Vec<String>>,
        reply: F,
    }

    impl<F: Fn(&str, usize) -> (i32, String)> Launchctl for Mock<F> {
        fn run(&self, args: &[&str]) -> Result<(Option<i32>, String)> {
            let n = self.log.borrow().len();
            self.log.borrow_mut().push(args.join(" "));
            let (status, text) = (self.reply)(args[0], n);
            Ok((Some(status), text))
        }
    }

    fn mock<F: Fn(&str, usize) -> (i32, String)>(reply: F) -> Mock<F> {
        Mock { log: RefCell::new(Vec::new()), reply }
    }

    fn not_found() -> (i32, String) {
        (
            113,
            format!(
                "Could not find service \"{}\" in domain for user gui: {}",
                strata_daemon::AGENT_LABEL,
                uid(),
            ),
        )
    }

    fn disabled_list() -> (i32, String) {
        (0, "disabled services = {\n}\n".into())
    }

    fn dump(path: &Path) -> String {
        format!(
            "{t} = {{\n\tactive count = 1\n\tpath = {p}\n\ttype = LaunchAgent\n\tpid = 42\n\tstdout path = /dev/null\n\tstderr path = /tmp/x.log\n\tenvironment = {{\n\t\tPATH => /usr/bin\n\t}}\n}}\n",
            t = target(),
            p = path.display()
        )
    }

    struct H {
        _t: tempfile::TempDir,
        home: PathBuf,
        alias: PathBuf,
        other: PathBuf,
    }

    fn homes() -> H {
        let t = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(t.path()).unwrap().join("home");
        let other = fs::canonicalize(t.path()).unwrap().join("other");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&other).unwrap();
        let alias = t.path().join("alias");
        std::os::unix::fs::symlink(&home, &alias).unwrap();
        H { _t: t, home, alias, other }
    }

    fn with_plist(home: &Path) -> PathBuf {
        let p = agent_plist_path(home);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, "<plist/>\n").unwrap();
        p
    }

    fn reason(r: Result<Envelope>) -> Value {
        match r {
            Err(e) => e.detail.expect("detail")["reason"].clone(),
            Ok(env) => panic!("expected an error, got {}", env.data),
        }
    }

    fn calls<F: Fn(&str, usize) -> (i32, String)>(m: &Mock<F>) -> Vec<String> {
        m.log.borrow().clone()
    }

    // U1: the incident. A foreign HOME refuses start and stop with zero calls.
    #[test]
    fn foreign_home_refuses_before_any_launchctl() {
        let h = homes();
        with_plist(&h.other);
        let m = mock(|_, _| (0, String::new()));
        assert_eq!(reason(stop_with(&h.other, Some(&h.home), &m)), json!("foreign_home"));
        assert_eq!(reason(start_with(&h.other, Some(&h.home), &m)), json!("foreign_home"));
        assert!(calls(&m).is_empty());
    }

    // U14: login home unresolvable (no entry, empty, missing dir).
    #[test]
    fn unresolvable_login_home_refuses_with_zero_calls() {
        let h = homes();
        with_plist(&h.home);
        let m = mock(|_, _| (0, String::new()));
        for login in [None, Some(PathBuf::new()), Some(h.home.join("missing"))] {
            assert_eq!(reason(stop_with(&h.home, login.as_deref(), &m)), json!("foreign_home"));
            assert_eq!(reason(start_with(&h.home, login.as_deref(), &m)), json!("foreign_home"));
        }
        let e = stop_with(&h.home, None, &m).err().unwrap();
        assert_eq!(e.detail.unwrap()["login_home"], Value::Null);
        assert!(calls(&m).is_empty());
    }

    // U4: HOME empty or a path that does not exist: refused with zero calls.
    #[test]
    fn missing_home_refuses_with_zero_calls() {
        let h = homes();
        with_plist(&h.home);
        let m = mock(|_, _| (0, String::new()));
        for home in [PathBuf::new(), h.home.join("missing")] {
            assert_eq!(reason(stop_with(&home, Some(&h.home), &m)), json!("foreign_home"));
            assert_eq!(reason(start_with(&home, Some(&h.home), &m)), json!("foreign_home"));
        }
        assert!(calls(&m).is_empty());
    }

    // U2/U5 (was daemon_stop_waits_until_launchd_drops_the_agent): owned
    // agent, still listed three times after bootout, then gone (D24).
    #[test]
    fn stop_waits_until_launchd_drops_the_agent() {
        let h = homes();
        let p = agent_plist_path(&h.home);
        let m = mock(|verb, n| match verb {
            "print" if n < 5 => (0, dump(&p)),
            "print" => not_found(),
            _ => (0, String::new()),
        });
        assert_eq!(stop_with(&h.home, Some(&h.home), &m).unwrap().data, json!({}));
        let t = target();
        let mut want = vec![format!("print {t}"), format!("bootout {t}")];
        want.extend(std::iter::repeat_n(format!("print {t}"), 4));
        assert_eq!(calls(&m), want);
    }

    #[test]
    fn stop_reports_an_agent_that_never_leaves() {
        let h = homes();
        let m = mock(|_, _| (0, String::new()));
        let r = stop_wait(&h.home, Some(&h.home), &m, Duration::from_millis(1));
        assert_eq!(r.err().unwrap().detail.unwrap()["step"], json!("bootout_wait"));
    }

    // Codex l2r1 #2 (peilin: stop always proceeds): an app that holds the
    // launch gate past stop's wait no longer makes stop refuse. It records
    // the intent, boots out, and keeps re-checking while the gate is held.
    #[test]
    fn stop_goes_ahead_when_the_app_holds_the_gate_past_its_wait() {
        let h = homes();
        let p = agent_plist_path(&h.home);
        let dir = strata_daemon::config_dir_for_home(&h.home);
        let held = Gate::acquire(&dir, Duration::ZERO).unwrap();
        let loaded = std::cell::Cell::new(true);
        let m = mock(|verb, _| match verb {
            "print" if loaded.get() => (0, dump(&p)),
            "print" => not_found(),
            "bootout" => {
                loaded.set(false);
                (0, String::new())
            }
            _ => panic!("unexpected verb {verb}"),
        });
        let began = Instant::now();
        let data = stop_wait(&h.home, Some(&h.home), &m, Duration::from_secs(1)).unwrap().data;
        assert!(began.elapsed() >= GATE_WAIT);
        assert!(began.elapsed() < GATE_WAIT + RECHECK + Duration::from_secs(5), "bounded");
        assert_eq!(data["ahead_of_launch"], json!("launch_gate_held"));
        // The app still holds the gate at the end: reported, not waited out.
        assert_eq!(data["launch_child_running"], json!(true));
        assert!(stop_intent_path(&h.home).exists());
        assert!(!loaded.get());
        assert!(calls(&m).contains(&format!("bootout {}", target())));
        drop(held);
    }

    // Codex l2r1 #2: a late bootstrap that lands and exits between the
    // recheck's job look and its child look is still booted out (the child
    // is sampled first; the job is observed after it).
    #[test]
    fn a_landing_between_the_recheck_samples_is_booted_out() {
        let h = homes();
        let p = agent_plist_path(&h.home);
        let dir = strata_daemon::config_dir_for_home(&h.home);
        Gate::acquire(&dir, Duration::ZERO).unwrap().mark_inflight().unwrap();
        age_marker(&dir);
        let loaded = std::cell::Cell::new(false);
        let m = mock(|verb, _| match verb {
            "print" if loaded.get() => (0, dump(&p)),
            "print" => not_found(),
            "bootout" => {
                loaded.set(false);
                (0, String::new())
            }
            _ => panic!("unexpected verb {verb}"),
        });
        let probes = std::cell::Cell::new(0);
        let probe = || {
            probes.set(probes.get() + 1);
            match probes.get() {
                // The gate's look: an overdue child, so stop goes ahead.
                1 => Some(true),
                // The child lands its bootstrap and exits right now.
                2 => {
                    loaded.set(true);
                    Some(false)
                }
                _ => Some(false),
            }
        };
        let data = stop_probed(&h.home, Some(&h.home), &m, Duration::from_secs(1), &probe).unwrap().data;
        assert_eq!(data["ahead_of_launch"], json!("launch_child_overdue"));
        assert_eq!(data["rebootouts"], json!(1));
        assert!(!loaded.get(), "the late landing was booted out");
    }

    // Slice 1b: an app launch child that outlived the app's hold of the gate
    // (its marker) keeps stop from recording or booting out while it can
    // settle; mythos slice 4 + peilin: never past a bounded time, after which
    // the stop goes ahead (and re-checks).
    #[test]
    fn stop_waits_for_an_unsettled_app_launch() {
        let h = homes();
        let dir = strata_daemon::config_dir_for_home(&h.home);
        Gate::acquire(&dir, Duration::ZERO).unwrap().mark_inflight().unwrap();
        let clearer = {
            let dir = dir.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                Gate::acquire(&dir, Duration::from_secs(5)).unwrap().clear_inflight().unwrap();
            })
        };
        let m = mock(|verb, _| match verb {
            "print" => not_found(),
            _ => panic!("unexpected verb {verb}"),
        });
        let began = Instant::now();
        let r = stop_wait(&h.home, Some(&h.home), &m, Duration::from_millis(1));
        clearer.join().unwrap();
        // Settled inside the bound: an ordinary stop, nothing extra.
        assert_eq!(r.unwrap().data, json!({ "already": true }));
        assert!(began.elapsed() >= Duration::from_millis(100));
        assert!(stop_intent_path(&h.home).exists());
    }

    #[test]
    fn stop_goes_ahead_after_the_bound_and_rechecks() {
        let h = homes();
        let dir = strata_daemon::config_dir_for_home(&h.home);
        Gate::acquire(&dir, Duration::ZERO).unwrap().mark_inflight().unwrap();
        let m = mock(|verb, _| match verb {
            "print" => not_found(),
            _ => panic!("unexpected verb {verb}"),
        });
        let began = Instant::now();
        let data = stop_wait(&h.home, Some(&h.home), &m, Duration::from_millis(1)).unwrap().data;
        assert!(began.elapsed() >= LAUNCH_BOUND);
        assert!(began.elapsed() < LAUNCH_BOUND + Duration::from_secs(5), "bounded");
        assert_eq!(data["already"], json!(true));
        assert_eq!(data["ahead_of_launch"], json!("launch_unsettled"));
        assert_eq!(data["rebootouts"], json!(0));
        assert!(stop_intent_path(&h.home).exists());
    }

    fn age_marker(dir: &Path) {
        let at = std::time::SystemTime::now() - LAUNCH_CEILING * 2;
        fs::File::options()
            .write(true)
            .open(dir.join(strata_client::launch_gate::INFLIGHT))
            .unwrap()
            .set_modified(at)
            .unwrap();
    }

    // An app launch child past the app's ceiling (the app died): stop goes
    // ahead at once and boots out a bootstrap that lands after its unload.
    #[test]
    fn stop_boots_out_a_late_landing_from_an_overdue_launch_child() {
        let h = homes();
        let p = agent_plist_path(&h.home);
        let dir = strata_daemon::config_dir_for_home(&h.home);
        Gate::acquire(&dir, Duration::ZERO).unwrap().mark_inflight().unwrap();
        age_marker(&dir);
        // 0 print: loaded; 1 bootout; 2 print: gone; 3 print (recheck): the
        // late bootstrap landed; 4 bootout; 5.. print: gone.
        let m = mock(|verb, n| match (verb, n) {
            ("print", 0 | 3) => (0, dump(&p)),
            ("print", _) => not_found(),
            ("bootout", 1 | 4) => (0, String::new()),
            _ => panic!("unexpected {verb} #{n}"),
        });
        let probes = std::cell::Cell::new(0);
        let probe = || {
            probes.set(probes.get() + 1);
            // Running for the gate and the first recheck look, then gone.
            Some(probes.get() <= 2)
        };
        let began = Instant::now();
        let data = stop_probed(&h.home, Some(&h.home), &m, Duration::from_secs(1), &probe).unwrap().data;
        assert!(began.elapsed() < LAUNCH_BOUND, "an overdue child is not waited on");
        assert_eq!(data["ahead_of_launch"], json!("launch_child_overdue"));
        assert_eq!(data["rebootouts"], json!(1));
        assert!(data.get("launch_child_running").is_none());
        let t = target();
        assert_eq!(calls(&m)[..5], [
            format!("print {t}"),
            format!("bootout {t}"),
            format!("print {t}"),
            format!("print {t}"),
            format!("bootout {t}"),
        ]);
        assert!(stop_intent_path(&h.home).exists());
    }

    #[test]
    fn stop_reports_a_launch_child_that_outlives_the_recheck() {
        let h = homes();
        let dir = strata_daemon::config_dir_for_home(&h.home);
        Gate::acquire(&dir, Duration::ZERO).unwrap().mark_inflight().unwrap();
        age_marker(&dir);
        let m = mock(|verb, _| match verb {
            "print" => not_found(),
            _ => panic!("unexpected verb {verb}"),
        });
        let data = stop_probed(&h.home, Some(&h.home), &m, Duration::from_millis(1), &|| Some(true))
            .unwrap()
            .data;
        assert_eq!(data["already"], json!(true));
        assert_eq!(data["ahead_of_launch"], json!("launch_child_overdue"));
        assert_eq!(data["launch_child_running"], json!(true));
    }

    // Codex l2r2 #3: an accepted bootout in the recheck counts only once
    // launchd dropped the job. A late landing that stays loaded after its
    // bootout is a `bootout_wait` failure, never a success.
    #[test]
    fn a_recheck_bootout_that_never_unloads_fails_the_stop() {
        let h = homes();
        let p = agent_plist_path(&h.home);
        let dir = strata_daemon::config_dir_for_home(&h.home);
        Gate::acquire(&dir, Duration::ZERO).unwrap().mark_inflight().unwrap();
        age_marker(&dir);
        // 0 print: loaded; 1 bootout; 2 print: gone; then a late bootstrap
        // lands and the job never leaves again.
        let m = mock(|verb, n| match (verb, n) {
            ("print", 2) => not_found(),
            ("print", _) => (0, dump(&p)),
            ("bootout", _) => (0, String::new()),
            _ => panic!("unexpected {verb} #{n}"),
        });
        let probes = std::cell::Cell::new(0);
        let probe = || {
            probes.set(probes.get() + 1);
            // Overdue for the gate's look, then gone.
            Some(probes.get() == 1)
        };
        let began = Instant::now();
        let r = stop_probed(&h.home, Some(&h.home), &m, Duration::from_millis(200), &probe);
        assert!(began.elapsed() < RECHECK + Duration::from_secs(5), "bounded");
        let Err(error) = r else { panic!("an unconfirmed bootout is no success") };
        let detail = error.detail.unwrap();
        assert_eq!(detail["step"], json!("bootout_wait"));
        assert!(stop_intent_path(&h.home).exists(), "the intent stays recorded");
    }

    // Codex l2r2 #3: a job that is loaded at the recheck's final
    // observation (it keeps reloading past the window) fails the stop.
    #[test]
    fn a_job_still_loaded_when_the_recheck_ends_fails_the_stop() {
        let h = homes();
        let p = agent_plist_path(&h.home);
        let dir = strata_daemon::config_dir_for_home(&h.home);
        Gate::acquire(&dir, Duration::ZERO).unwrap().mark_inflight().unwrap();
        age_marker(&dir);
        // Every bootout is confirmed by one unloaded read; the next read
        // has it loaded again.
        let loaded = std::cell::Cell::new(true);
        let m = mock(|verb, _| match verb {
            "print" if loaded.get() => (0, dump(&p)),
            "print" => {
                loaded.set(true);
                not_found()
            }
            "bootout" => {
                loaded.set(false);
                (0, String::new())
            }
            _ => panic!("unexpected verb {verb}"),
        });
        let probes = std::cell::Cell::new(0);
        let probe = || {
            probes.set(probes.get() + 1);
            Some(probes.get() == 1)
        };
        let r = stop_probed(&h.home, Some(&h.home), &m, Duration::from_millis(200), &probe);
        let Err(error) = r else { panic!("a loaded job at the end is no success") };
        let detail = error.detail.unwrap();
        assert_eq!(detail["step"], json!("bootout_wait"));
    }

    // Codex l2r2 #3: an overdue marker whose child probe fails is not
    // "settled": stop goes ahead and still runs the bounded recheck, which
    // boots out a late landing.
    #[test]
    fn a_failed_child_probe_on_an_overdue_marker_still_rechecks() {
        let h = homes();
        let p = agent_plist_path(&h.home);
        let dir = strata_daemon::config_dir_for_home(&h.home);
        Gate::acquire(&dir, Duration::ZERO).unwrap().mark_inflight().unwrap();
        age_marker(&dir);
        // 0 print: unloaded (already); 1 print (recheck): the late
        // bootstrap landed; 2 bootout; 3.. print: gone.
        let m = mock(|verb, n| match (verb, n) {
            ("print", 1) => (0, dump(&p)),
            ("print", _) => not_found(),
            ("bootout", 2) => (0, String::new()),
            _ => panic!("unexpected {verb} #{n}"),
        });
        let data = stop_probed(&h.home, Some(&h.home), &m, Duration::from_secs(1), &|| None)
            .unwrap()
            .data;
        assert_eq!(data["already"], json!(true));
        assert_eq!(data["ahead_of_launch"], json!("launch_child_unknown"));
        assert_eq!(data["rebootouts"], json!(1));
        assert_eq!(data["launch_child_unknown"], json!(true));
        assert!(calls(&m).contains(&format!("bootout {}", target())));
    }

    // A stale marker with no child is no hold at all.
    #[test]
    fn a_stale_marker_without_a_child_does_not_hold_stop() {
        let h = homes();
        let dir = strata_daemon::config_dir_for_home(&h.home);
        Gate::acquire(&dir, Duration::ZERO).unwrap().mark_inflight().unwrap();
        age_marker(&dir);
        let probe = Some(false);
        let m = mock(|verb, _| match verb {
            "print" => not_found(),
            _ => panic!("unexpected verb {verb}"),
        });
        let data = stop_probed(&h.home, Some(&h.home), &m, Duration::from_millis(1), &|| probe)
            .unwrap()
            .data;
        assert_eq!(data, json!({ "already": true }), "{probe:?}");
    }

    // Codex r3 #1: a stop whose intent cannot be recorded does not run.
    #[test]
    fn stop_refuses_before_bootout_when_the_intent_cannot_be_written() {
        let h = homes();
        // A non-empty directory where the file goes makes the rename fail.
        fs::create_dir_all(stop_intent_path(&h.home).join("blocker")).unwrap();
        let m = mock(|verb, _| panic!("unexpected verb {verb}"));
        let r = stop_wait(&h.home, Some(&h.home), &m, Duration::from_millis(1));
        assert_eq!(reason(r), json!("stop_intent_unwritable"));
        assert!(calls(&m).is_empty());
    }

    // U3/U8 (was daemon_start_stop_do_not_use_the_socket): the full cycle,
    // D16 `already` both ways, and no_plist before launchctl.
    #[test]
    fn start_stop_cycle_and_already() {
        let h = homes();
        let p = with_plist(&h.home);
        let state = RefCell::new(false);
        let m = mock(|verb, _| match verb {
            "print" if *state.borrow() => (0, dump(&p)),
            "print" => not_found(),
            "print-disabled" => disabled_list(),
            "bootstrap" => {
                *state.borrow_mut() = true;
                (0, String::new())
            }
            "bootout" => {
                *state.borrow_mut() = false;
                (0, String::new())
            }
            _ => panic!("unexpected verb {verb}"),
        });
        let intent = stop_intent_path(&h.home);
        assert_eq!(start_with(&h.home, Some(&h.home), &m).unwrap().data, json!({}));
        assert_eq!(start_with(&h.home, Some(&h.home), &m).unwrap().data, json!({ "already": true }));
        assert_eq!(stop_with(&h.home, Some(&h.home), &m).unwrap().data, json!({}));
        assert!(intent.is_file(), "a stop records its intent for the app");
        fs::remove_file(&intent).unwrap();
        assert_eq!(stop_with(&h.home, Some(&h.home), &m).unwrap().data, json!({ "already": true }));
        assert!(intent.is_file(), "also against an already-unloaded job");
        let (uid, t) = (uid(), target());
        let want = vec![
            format!("print {t}"),
            format!("print-disabled gui/{uid}"),
            format!("bootstrap gui/{uid} {}", p.display()),
            format!("print {t}"),
            format!("print-disabled gui/{uid}"),
            format!("print {t}"),
            format!("bootout {t}"),
            format!("print {t}"),
            format!("print {t}"),
        ];
        assert_eq!(calls(&m), want);
        fs::remove_file(&p).unwrap();
        assert_eq!(reason(start_with(&h.home, Some(&h.home), &m)), json!("no_plist"));
        assert_eq!(calls(&m).len(), want.len());
    }

    // Claude r2 C2: an aliased HOME bootstraps the canonical plist path.
    #[test]
    fn start_under_an_alias_bootstraps_the_canonical_plist() {
        let h = homes();
        let p = with_plist(&h.home);
        let m = mock(|verb, _| match verb {
            "print" => not_found(),
            "print-disabled" => disabled_list(),
            "bootstrap" => (0, String::new()),
            _ => panic!("unexpected verb {verb}"),
        });
        assert_eq!(
            start_with(&h.alias, Some(&h.home), &m).unwrap().data,
            json!({})
        );
        assert_eq!(
            calls(&m)[2],
            format!("bootstrap gui/{} {}", uid(), p.display())
        );
    }

    // U6/U7: an agent loaded from another plist is neither stopped nor
    // reported `already`; the message names the manual bootout.
    #[test]
    fn foreign_agent_is_left_alone() {
        let h = homes();
        with_plist(&h.home);
        let foreign = agent_plist_path(&h.other);
        let m = mock(|_, _| (0, dump(&foreign)));
        let e = stop_with(&h.home, Some(&h.home), &m).err().unwrap();
        assert!(e.message.contains(&format!("launchctl bootout {}", target())), "{}", e.message);
        let d = e.detail.unwrap();
        assert_eq!(d["reason"], json!("foreign_agent"));
        assert_eq!(d["loaded_path"], json!(foreign.to_string_lossy()));
        assert_eq!(reason(start_with(&h.home, Some(&h.home), &m)), json!("foreign_agent"));
        assert_eq!(calls(&m), vec![format!("print {}", target()); 2]);
    }

    // U12 (r1 Codex B2): HOME is an alias, launchd reports the canonical
    // path, the plist was deleted: still ours, so print, bootout, poll.
    #[test]
    fn alias_home_with_deleted_plist_still_stops() {
        let h = homes();
        let canon = agent_plist_path(&h.home);
        let m = mock(|verb, n| match verb {
            "print" if n == 0 => (0, dump(&canon)),
            "print" => not_found(),
            _ => (0, String::new()),
        });
        assert_eq!(stop_with(&h.alias, Some(&h.home), &m).unwrap().data, json!({}));
        let t = target();
        assert_eq!(calls(&m), vec![format!("print {t}"), format!("bootout {t}"), format!("print {t}")]);
        // And the reverse: canonical HOME, launchd loaded it via the alias.
        let aliased = agent_plist_path(&h.alias);
        let m = mock(|verb, n| match verb {
            "print" if n == 0 => (0, dump(&aliased)),
            "print" => not_found(),
            _ => (0, String::new()),
        });
        assert_eq!(stop_with(&h.home, Some(&h.alias), &m).unwrap().data, json!({}));
    }

    // U13: trailing slash on HOME.
    #[test]
    fn trailing_slash_home_is_the_login_home() {
        let h = homes();
        let slash = PathBuf::from(format!("{}/", h.home.display()));
        let m = mock(|_, _| not_found());
        assert_eq!(stop_with(&slash, Some(&h.home), &m).unwrap().data, json!({ "already": true }));
    }

    // No top-level `path` line (format change): proceed, the home guard
    // already scoped the call (D38).
    #[test]
    fn missing_path_line_proceeds() {
        let h = homes();
        let m = mock(|verb, n| match verb {
            "print" if n == 0 => (0, "something = {\n\tstderr path = /x\n}\n".to_string()),
            "print" => not_found(),
            _ => (0, String::new()),
        });
        assert_eq!(stop_with(&h.home, Some(&h.home), &m).unwrap().data, json!({}));
    }

    // U11/U16: parser.
    #[test]
    fn loaded_path_takes_only_the_top_level_key() {
        let p = Path::new("/Users/Jane Doe/Library/LaunchAgents/com.gwd.git-stratad.plist");
        assert_eq!(loaded_path(&dump(p)).as_deref(), Some(p.to_str().unwrap()));
        let nested = "svc = {\n\tstderr path = /a\n\tsub = {\n\t\tpath = /nested\n\t}\n\tpath = /top  \n}\n";
        assert_eq!(loaded_path(nested).as_deref(), Some("/top"));
        assert_eq!(loaded_path("svc = {\n\tstdout path = /a\n\tstderr path = /b\n}\n"), None);
        assert_eq!(loaded_path("path = /no/header\n"), None);
        assert_eq!(loaded_path(""), None);
    }
}
