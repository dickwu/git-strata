//! Open at login (gui.md §5.8): a user LaunchAgent that starts the installed
//! app hidden in the menu bar. The mechanism is a plist, not Apple's
//! main-app login item API, because the app is signed with a local
//! self-signed certificate and has no Apple Developer ID; that API is
//! unreliable without one. The agent has no `KeepAlive`, is never loaded
//! into the current session (that would launch a second instance now) and
//! is never unloaded (that would quit an app that launchd started).

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::json;
use strata_types::Code;

use crate::error::GuiError;
use crate::service::launchctl::{self, Verb};

/// Distinct from `com.gwd.git-stratad` and from the bundled SMAppService
/// probe plist `io.github.dickwu.git-strata.daemon`.
pub const LOGIN_LABEL: &str = "io.github.dickwu.git-strata.login";

/// Program argument that marks a login launch, so the window stays hidden.
pub const LOGIN_ARG: &str = "--launched-at-login";

const PLIST_NAME: &str = "io.github.dickwu.git-strata.login.plist";
const DEADLINE: Duration = Duration::from_secs(15);

/// Launchd disabled-override probe for this login item only.
pub trait LaunchdOverride: Send + Sync {
    fn is_disabled(&self) -> Result<bool, GuiError>;
    fn enable(&self) -> Result<(), GuiError>;
}

/// Tests and builds that should not talk to launchd.
pub struct NoLaunchd;

impl LaunchdOverride for NoLaunchd {
    fn is_disabled(&self) -> Result<bool, GuiError> {
        Ok(false)
    }
    fn enable(&self) -> Result<(), GuiError> {
        Ok(())
    }
}

/// `/bin/launchctl` for `print-disabled` and `enable` of [`LOGIN_LABEL`] only.
pub struct RealLaunchd;

impl LaunchdOverride for RealLaunchd {
    fn is_disabled(&self) -> Result<bool, GuiError> {
        let outcome = run(Verb::PrintDisabled)?;
        if !outcome.success {
            return Err(launchctl_err(
                Verb::PrintDisabled,
                outcome.status,
                &outcome.diagnostic(),
            ));
        }
        launchctl::disabled_in_domain(&outcome.out, LOGIN_LABEL).ok_or_else(|| {
            launchctl_err(
                Verb::PrintDisabled,
                outcome.status,
                "unexpected or incomplete disabled services table",
            )
        })
    }

    fn enable(&self) -> Result<(), GuiError> {
        let outcome = run(Verb::Enable)?;
        if outcome.success {
            Ok(())
        } else {
            Err(launchctl_err(
                Verb::Enable,
                outcome.status,
                &outcome.diagnostic(),
            ))
        }
    }
}

struct Outcome {
    status: Option<i32>,
    success: bool,
    stderr: String,
    out: String,
}

impl Outcome {
    fn diagnostic(&self) -> String {
        let text = if self.stderr.trim().is_empty() {
            &self.out
        } else {
            &self.stderr
        };
        text[..text.floor_char_boundary(text.len().min(8 * 1024))].to_string()
    }
}

fn run(verb: Verb) -> Result<Outcome, GuiError> {
    if !matches!(verb, Verb::PrintDisabled | Verb::Enable) {
        return Err(GuiError::new(
            Code::Unknown,
            "internal error: login-item launchctl verb is not print-disabled or enable",
            json!({ "reason": "gui_internal" }),
        ));
    }
    let args = launchctl::argv(verb, LOGIN_LABEL, None);
    let mut child = Command::new(launchctl::LAUNCHCTL)
        .args(&args)
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            launchctl_err(
                verb,
                None,
                &format!("cannot run {}: {e}", launchctl::LAUNCHCTL),
            )
        })?;
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let out = thread::spawn(move || {
        let mut stdout = stdout;
        let mut buf = Vec::new();
        Read::read_to_end(&mut stdout, &mut buf).map(|_| buf)
    });
    let err = thread::spawn(move || {
        let mut stderr = stderr;
        let mut buf = Vec::new();
        Read::read_to_end(&mut stderr, &mut buf).map(|_| buf)
    });
    let start = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait().ok().flatten() {
            break st;
        }
        if start.elapsed() >= DEADLINE {
            thread::spawn(move || {
                let _ = child.wait();
            });
            return Err(launchctl_err(
                verb,
                None,
                &format!("no answer within {} s", DEADLINE.as_secs()),
            ));
        }
        thread::sleep(Duration::from_millis(20));
    };
    let join = |h: thread::JoinHandle<std::io::Result<Vec<u8>>>| {
        h.join().ok().and_then(Result::ok).unwrap_or_default()
    };
    let out = String::from_utf8_lossy(&join(out)).into_owned();
    let stderr = String::from_utf8_lossy(&join(err)).into_owned();
    Ok(Outcome {
        status: status.code(),
        success: status.success(),
        stderr,
        out,
    })
}

