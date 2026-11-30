//! One-time LaunchAgent migration for launchd socket activation (feature
//! `daemon.socket_activation`). The bundled daemon's `--print-plist` now has a
//! `Sockets` entry, which an existing install's plist lacks. launchd reads a
//! plist only at `bootstrap`, so the entry can only be added while the job is
//! unloaded: the cold update path (fence → bootout → swap → bootstrap) does it
//! right before `bootstrap`; the no-bootout swap never touches the plist, so a
//! plist that still needs it has to take the cold path once.
//!
//! The plist is rewritten only if it is exactly the bundled template minus the
//! `Sockets` entry. Any other difference (a custom `EnvironmentVariables`, a
//! different program, ...) is the user's: it is left alone and the daemon keeps
//! binding its own socket, as before.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use strata_types::Code;

use super::move_daemon::Plist;
use crate::error::GuiError;

const SOCKETS: &str = "Sockets";

#[derive(Debug, PartialEq, Eq)]
pub enum Migration {
    /// Nothing to add: the template has no socket entry, or the plist has it.
    Current,
    /// The plist is the template without `Sockets`: replace it with the template.
    Upgrade,
    /// The plist differs in other ways. Leave it; the daemon self-binds.
    Custom,
}

pub fn plan(existing: &Plist, template: &Plist) -> Migration {
    let Some(sockets) = template.get(SOCKETS) else {
        return Migration::Current;
    };
    if existing.get(SOCKETS) == Some(sockets) && same_but_sockets(existing, template) {
        return Migration::Current;
    }
    if !existing.contains_key(SOCKETS) && same_but_sockets(existing, template) {
        return Migration::Upgrade;
    }
    Migration::Custom
}

/// Whether the no-bootout swap may keep the job loaded: only a plist that does
/// not need the migration. `Custom` keeps working through the self-bind.
pub fn allows_hot_swap(plan: &Migration) -> bool {
    !matches!(plan, Migration::Upgrade)
}

fn same_but_sockets(a: &Plist, b: &Plist) -> bool {
    let keys = |p: &Plist| p.iter().filter(|(k, _)| *k != SOCKETS).count();
    keys(a) == keys(b)
        && a.iter()
            .filter(|(k, _)| *k != SOCKETS)
            .all(|(k, v)| b.get(k) == Some(v))
}

/// Replace `path` with `rendered` (0644, same directory, fsync, rename). A
/// crash leaves the old plist or the new one, never a partial file.
pub fn write_atomic(path: &Path, rendered: &[u8]) -> Result<(), GuiError> {
    let fail = |e: std::io::Error| {
        GuiError::new(
            Code::Unknown,
            format!("{}: {e}", path.display()),
            serde_json::json!({"reason": "plist_migrate_file"}),
        )
    };
    let dir = path
        .parent()
        .ok_or_else(|| GuiError::internal("plist path has no parent"))?;
    let tmp = dir.join(format!(".git-strata-plist-{}.tmp", std::process::id()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o644)
            .open(&tmp)?;
        file.write_all(rendered)?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(&tmp);
        return Err(fail(e));
    }
    Ok(())
}

/// The cold-path step: classify, and write the template on `Upgrade`. The
/// caller has verified the job is unloaded. `Ok(true)` when the file changed.
pub fn refresh(
    path: &Path,
    existing: &Plist,
    template: &Plist,
    rendered: &[u8],
) -> Result<bool, GuiError> {
    match plan(existing, template) {
        Migration::Upgrade => {
            write_atomic(path, rendered)?;
            Ok(true)
        }
        Migration::Current | Migration::Custom => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::move_daemon::PlistValue as V;

    fn base() -> Plist {
        Plist::from([
            ("Label".into(), V::String("com.gwd.git-stratad".into())),
            (
                "ProgramArguments".into(),
                V::Array(vec![V::String(
                    "/Applications/GIT STRATA.app/Contents/MacOS/git-stratad".into(),
                )]),
            ),
            ("RunAtLoad".into(), V::Bool(true)),
        ])
    }

    fn with_sockets(mut p: Plist) -> Plist {
        p.insert(
            SOCKETS.into(),
            V::Dictionary(Plist::from([(
                "Listener".into(),
                V::Dictionary(Plist::from([(
                    "SockPathName".into(),
                    V::String(
                        "/Users/a b/Library/Application Support/git-strata/daemon.sock".into(),
                    ),
                )])),
            )])),
        );
        p
    }

    #[test]
    fn a_plist_that_is_the_template_without_sockets_is_upgraded() {
        assert_eq!(plan(&base(), &with_sockets(base())), Migration::Upgrade);
        assert!(!allows_hot_swap(&Migration::Upgrade));
    }

    #[test]
    fn an_up_to_date_plist_or_a_template_without_sockets_needs_nothing() {
        let t = with_sockets(base());
        assert_eq!(plan(&t, &t), Migration::Current);
        assert_eq!(plan(&base(), &base()), Migration::Current);
        assert!(allows_hot_swap(&Migration::Current));
    }

    #[test]
    fn a_customized_or_different_plist_is_left_alone() {
        let t = with_sockets(base());
        let mut custom = base();
        custom.insert("EnvironmentVariables".into(), V::Dictionary(Plist::new()));
        assert_eq!(plan(&custom, &t), Migration::Custom);
        // A different socket entry is the user's too.
        let mut other = with_sockets(base());
        other.insert(SOCKETS.into(), V::Dictionary(Plist::new()));
        assert_eq!(plan(&other, &t), Migration::Custom);
        // A different program (a brew install) is not rewritten here.
        let mut brew = base();
        brew.insert(
            "ProgramArguments".into(),
            V::Array(vec![V::String("/opt/homebrew/bin/git-stratad".into())]),
        );
        assert_eq!(plan(&brew, &t), Migration::Custom);
        assert!(allows_hot_swap(&Migration::Custom));
    }

    #[test]
    fn refresh_writes_only_on_upgrade_and_atomically() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("Library/LaunchAgents");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("com.gwd.git-stratad.plist");
        fs::write(&path, b"old").unwrap();
        let t = with_sockets(base());
        // Custom: untouched.
        let mut custom = base();
        custom.insert("Extra".into(), V::Bool(true));
        assert!(!refresh(&path, &custom, &t, b"new").unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"old");
        // Upgrade: replaced, 0644, no temp file left.
        assert!(refresh(&path, &base(), &t, b"new").unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"new");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        // Current afterwards: a second pass changes nothing.
        assert!(!refresh(&path, &t, &t, b"newer").unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"new");
    }

    #[test]
    fn a_failed_write_leaves_the_old_plist_and_no_temp_file() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("missing-dir/com.gwd.git-stratad.plist");
        let e = write_atomic(&path, b"x").unwrap_err();
        assert_eq!(e.reason(), Some("plist_migrate_file"));
        assert!(!path.exists());
    }
}
