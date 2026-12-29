//! Best-effort release triggers. Neither the running daemon's version, PATH,
//! argv[0] nor a caller-supplied bundle path can authorize an automatic write.

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use strata_types::Code;

use super::{
    Request, Result, State, VERSION, error, files, has_copy, migration, sync, xdg_state_home,
};

const CONTENTS: &str = "/Applications/GIT STRATA.app/Contents";
const WORKER: &str = "--internal-skill-sync";
// The official tag build supplies the public leaf fingerprint selected for
// signing. There is deliberately no runtime environment override.
const CERT: Option<&str> = option_env!("STRATA_SKILL_RELEASE_CERT");

fn eligible(exe: &Path, name: &str, version: &str, release: bool) -> bool {
    release && version == VERSION && exe == Path::new(CONTENTS).join("MacOS").join(name)
}

const RELEASE: bool = !cfg!(any(test, debug_assertions, feature = "test-seams"))
    && !strata_types::TEST_SEAMS
    && CERT.is_some();

fn installed(name: &str, version: &str) -> Option<PathBuf> {
    if !RELEASE {
        return None;
    }
    // The Homebrew cask and the desktop installer both expose symlinks.
    // Only their resolved destination can establish bundle membership.
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    eligible(&exe, name, version, RELEASE).then_some(exe)
}

/// Match the bundle assembly check, including binary plists. Pin the identity
/// of the checked Info.plist so a bundle exchange invalidates this attempt.
struct Bundle {
    info: PathBuf,
    stamp: (u64, u64, i64, i64),
}

fn stamp(path: &Path) -> Option<(u64, u64, i64, i64)> {
    // Moving the whole app and leaving a link behind changes none of its
    // child inodes. Bundle membership must still hold at publication.
    if path.canonicalize().ok()? != path {
        return None;
    }
    let meta = fs::symlink_metadata(path).ok()?;
    meta.is_file()
        .then(|| (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()))
}

impl Bundle {
    fn verify(info: PathBuf) -> Result<Option<Self>> {
        let failed = || {
            error(
                Code::Unknown,
                "skill_bundle_probe",
                "Cannot verify the installed app version.",
            )
        };
        let bundle = Self {
            stamp: stamp(&info).ok_or_else(failed)?,
            info,
        };
        let out = Command::new("/usr/bin/plutil")
            .args([
                "-extract",
                "CFBundleShortVersionString",
                "raw",
                "-expect",
                "string",
            ])
            .arg(&bundle.info)
            .env_clear()
            .stdin(Stdio::null())
            .output()
            .map_err(|_| failed())?;
        let raw = out.stdout.strip_suffix(b"\n").unwrap_or(&out.stdout);
        let version = std::str::from_utf8(raw).map_err(|_| failed())?;
        if !out.status.success() || strata_types::release_version(version).is_none() {
            return Err(failed());
        }
        if version != VERSION {
            return Ok(None);
        }
        bundle.check()?;
        Ok(Some(bundle))
    }

    fn check(&self) -> Result<()> {
        if stamp(&self.info) == Some(self.stamp) {
            Ok(())
        } else {
            Err(error(
                Code::Busy,
                "skill_bundle_changed",
                "The installed app changed during skill sync.",
            ))
        }
    }
}

fn requirements(exe: &Path, cert: Option<&str>, running: Option<&str>) -> Option<(String, String)> {
    let suffix = match exe.file_name()?.to_str()? {
        "git-strata" => "cli",
        "git-stratad" => "daemon",
        _ => return None,
    };
    let valid = |s: &&str| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit());
    let cert = cert.filter(valid)?;
    let running = running.filter(valid)?;
    let id = "io.github.dickwu.git-strata";
    Some((
        format!(r#"=identifier "{id}" and certificate leaf = H"{cert}""#),
        format!(
            r#"=identifier "{id}.{suffix}" and certificate leaf = H"{cert}" and cdhash H"{running}""#
        ),
    ))
}

