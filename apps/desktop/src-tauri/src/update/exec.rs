//! Process arguments for the desktop updater (version-upgrade design §6.1).
//!
//! The runner clears
//! the inherited environment with `env_clear()` and sets only the variables
//! from `environment`, using the verified login home.

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::{Command, Output};
use std::time::Duration;

use serde_json::json;
use strata_types::Code;

use super::cli_link::{AdminCliLinkInstaller, AdminCliLinkOperation};
use super::setup::SetupExecutor;
use crate::error::GuiError;
use crate::service::bounded::{self, AtDeadline, Refusal, Slot};

const BUNDLED_DAEMON: &str = "/Applications/GIT STRATA.app/Contents/MacOS/git-stratad";
const PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin";
/// A label mutation the app runs, as `pgrep -f` sees it, for this login's
/// domain only. Shared with `git-strata daemon stop` (mythos plan slice 4),
/// which looks for the same process once an in-flight marker is stale.
pub(crate) use strata_client::launch_gate::agent_mutation_pattern;

/// Source and destination pairs for the administrator-approved CLI links.
pub const ADMIN_CLI_LINKS: [(&str, &str); 2] = [
    (
        "/Applications/GIT STRATA.app/Contents/MacOS/git-strata",
        "/usr/local/bin/git-strata",
    ),
    (BUNDLED_DAEMON, "/usr/local/bin/git-stratad"),
];

pub enum Operation<'a> {
    ZipBackup {
        bundle: &'a Path,
        zip: &'a Path,
    },
    UnzipBackup {
        zip: &'a Path,
        staging: &'a Path,
    },
    VerifyCodesign {
        bundle: &'a Path,
    },
    LintPlist {
        plist: &'a Path,
    },
    DaemonVersion,
    DaemonCdhash,
    DaemonRequirement,
    PrintDaemonPlist {
        program: &'a Path,
    },
    CheckDaemonConfig {
        config: &'a Path,
    },
    UpdateSkills,
    BrewUninstallFormula,
    AdminCliLink(AdminCliLinkOperation),
    /// `pgrep -f` for a still-running label mutation by `launchctl` in this
    /// login's domain (read-only; exit 0 = found, 1 = none).
    FindAgentMutation {
        uid: u32,
    },
}

impl<'a> Operation<'a> {
    /// Program and argv passed directly to the process runner. Path operands
    /// come from absolute paths checked by the caller.
    pub fn argv(self) -> (&'static str, Vec<OsString>) {
        let flag = OsStr::new::<str>;
        let (program, args) = match self {
            Self::ZipBackup { bundle, zip } => (
                "/usr/bin/ditto",
                vec![
                    flag("-c"),
                    flag("-k"),
                    flag("--keepParent"),
                    bundle.as_os_str(),
                    zip.as_os_str(),
                ],
            ),
            Self::UnzipBackup { zip, staging } => (
                "/usr/bin/ditto",
                vec![flag("-x"), flag("-k"), zip.as_os_str(), staging.as_os_str()],
            ),
            Self::VerifyCodesign { bundle } => (
                "/usr/bin/codesign",
                vec![
                    flag("--verify"),
                    flag("--deep"),
                    flag("--strict"),
                    bundle.as_os_str(),
                ],
            ),
            Self::LintPlist { plist } => {
                ("/usr/bin/plutil", vec![flag("-lint"), plist.as_os_str()])
            }
            Self::DaemonVersion => (BUNDLED_DAEMON, vec![flag("--version")]),
            Self::DaemonCdhash => (
                "/usr/bin/codesign",
                vec![flag("-dv"), flag("--verbose=4"), flag(BUNDLED_DAEMON)],
            ),
            Self::DaemonRequirement => (
                "/usr/bin/codesign",
                vec![flag("-d"), flag("-r-"), flag(BUNDLED_DAEMON)],
            ),
            Self::PrintDaemonPlist { program } => {
                let mut args = vec![flag("--print-plist")];
                if socket_activation_enabled() {
                    args.push(flag("--sockets"));
                }
                args.push(program.as_os_str());
                (BUNDLED_DAEMON, args)
            }
            Self::CheckDaemonConfig { config } => (
                BUNDLED_DAEMON,
                vec![flag("--check-config"), config.as_os_str()],
            ),
            // It draws a spinner even into a pipe, and prints plain lines with
            // `ACCESSIBLE`. No `CI`: that promises a build machine (frozen
            // lock files, its own telemetry) and leaves every line of the
            // spinner behind.
            Self::UpdateSkills => (
                "/usr/bin/env",
                vec![
                    flag("NO_COLOR=1"),
                    flag("TERM=dumb"),
                    flag("ACCESSIBLE=1"),
                    flag("/opt/homebrew/bin/npx"),
                    flag("skills"),
                    flag("update"),
                    flag("git-strata"),
                    flag("-g"),
                ],
            ),
            // Only the deprecated tap formula, by its full name. The cask has a
            // different name and is never touched here.
            Self::BrewUninstallFormula => (
                "/opt/homebrew/bin/brew",
                vec![
                    flag("uninstall"),
                    flag("--formula"),
                    flag("dickwu/tap/git-strata"),
                ],
            ),
            Self::FindAgentMutation { uid } => {
                return (
                    "/usr/bin/pgrep",
                    vec!["-f".into(), agent_mutation_pattern(uid).into()],
                );
            }
            Self::AdminCliLink(operation) => {
                let (program, args) = operation.argv();
                return (program, Vec::from(args));
            }
        };
        (program, args.into_iter().map(OsStr::to_os_string).collect())
    }
}