fn launchctl_err(verb: Verb, status: Option<i32>, text: &str) -> GuiError {
    GuiError::launchctl_failed(verb.as_str(), status, text)
}

/// The installed app's Open-at-login LaunchAgent, behind a temp directory
/// in tests. Never points at `com.gwd.git-stratad`.
pub struct Autostart {
    agents_dir: PathBuf,
    program: PathBuf,
    launchd: Box<dyn LaunchdOverride>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LoginItemStatus {
    pub enabled: bool,
}

impl Autostart {
    pub fn new(
        agents_dir: PathBuf,
        program: PathBuf,
        launchd: Box<dyn LaunchdOverride>,
    ) -> Autostart {
        Autostart {
            agents_dir,
            program,
            launchd,
        }
    }

    /// Login user's `~/Library/LaunchAgents` and this process's executable.
    /// Does not read or write anything until [`Self::status`] or [`Self::set`].
    pub fn live() -> Autostart {
        let agents_dir = crate::service::scope::login_home()
            .unwrap_or_else(|| PathBuf::from("/"))
            .join("Library")
            .join("LaunchAgents");
        let program = std::env::current_exe().unwrap_or_default();
        Autostart::new(agents_dir, program, Box::new(RealLaunchd))
    }

    pub fn plist_path(&self) -> PathBuf {
        self.agents_dir.join(PLIST_NAME)
    }

    fn require_home(&self) -> Result<(), GuiError> {
        if self.agents_dir == Path::new("/Library/LaunchAgents")
            && crate::service::scope::login_home().is_none()
        {
            return Err(GuiError::new(
                Code::InvalidInput,
                "the login home could not be resolved, so Open at login cannot be changed",
                json!({ "reason": "no_login_home" }),
            ));
        }
        Ok(())
    }

    pub fn status(&self) -> Result<LoginItemStatus, GuiError> {
        self.require_home()?;
        let enabled = self.plist_is_ours()? && !self.launchd_disabled();
        Ok(LoginItemStatus { enabled })
    }

    pub fn set(&self, enabled: bool) -> Result<LoginItemStatus, GuiError> {
        self.require_home()?;
        if enabled {
            self.enable()?;
        } else {
            self.disable()?;
        }
        self.status()
    }

    fn launchd_disabled(&self) -> bool {
        self.launchd.is_disabled().unwrap_or(false)
    }

    fn plist_is_ours(&self) -> Result<bool, GuiError> {
        let path = self.plist_path();
        match fs::read_to_string(&path) {
            Ok(body) => Ok(is_ours(&body)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(io_err("read", &path, e)),
        }
    }

    fn enable(&self) -> Result<(), GuiError> {
        let program = app_executable(&self.program)?;
        if self.plist_path().exists() && !self.plist_is_ours()? {
            return Err(GuiError::new(
                Code::InvalidInput,
                format!(
                    "a different file already exists at {}, so Open at login was not changed",
                    self.plist_path().display()
                ),
                json!({
                    "reason": "foreign_login_plist",
                    "path": self.plist_path().to_string_lossy(),
                }),
            ));
        }
        write_atomic(&self.plist_path(), &plist_body(program))?;
        self.launchd.enable()
    }

    fn disable(&self) -> Result<(), GuiError> {
        let path = self.plist_path();
        match fs::read_to_string(&path) {
            Ok(body) if is_ours(&body) => {
                fs::remove_file(&path).map_err(|e| io_err("remove", &path, e))
            }
            Ok(_) => Err(GuiError::new(
                Code::InvalidInput,
                format!(
                    "a different file exists at {}, so Open at login was not changed",
                    path.display()
                ),
                json!({
                    "reason": "foreign_login_plist",
                    "path": path.to_string_lossy(),
                }),
            )),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io_err("read", &path, e)),
        }
    }
}

/// True when the process was started by our login LaunchAgent.
pub fn launched_at_login<S: AsRef<str>>(args: &[S]) -> bool {
    args.iter().any(|a| a.as_ref() == LOGIN_ARG)
}

/// `exe` must be `<Name>.app/Contents/MacOS/<bin>`. Dev and test binaries
/// are refused so a debug build cannot install a login item.
pub fn app_executable(exe: &Path) -> Result<&Path, GuiError> {
    let abs = if exe.is_absolute() {
        exe
    } else {
        return Err(not_bundled(exe));
    };
    let macos = abs.parent().ok_or_else(|| not_bundled(abs))?;
    let contents = macos.parent().ok_or_else(|| not_bundled(abs))?;
    let app = contents.parent().ok_or_else(|| not_bundled(abs))?;
    if macos.file_name() == Some(std::ffi::OsStr::new("MacOS"))
        && contents.file_name() == Some(std::ffi::OsStr::new("Contents"))
        && app.extension() == Some(std::ffi::OsStr::new("app"))
    {
        Ok(abs)
    } else {
        Err(not_bundled(abs))
    }
}

pub fn plist_body(program: &Path) -> String {
    let program = xml_escape(&program.to_string_lossy());
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n\
<dict>\n\
  <key>Label</key>\n\
  <string>{LOGIN_LABEL}</string>\n\
  <key>ProgramArguments</key>\n\
  <array>\n\
    <string>{program}</string>\n\
    <string>{LOGIN_ARG}</string>\n\
  </array>\n\
  <key>RunAtLoad</key>\n\
  <true/>\n\
  <key>LimitLoadToSessionType</key>\n\
  <string>Aqua</string>\n\
</dict>\n\
</plist>\n"
    )
}