// Checking a displayed identifier alone also admits ad hoc signatures.
fn verified(path: &Path, requirement: &str) -> bool {
    Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict", "-R", requirement])
        .arg(path)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// A replaced executable may still have the same path and version. Compare
/// the packaged image to this process, then pin both files for the refresh.
fn release_guard(exe: &Path) -> Result<Option<impl Fn() -> Result<()> + '_>> {
    let Some(bundle) = Bundle::verify(Path::new(CONTENTS).join("Info.plist"))? else {
        return Ok(None);
    };
    let failed = || {
        error(
            Code::Unknown,
            "skill_bundle_probe",
            "Cannot verify the installed release executable.",
        )
    };
    let (app_req, exe_req) =
        requirements(exe, CERT, crate::cdhash::process_cdhash()).ok_or_else(failed)?;
    let app = Path::new(CONTENTS).parent().expect("fixed app path");
    let desktop = app.join("Contents/MacOS/git-strata-desktop");
    let identity = stamp(exe).ok_or_else(failed)?;
    let app_identity = stamp(&desktop).ok_or_else(failed)?;
    if !verified(app, &app_req) || !verified(exe, &exe_req) {
        return Err(failed());
    }
    let check = move || {
        if stamp(exe) != Some(identity) || stamp(&desktop) != Some(app_identity) {
            return Err(error(
                Code::Busy,
                "skill_bundle_changed",
                "The release executable changed during skill sync.",
            ));
        }
        bundle.check()
    };
    check()?;
    Ok(Some(check))
}

fn automatic(exe: &Path, home: &Path, request: Request<'_>) -> Result<()> {
    let Some(guard) = release_guard(exe)? else {
        return Ok(());
    };
    sync(home, xdg_state_home().as_deref(), request, &guard).map(drop)
}

/// Diagnose failures that can occur before the writer is allowed to save
/// last_error. This probe never opens a lock for writing or takes a lock.
pub(super) fn blocked_reason(home: &Path) -> Option<&'static str> {
    if migration::Lock::locate(home, xdg_state_home().as_deref()).is_err() {
        return Some("skill_xdg");
    }
    if !files::can_write_state(home) {
        return Some("skill_writer");
    }
    let writer = files::path(files::WRITER);
    match files::attrs(home, &writer) {
        Ok(None) => {}
        Ok(Some(a))
            if a.kind == strata_apfs::FileKind::File
                && strata_apfs::open_rooted_file(home, &writer).is_ok() => {}
        _ => return Some("skill_writer"),
    }
    if let Some(exe) = installed("git-strata", VERSION)
        && !matches!(release_guard(&exe), Ok(Some(_)))
    {
        return Some("skill_bundle_probe");
    }
    None
}

/// Called only once the production worker has a usable listener.
pub fn daemon(home: PathBuf) {
    use std::io::Write;
    if !RELEASE {
        return;
    }
    if std::thread::Builder::new()
        .name("skill-sync".into())
        .spawn(move || {
            if let Some(exe) = installed("git-stratad", VERSION)
                && let Err(e) = automatic(&exe, &home, Request::Daemon)
            {
                let _ = writeln!(
                    std::io::stderr(),
                    "git-stratad: skill sync failed ({}). Run git-strata skill status.",
                    e.code
                );
            }
        })
        .is_err()
    {
        let _ = writeln!(
            std::io::stderr(),
            "git-stratad: could not start background skill sync"
        );
    }
}

fn log_failure() {
    // SAFETY: constant NUL-terminated format with no conversions. Never log
    // lock JSON, local skill contents, paths or environment values.
    unsafe {
        libc::syslog(
            libc::LOG_USER | libc::LOG_WARNING,
            c"git-strata: automatic skill sync failed. Run git-strata skill status.".as_ptr(),
        );
    }
}