/// Whether the LaunchAgent plist the app writes carries the launchd `Sockets`
/// entry. Off until launchd socket activation has been verified under a real
/// launchd (a stopped daemon must stay stopped); `GIT_STRATA_SOCKET_ACTIVATION=1`
/// in the app's environment turns it on for a developer.
const SOCKET_ACTIVATION_DEFAULT: bool = false;

pub(super) fn socket_activation_enabled() -> bool {
    std::env::var("GIT_STRATA_SOCKET_ACTIVATION").map_or(SOCKET_ACTIVATION_DEFAULT, |v| v == "1")
}

pub fn environment(login_home: &Path) -> [(&'static str, &OsStr); 2] {
    [("HOME", login_home.as_os_str()), ("PATH", OsStr::new(PATH))]
}

fn command(operation: Operation<'_>, login_home: &Path) -> Command {
    let (program, args) = operation.argv();
    let mut command = Command::new(program);
    command.args(args).env_clear().envs(environment(login_home));
    command
}

/// How long a read-only probe (`git-stratad --version`, `codesign`) may run.
/// A hung probe must not hold the lifecycle lock or a supervisor pass.
fn probe_deadline(operation: &Operation<'_>) -> Option<Duration> {
    match operation {
        Operation::DaemonVersion | Operation::DaemonCdhash | Operation::DaemonRequirement => {
            Some(Duration::from_secs(20))
        }
        Operation::FindAgentMutation { .. } => Some(Duration::from_secs(5)),
        // `--deep --strict` reads every file in the bundle.
        Operation::VerifyCodesign { .. } => Some(Duration::from_secs(120)),
        _ => None,
    }
}

fn spawn_error(error: std::io::Error) -> GuiError {
    GuiError::new(
        Code::Unknown,
        format!("Could not run the updater operation: {error}"),
        json!({"reason": "update_exec_spawn", "errno": error.raw_os_error()}),
    )
}

fn run(home: &Path, operation: Operation<'_>) -> Result<Output, GuiError> {
    let login = crate::service::scope::login_home();
    let home = crate::service::scope::lifecycle_scope(home, login.as_deref())?;
    let deadline = probe_deadline(&operation);
    let slot = probe_slot(&operation);
    let mut command = command(operation, &home);
    command.current_dir("/");
    match deadline {
        Some(deadline) => output_within(slot, &mut command, deadline),
        None => command.output().map_err(spawn_error),
    }
}

/// One slot per deadlined probe kind (Codex r3 #8): a hung probe of a kind
/// keeps its slot until it settles, and later calls of that kind are refused
/// without spawning.
fn probe_slot(operation: &Operation<'_>) -> &'static Slot {
    static VERSION: Slot = Slot::new();
    static CDHASH: Slot = Slot::new();
    static REQUIREMENT: Slot = Slot::new();
    static MUTATION: Slot = Slot::new();
    static VERIFY: Slot = Slot::new();
    static OTHER: Slot = Slot::new();
    match operation {
        Operation::DaemonVersion => &VERSION,
        Operation::DaemonCdhash => &CDHASH,
        Operation::DaemonRequirement => &REQUIREMENT,
        Operation::FindAgentMutation { .. } => &MUTATION,
        Operation::VerifyCodesign { .. } => &VERIFY,
        _ => &OTHER,
    }
}

/// `Command::output` with a deadline, through the bounded runner: past it
/// the child (ours) gets SIGTERM (never a force-kill, U5 custody rule) and
/// keeps `slot` occupied until it is reaped and both readers returned; the
/// caller gets `update_exec_timeout`.
pub(super) fn output_within(
    slot: &'static Slot,
    command: &mut Command,
    deadline: Duration,
) -> Result<Output, GuiError> {
    match bounded::run(
        slot,
        command,
        deadline,
        AtDeadline::Sigterm,
        Box::new(bounded::read_all),
        Box::new(bounded::read_all),
    ) {
        // Probe output is best effort, as before: a failed read is empty.
        Ok(finished) => Ok(Output {
            status: finished.status,
            stdout: finished.stdout.unwrap_or_default(),
            stderr: finished.stderr.unwrap_or_default(),
        }),
        Err(Refusal::Spawn(error)) => Err(spawn_error(error)),
        Err(Refusal::TimedOut { pid }) => {
            let mut error = exec_timeout(deadline);
            error.detail["pid"] = json!(pid);
            Err(error)
        }
        Err(Refusal::Outstanding { pid }) => {
            let mut error = exec_timeout(deadline);
            error.detail["outstanding"] = json!(true);
            error.detail["spawned"] = json!(false);
            error.detail["outstanding_pid"] = json!(pid);
            Err(error)
        }
    }
}

fn exec_timeout(deadline: Duration) -> GuiError {
    GuiError::new(
        Code::Busy,
        format!(
            "An updater check did not finish within {} s",
            deadline.as_secs()
        ),
        json!({"reason": "update_exec_timeout", "deadline_s": deadline.as_secs()}),
    )
}

/// Whether a label mutation by `launchctl` is still running for this
/// login. Anything but pgrep's "no match" (exit 1) counts as running.
pub(crate) fn agent_mutation_running() -> bool {
    let Some(home) = crate::service::scope::login_home() else {
        return true;
    };
    // SAFETY: getuid has no failure mode.
    let uid = unsafe { libc::getuid() };
    !matches!(run(&home, Operation::FindAgentMutation { uid }), Ok(output) if output.status.code() == Some(1))
}

/// `codesign -d` writes the display text to stderr.
pub(super) fn checked_display(home: &Path, operation: Operation<'_>) -> Result<String, GuiError> {
    let codesign = matches!(
        operation,
        Operation::DaemonCdhash | Operation::DaemonRequirement | Operation::VerifyCodesign { .. }
    );
    let output = run(home, operation)?;
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    if output.status.success() {
        return Ok(text);
    }
    let (code, reason) = if codesign && output.status.code() == Some(1) {
        (Code::CheckFailed, "bad_codesign")
    } else {
        (Code::Unknown, "update_exec_failed")
    };
    Err(GuiError::new(
        code,
        text.trim().chars().take(2048).collect::<String>(),
        json!({"reason": reason, "status": output.status.code()}),
    ))
}

#[allow(dead_code)]
pub(super) const DAEMON_IDENTIFIER: &str = "io.github.dickwu.git-strata.daemon";

pub(super) fn bundled_daemon_cdhash(home: &Path) -> Result<Option<String>, GuiError> {
    Ok(strata_types::cdhash::parse_cdhash(&checked_display(
        home,
        Operation::DaemonCdhash,
    )?))
}

#[allow(dead_code)]
pub(super) fn require_stable_daemon_requirement(home: &Path) -> Result<(), GuiError> {
    let text = checked_display(home, Operation::DaemonRequirement)?;
    if strata_types::cdhash::requirement_pins_certificate(&text, DAEMON_IDENTIFIER) {
        Ok(())
    } else {
        Err(GuiError::new(
            Code::CheckFailed,
            "The bundled daemon is not signed with a stable certificate requirement",
            json!({"reason": "daemon_requirement"}),
        ))
    }
}

pub(super) fn checked(home: &Path, operation: Operation<'_>) -> Result<Vec<u8>, GuiError> {
    let codesign = matches!(operation, Operation::VerifyCodesign { .. });
    let admin = matches!(operation, Operation::AdminCliLink(_));
    let output = run(home, operation)?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let (code, reason) = if admin && stderr.contains("(-128)") {
        (Code::NotConfirmed, "cli_link_cancelled")
    } else if codesign
        && output.status.code() == Some(1)
        && [
            "code object is not signed at all",
            "a sealed resource is missing or invalid",
            "invalid signature",
            "code or signature have been modified",
        ]
        .iter()
        .any(|text| stderr.contains(text))
    {
        (Code::CheckFailed, "bad_codesign")
    } else {
        (Code::Unknown, "update_exec_failed")
    };
    Err(GuiError::new(
        code,
        stderr.trim().chars().take(2048).collect::<String>(),
        json!({"reason": reason, "status": output.status.code()}),
    ))
}

/// `npx skills update` and what it printed, as it came: the dialog renders it
/// (`src/lib/terminalText.ts`).
pub(super) fn update_skill(home: &Path) -> Result<String, GuiError> {
    skill_output(&run(home, Operation::UpdateSkills)?)
}

/// A failed run names the skill it could not update on stdout and other errors on stderr, so its
/// message has both, uncut: the first characters may be nothing but a spinner.
fn skill_output(output: &Output) -> Result<String, GuiError> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    if output.status.success() {
        return Ok(stdout.into_owned());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(GuiError::new(
        Code::Unknown,
        format!("{stdout}\n{stderr}"),
        json!({"reason": "update_exec_failed", "status": output.status.code()}),
    ))
}

pub(super) struct FixedRunner;

impl SetupExecutor for FixedRunner {
    fn run(&self, home: &Path, operation: Operation<'_>) -> Result<Vec<u8>, GuiError> {
        match operation {
            Operation::CheckDaemonConfig { .. } => {
                // The validator returns a structured JSON error on exit 1.
                let output = run(home, operation)?;
                Ok(output.stdout)
            }
            _ => checked(home, operation),
        }
    }
}

impl AdminCliLinkInstaller for FixedRunner {
    fn run(&self, home: &Path, operation: AdminCliLinkOperation) -> Result<Vec<u8>, GuiError> {
        checked(home, Operation::AdminCliLink(operation))
    }
}

#[cfg(test)]
mod bounded_tests {
    use super::output_within;
    use crate::service::bounded::Slot;
    use std::process::Command;
    use std::time::{Duration, Instant};

    #[test]
    fn a_hanging_probe_returns_within_its_deadline() {
        let began = Instant::now();
        let error = output_within(
            {
                static S: Slot = Slot::new();
                &S
            },
            Command::new("/bin/sleep").arg("30"),
            Duration::from_millis(300),
        )
        .unwrap_err();
        assert_eq!(error.reason(), Some("update_exec_timeout"));
        assert!(began.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn the_mutation_pattern_names_this_login_and_the_agent_label() {
        let source = super::agent_mutation_pattern(501);
        let pattern = ere_matcher(&source);
        assert!(pattern(
            "/bin/launchctl disable gui/501/com.gwd.git-stratad"
        ));
        assert!(pattern("/bin/launchctl enable gui/501/com.gwd.git-stratad"));
        assert!(pattern(
            "/bin/launchctl bootout gui/501/com.gwd.git-stratad"
        ));
        assert!(pattern(
            "/bin/launchctl bootstrap gui/501 /Users/a/Library/LaunchAgents/com.gwd.git-stratad.plist"
        ));
        // Another login's domain, another label or executable: not ours.
        assert!(!pattern(
            "/bin/launchctl disable gui/502/com.gwd.git-stratad"
        ));
        assert!(!pattern(
            "/bin/launchctl disable gui/5010/com.gwd.git-stratad"
        ));
        assert!(!pattern(
            "/bin/launchctl disable gui/501/com.gwd.git-stratadx"
        ));
        assert!(!pattern(
            "/tmp/launchctl disable gui/501/com.gwd.git-stratad"
        ));
        assert!(!pattern(
            "/bin/launchctl kickstart gui/501/com.gwd.git-stratad"
        ));
    }

    /// Run the pattern through the same ERE engine pgrep uses (`grep -E`).
    fn ere_matcher(pattern: &str) -> impl Fn(&str) -> bool + '_ {
        move |line: &str| {
            use std::io::Write;
            let mut child = Command::new("/usr/bin/grep")
                .args(["-E", "-q", pattern])
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            writeln!(child.stdin.take().unwrap(), "{line}").unwrap();
            child.wait().unwrap().success()
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn no_agent_mutation_runs_during_tests() {
        // Read-only pgrep; nothing disables the agent while tests run.
        assert!(!super::agent_mutation_running());
    }

    #[test]
    fn a_descendant_holding_a_pipe_cannot_outlast_the_deadline() {
        // The direct child exits at once; its background `sleep` keeps
        // stdout open for 3 s (and then exits on its own).
        let began = Instant::now();
        let error = output_within(
            {
                static S: Slot = Slot::new();
                &S
            },
            Command::new("/bin/sh").args(["-c", "/bin/sleep 3 & echo out"]),
            Duration::from_millis(300),
        )
        .unwrap_err();
        assert_eq!(error.reason(), Some("update_exec_timeout"));
        assert!(began.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn a_quick_probe_keeps_its_output() {
        let output = output_within(
            {
                static S: Slot = Slot::new();
                &S
            },
            Command::new("/bin/sh").args(["-c", "echo out; echo err >&2"]),
            Duration::from_secs(10),
        )
        .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"out\n");
        assert_eq!(output.stderr, b"err\n");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updater_programs_and_argv_are_fixed() {
        let bundle = Path::new("/tmp/Test App.app");
        let zip = Path::new("/tmp/previous.zip");
        let staging = Path::new("/tmp/restore");
        let plist = Path::new("/tmp/daemon.plist");
        let program = Path::new("/tmp/legacy/bin/git-stratad");
        let config = Path::new("/tmp/config.toml");
        let daemon = "/Applications/GIT STRATA.app/Contents/MacOS/git-stratad";
        let operations = [
            Operation::ZipBackup { bundle, zip },
            Operation::UnzipBackup { zip, staging },
            Operation::VerifyCodesign { bundle },
            Operation::LintPlist { plist },
            Operation::DaemonVersion,
            Operation::DaemonCdhash,
            Operation::DaemonRequirement,
            Operation::PrintDaemonPlist { program },
            Operation::CheckDaemonConfig { config },
            Operation::UpdateSkills,
            Operation::BrewUninstallFormula,
            Operation::FindAgentMutation { uid: 501 },
            Operation::AdminCliLink(AdminCliLinkOperation::fixture()),
        ];
        for operation in operations {
            let (expected_program, expected_args): (&str, &[&str]) = match &operation {
                Operation::ZipBackup { .. } => (
                    "/usr/bin/ditto",
                    &[
                        "-c",
                        "-k",
                        "--keepParent",
                        "/tmp/Test App.app",
                        "/tmp/previous.zip",
                    ],
                ),
                Operation::UnzipBackup { .. } => (
                    "/usr/bin/ditto",
                    &["-x", "-k", "/tmp/previous.zip", "/tmp/restore"],
                ),
                Operation::VerifyCodesign { .. } => (
                    "/usr/bin/codesign",
                    &["--verify", "--deep", "--strict", "/tmp/Test App.app"],
                ),
                Operation::LintPlist { .. } => ("/usr/bin/plutil", &["-lint", "/tmp/daemon.plist"]),
                Operation::DaemonVersion => (daemon, &["--version"]),
                Operation::DaemonCdhash => ("/usr/bin/codesign", &["-dv", "--verbose=4", daemon]),
                Operation::DaemonRequirement => ("/usr/bin/codesign", &["-d", "-r-", daemon]),
                Operation::PrintDaemonPlist { .. } => {
                    (daemon, &["--print-plist", "/tmp/legacy/bin/git-stratad"])
                }
                Operation::CheckDaemonConfig { .. } => {
                    (daemon, &["--check-config", "/tmp/config.toml"])
                }
                Operation::UpdateSkills => (
                    "/usr/bin/env",
                    &[
                        "NO_COLOR=1",
                        "TERM=dumb",
                        "ACCESSIBLE=1",
                        "/opt/homebrew/bin/npx",
                        "skills",
                        "update",
                        "git-strata",
                        "-g",
                    ],
                ),
                Operation::BrewUninstallFormula => (
                    "/opt/homebrew/bin/brew",
                    &["uninstall", "--formula", "dickwu/tap/git-strata"],
                ),
                Operation::FindAgentMutation { .. } => (
                    "/usr/bin/pgrep",
                    &[
                        "-f",
                        "^/bin/launchctl ((disable|enable|bootout) gui/501/com[.]gwd[.]git-stratad|bootstrap gui/501 /.*/com[.]gwd[.]git-stratad[.]plist)$",
                    ],
                ),
                Operation::AdminCliLink(operation) => {
                    let (_, expected) = operation.argv();
                    let cmd = command(
                        Operation::AdminCliLink(AdminCliLinkOperation::fixture()),
                        Path::new("/Users/test"),
                    );
                    assert_eq!(cmd.get_program(), OsStr::new("/usr/bin/osascript"));
                    assert_eq!(
                        cmd.get_args().collect::<Vec<_>>(),
                        expected.iter().map(OsString::as_os_str).collect::<Vec<_>>()
                    );
                    continue;
                }
            };
            let home = Path::new("/Users/test");
            let actual = command(operation, home);
            assert_eq!(actual.get_program(), OsStr::new(expected_program));
            assert!(Path::new(actual.get_program()).is_absolute());
            assert_eq!(
                actual.get_args().collect::<Vec<_>>(),
                expected_args.iter().map(OsStr::new).collect::<Vec<_>>()
            );
            let actual_env: std::collections::BTreeMap<_, _> = actual.get_envs().collect();
            assert_eq!(
                actual_env,
                environment(home)
                    .into_iter()
                    .map(|(name, value)| (OsStr::new(name), Some(value)))
                    .collect()
            );
        }
    }

    #[test]
    fn a_failed_skill_update_says_why_from_both_streams_uncut() {
        let run = |script: &str| {
            let output = Command::new("/bin/sh").args(["-c", script]).output();
            skill_output(&output.unwrap())
        };
        let spinner = "printf '\\033[1G\\033[J* Cloning%.0s' $(seq 1 300)";
        let error = run(&format!(
            "{spinner}; echo 'Failed to update git-strata'; echo 'Error: offline' >&2; exit 1"
        ))
        .unwrap_err();
        assert_eq!(error.reason(), Some("update_exec_failed"));
        assert_eq!(error.detail["status"], 1);
        assert!(error.message.len() > 2048, "{}", error.message.len());
        let end = "Failed to update git-strata\n\nError: offline\n";
        assert!(error.message.ends_with(end), "{:?}", error.message);

        // What a run that worked says on stderr is npm's.
        let done = run("echo 'Updated git-strata'; echo 'npm notice' >&2");
        assert_eq!(done.unwrap(), "Updated git-strata\n");
    }

    #[test]
    fn updater_environment_and_admin_links_are_fixed() {
        assert_eq!(
            environment(Path::new("/Users/test")),
            [
                ("HOME", OsStr::new("/Users/test")),
                (
                    "PATH",
                    OsStr::new("/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin"),
                ),
            ]
        );
        assert_eq!(
            ADMIN_CLI_LINKS,
            [
                (
                    "/Applications/GIT STRATA.app/Contents/MacOS/git-strata",
                    "/usr/local/bin/git-strata",
                ),
                (
                    "/Applications/GIT STRATA.app/Contents/MacOS/git-stratad",
                    "/usr/local/bin/git-stratad",
                ),
            ]
        );
    }
}