pub fn is_ours(body: &str) -> bool {
    let compact = body.split_whitespace().collect::<String>();
    compact.contains(&format!("<key>Label</key><string>{LOGIN_LABEL}</string>"))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn not_bundled(exe: &Path) -> GuiError {
    GuiError::new(
        Code::InvalidInput,
        "Open at login is available when you run the installed GIT STRATA.app",
        json!({
            "reason": "not_app_bundle",
            "program": exe.to_string_lossy(),
        }),
    )
}

fn io_err(step: &str, path: &Path, err: std::io::Error) -> GuiError {
    GuiError::new(
        Code::Unknown,
        format!("could not {step} {}: {err}", path.display()),
        json!({
            "reason": "login_plist_io",
            "step": step,
            "path": path.to_string_lossy(),
        }),
    )
}

fn write_atomic(path: &Path, body: &str) -> Result<(), GuiError> {
    let dir = path.parent().ok_or_else(|| {
        GuiError::new(
            Code::InvalidInput,
            format!("invalid login-item path {}", path.display()),
            json!({ "reason": "login_plist_io", "step": "write" }),
        )
    })?;
    fs::create_dir_all(dir).map_err(|e| io_err("create", dir, e))?;
    let tmp = dir.join(format!(
        ".{}.{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let write = (|| -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o644)
            .open(&tmp)?;
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write {
        let _ = fs::remove_file(&tmp);
        return Err(io_err("write", &tmp, e));
    }
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        io_err("replace", path, e)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct FakeLaunchd {
        disabled: Mutex<bool>,
        enable_fail: bool,
    }

    impl FakeLaunchd {
        fn new(disabled: bool) -> Self {
            Self {
                disabled: Mutex::new(disabled),
                enable_fail: false,
            }
        }
    }

    impl LaunchdOverride for FakeLaunchd {
        fn is_disabled(&self) -> Result<bool, GuiError> {
            Ok(*self.disabled.lock().unwrap())
        }
        fn enable(&self) -> Result<(), GuiError> {
            if self.enable_fail {
                return Err(GuiError::launchctl_failed("enable", Some(1), "refused"));
            }
            *self.disabled.lock().unwrap() = false;
            Ok(())
        }
    }

    fn bundled(root: &Path) -> PathBuf {
        let exe = root
            .join("GIT STRATA.app")
            .join("Contents")
            .join("MacOS")
            .join("git-strata-desktop");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, b"fake").unwrap();
        exe
    }

    fn agent(root: &Path, launchd: Box<dyn LaunchdOverride>) -> Autostart {
        Autostart::new(root.join("Library/LaunchAgents"), bundled(root), launchd)
    }

    #[test]
    fn launched_at_login_is_the_exact_argument() {
        assert!(!launched_at_login(&[
            "/Applications/GIT STRATA.app/Contents/MacOS/git-strata-desktop"
        ]));
        assert!(launched_at_login(&[
            "/Applications/GIT STRATA.app/Contents/MacOS/git-strata-desktop",
            LOGIN_ARG,
        ]));
        assert!(!launched_at_login(&["--launched-at-login-no"]));
        assert!(!launched_at_login(&[format!("path/{LOGIN_ARG}")]));
    }

    #[test]
    fn app_executable_requires_a_bundle() {
        let err = app_executable(Path::new("/tmp/git-strata-desktop")).unwrap_err();
        assert_eq!(err.reason(), Some("not_app_bundle"));
        let ok = Path::new("/Applications/GIT STRATA.app/Contents/MacOS/git-strata-desktop");
        assert_eq!(app_executable(ok).unwrap(), ok);
        assert!(
            app_executable(Path::new(
                "GIT STRATA.app/Contents/MacOS/git-strata-desktop"
            ))
            .is_err()
        );
    }

    #[test]
    fn default_is_off_and_set_round_trips_the_plist() {
        let root = tempfile::tempdir().unwrap();
        let item = agent(root.path(), Box::new(NoLaunchd));
        assert!(!item.status().unwrap().enabled);
        assert!(!item.plist_path().exists());
        assert!(item.set(true).unwrap().enabled);
        let body = fs::read_to_string(item.plist_path()).unwrap();
        assert!(is_ours(&body));
        assert!(body.contains(LOGIN_LABEL));
        assert!(body.contains(LOGIN_ARG));
        assert!(body.contains("RunAtLoad"));
        assert!(body.contains("Aqua"));
        assert!(!body.contains("KeepAlive"));
        assert!(!body.contains("com.gwd.git-stratad"));
        assert!(body.contains(&bundled(root.path()).to_string_lossy().replace('&', "&amp;")));
        assert!(!item.set(false).unwrap().enabled);
        assert!(!item.plist_path().exists());
        assert!(!item.set(false).unwrap().enabled);
    }

    #[test]
    fn enabling_clears_a_system_settings_disabled_override() {
        let root = tempfile::tempdir().unwrap();
        let item = agent(root.path(), Box::new(FakeLaunchd::new(true)));
        assert!(item.set(true).unwrap().enabled);
        assert!(!item.launchd_disabled());
    }

    #[test]
    fn a_failed_enable_leaves_the_plist_and_surfaces_the_error() {
        let root = tempfile::tempdir().unwrap();
        let mut fake = FakeLaunchd::new(true);
        fake.enable_fail = true;
        let item = agent(root.path(), Box::new(fake));
        let err = item.set(true).unwrap_err();
        assert_eq!(err.reason(), Some("launchctl_failed"));
        assert!(item.plist_path().exists());
    }

    #[test]
    fn disabled_override_without_enable_keeps_the_toggle_off() {
        let root = tempfile::tempdir().unwrap();
        let item = agent(root.path(), Box::new(NoLaunchd));
        item.set(true).unwrap();
        let item = agent(root.path(), Box::new(FakeLaunchd::new(true)));
        assert!(!item.status().unwrap().enabled);
        assert!(item.plist_path().exists());
    }

    #[test]
    fn enable_refuses_a_debug_binary() {
        let root = tempfile::tempdir().unwrap();
        let item = Autostart::new(
            root.path().join("Library/LaunchAgents"),
            root.path().join("target/debug/git-strata-desktop"),
            Box::new(NoLaunchd),
        );
        let err = item.set(true).unwrap_err();
        assert_eq!(err.reason(), Some("not_app_bundle"));
        assert!(!item.plist_path().exists());
    }

    #[test]
    fn enable_refuses_a_foreign_file_at_the_plist_path() {
        let root = tempfile::tempdir().unwrap();
        let item = agent(root.path(), Box::new(NoLaunchd));
        fs::create_dir_all(item.plist_path().parent().unwrap()).unwrap();
        fs::write(
            item.plist_path(),
            "<plist><key>Label</key><string>other</string></plist>",
        )
        .unwrap();
        let err = item.set(true).unwrap_err();
        assert_eq!(err.reason(), Some("foreign_login_plist"));
        let err = item.set(false).unwrap_err();
        assert_eq!(err.reason(), Some("foreign_login_plist"));
        assert!(item.plist_path().exists());
    }

    #[test]
    fn plist_escapes_xml_in_the_program_path() {
        let path = Path::new("/tmp/GIT & STRATA.app/Contents/MacOS/git-strata-desktop");
        let body = plist_body(path);
        assert!(body.contains("/tmp/GIT &amp; STRATA.app/Contents/MacOS/git-strata-desktop"));
        assert!(!body.contains("/tmp/GIT & STRATA.app"));
    }

    #[test]
    fn login_launchctl_argv_never_targets_the_daemon_agent() {
        let print = launchctl::argv(Verb::PrintDisabled, LOGIN_LABEL, None);
        assert_eq!(print[0], "print-disabled");
        assert!(print[1].starts_with("gui/"));
        assert!(!print.iter().any(|a| a.contains("com.gwd.git-stratad")));
        let enable = launchctl::argv(Verb::Enable, LOGIN_LABEL, None);
        assert_eq!(enable[0], "enable");
        assert!(enable[1].ends_with(&format!("/{LOGIN_LABEL}")));
        assert!(!enable.iter().any(|a| a.contains("com.gwd.git-stratad")));
    }

    #[test]
    fn source_never_unloads_the_login_item() {
        let src = include_str!("autostart.rs");
        for banned in [
            ["Verb::", "Disable"].concat(),
            ["Verb::", "Bootout"].concat(),
            ["Verb::", "Bootstrap"].concat(),
            ["Verb::", "Kickstart"].concat(),
        ] {
            assert!(
                !src.contains(&banned),
                "autostart.rs must not contain {banned}"
            );
        }
        assert!(src.contains("Verb::PrintDisabled"));
        assert!(src.contains("Verb::Enable"));
        assert!(src.contains("LOGIN_LABEL"));
    }
}