fn needed(home: &Path, xdg: Option<&Path>) -> Result<bool> {
    let (state, _) = State::load(home)?;
    // A malformed XDG location must reach the guarded writer so it can
    // record a failed refresh for doctor.
    Ok(state.auto_update
        && !migration::Lock::locate(home, xdg).is_ok_and(|lock| state.cli_done(&lock))
        && has_copy(home)?)
}

/// A thread would die at CLI exit, possibly in the middle of a swap. Give a
/// short-lived copy of the same CLI its own stdio and process group instead.
/// Publishing and daemon control must not wait for a home or agent mount.
/// In those cases the child also owns the entire read-only preflight.
pub fn cli(home: &Path, version: &str, defer_probe: bool) {
    let Some(exe) = installed("git-strata", version) else {
        return;
    };
    let xdg = xdg_state_home();
    if !defer_probe {
        match needed(home, xdg.as_deref()) {
            Ok(false) => return,
            Err(_) => return log_failure(),
            Ok(true) => {}
        }
    }
    // The kernel query needs no disk or home lookup. The worker checks both
    // the running image and its on-disk signature before allowing any write.
    let Some(parent_hash) = crate::cdhash::kernel_cdhash() else {
        return log_failure();
    };
    let mut cmd = Command::new(exe);
    cmd.args([WORKER, version, &parent_hash])
        .env_clear()
        .env("HOME", home)
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    if let Some(dir) = xdg {
        cmd.env("XDG_STATE_HOME", dir);
    }
    if cmd.spawn().is_err() {
        log_failure();
    }
}

/// Private re-entry, never a shortcut to an explicit update. Both parent and
/// child must be the same bundled release, also matching the app on disk.
pub fn cli_worker(argv: &[OsString], version: &str) -> bool {
    let [_, flag, parent, parent_hash] = argv else {
        return false;
    };
    if flag != WORKER || parent != version {
        return false;
    }
    let Some(exe) = installed("git-strata", version) else {
        return false;
    };
    if crate::cdhash::process_cdhash().is_none_or(|hash| parent_hash != hash) {
        log_failure();
        return true;
    }
    if let Some(home) = std::env::var_os("HOME") {
        let home = Path::new(&home);
        let run = || {
            if needed(home, xdg_state_home().as_deref())? {
                automatic(&exe, home, Request::Cli)?;
            }
            Ok::<_, strata_types::StrataError>(())
        };
        if run().is_err() {
            log_failure();
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const PIN: &str = "1111111111111111111111111111111111111111";
    const HASH: &str = "2222222222222222222222222222222222222222";

    #[test]
    fn only_the_running_packaged_image_can_authorize_a_refresh() {
        for (name, suffix) in [("git-strata", "cli"), ("git-stratad", "daemon")] {
            let exe = Path::new(name);
            let (app, binary) = requirements(exe, Some(PIN), Some(HASH)).unwrap();
            assert_eq!(
                app,
                format!(
                    r#"=identifier "io.github.dickwu.git-strata" and certificate leaf = H"{PIN}""#
                )
            );
            assert_eq!(
                binary,
                format!(
                    r#"=identifier "io.github.dickwu.git-strata.{suffix}" and certificate leaf = H"{PIN}" and cdhash H"{HASH}""#
                )
            );
            for invalid in [
                None,
                Some(""),
                Some("-"),
                Some("abcd"),
                Some("x".repeat(40).as_str()),
            ] {
                assert!(requirements(exe, invalid, Some(HASH)).is_none());
                assert!(requirements(exe, Some(PIN), invalid).is_none());
            }
            for req in [app, binary] {
                assert!(
                    Command::new("/usr/bin/csreq")
                        .args(["-r", &req, "-t"])
                        .output()
                        .unwrap()
                        .status
                        .success()
                );
            }
        }
        assert!(requirements(Path::new("git-stratad-test"), Some(PIN), Some(HASH)).is_none());
    }

    #[test]
    fn an_ad_hoc_signature_with_the_packaged_identifier_is_insufficient() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let exe = t.path().join("git-strata");
        // Only sign a disposable fixture. Never execute it or inspect the installed app.
        // Like the release inputs, the Cargo test executable has one architecture.
        fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
        let codesign = |args: &[&str]| {
            Command::new("/usr/bin/codesign")
                .args(args)
                .arg(&exe)
                .env_clear()
                .env("HOME", t.path())
                .output()
                .unwrap()
        };
        let id = "io.github.dickwu.git-strata.cli";
        assert!(
            codesign(&["--force", "--sign", "-", "--identifier", id])
                .status
                .success()
        );
        let display = codesign(&["-dv", "--verbose=4"]);
        let hash =
            strata_types::cdhash::parse_cdhash(&String::from_utf8_lossy(&display.stderr)).unwrap();
        let (_, req) = requirements(&exe, Some(PIN), Some(&hash)).unwrap();
        assert!(verified(
            &exe,
            &format!(r#"=identifier "{id}" and cdhash H"{hash}""#)
        ));
        assert!(!verified(&exe, &req));
    }

    #[test]
    fn invalid_xdg_reaches_the_guarded_failure_recorder() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path();
        let dir = home.join(".agents/skills/git-strata");
        fs::create_dir_all(&dir).unwrap();
        let xdg = Some(Path::new("relative"));
        assert!(needed(home, xdg).unwrap());
        assert_eq!(
            sync(home, xdg, Request::Cli, &|| Ok(())).unwrap_err().code,
            Code::InvalidInput
        );
        assert_eq!(
            State::load(home).unwrap().0.last_error,
            Some(Code::InvalidInput)
        );
        assert_eq!(dir.read_dir().unwrap().count(), 0);
    }

    #[test]
    fn only_a_matching_installed_release_qualifies() {
        for name in ["git-strata", "git-stratad"] {
            let exe = Path::new(CONTENTS).join("MacOS").join(name);
            assert!(eligible(&exe, name, VERSION, true));
            assert!(!eligible(&exe, name, VERSION, false));
            assert!(!eligible(&exe, name, "0.0.0", true));
            assert!(!eligible(
                &Path::new("/tmp").join(name),
                name,
                VERSION,
                true
            ));
            assert!(installed(name, VERSION).is_none());
        }
        let home = tempfile::tempdir().unwrap();
        cli(home.path(), VERSION, false);
        cli(home.path(), VERSION, true);
        daemon(home.path().to_owned());
        assert!(home.path().read_dir().unwrap().next().is_none());
    }

    #[test]
    fn a_link_to_the_moved_bundle_cannot_reuse_its_file_identity() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().canonicalize().unwrap();
        let app = home.join("app");
        let moved = home.join("moved");
        fs::create_dir(&app).unwrap();
        let exe = app.join("git-strata");
        fs::write(&exe, "fixture").unwrap();
        let original = stamp(&exe).unwrap();
        fs::rename(&app, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &app).unwrap();
        assert_eq!(stamp(&moved.join("git-strata")), Some(original));
        assert_eq!(stamp(&exe), None);
    }

    #[test]
    fn a_mismatched_or_replaced_plist_cannot_authorize_publication() {
        let home = tempfile::tempdir().unwrap();
        let info = home.path().canonicalize().unwrap().join("Info.plist");
        let write = |version| {
            fs::write(&info, format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>CFBundleShortVersionString</key><string>{version}</string></dict></plist>"#
        )).unwrap()
        };
        assert!(Bundle::verify(info.clone()).is_err());
        write("malformed");
        assert!(Bundle::verify(info.clone()).is_err());
        write("0.0.0");
        assert!(Bundle::verify(info.clone()).unwrap().is_none());
        write(VERSION);
        let bundle = Bundle::verify(info.clone()).unwrap().unwrap();
        fs::rename(&info, home.path().join("old")).unwrap();
        write("0.0.0");
        assert!(bundle.check().is_err());
    }
}
