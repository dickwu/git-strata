//! Read-only checks in the staging layout (publish.md §5.5, D3).

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::json;
use strata_types::stage::Stage;
use strata_types::{Code, RepoConfig, RepoPath, StrataError, redact};

use crate::Result;
use crate::push::err_json;
use crate::stage::remove_layout;

pub use strata_types::redact::CHECK_OUTPUT_TAIL;

/// The number of checks that ran (§3). 0 when none are configured (D3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChecksRan {
    pub ran: u32,
}

/// Split one configured command line by config.md §2.4 (the splitter
/// `validate_commands` uses, reached through `install_argv`).
pub(crate) fn argv_of(cfg: &RepoConfig, line: &str) -> Result<Vec<String>> {
    let mut one = cfg.clone();
    one.install = Some(line.to_string());
    one.install_argv()?
        .ok_or_else(|| StrataError::new(Code::InvalidInput, "empty check command"))
}

pub(crate) fn tail(bytes: &[u8]) -> String {
    let mut s = bytes.len().saturating_sub(CHECK_OUTPUT_TAIL);
    // Do not start inside a UTF-8 sequence (at most 3 continuation bytes).
    for _ in 0..3 {
        if s < bytes.len() && s > 0 && (bytes[s] & 0xC0) == 0x80 {
            s += 1;
        }
    }
    let text = String::from_utf8_lossy(&bytes[s..]);
    // Replacement characters for malformed bytes can expand the tail.
    let start = text.ceil_char_boundary(text.len().saturating_sub(CHECK_OUTPUT_TAIL));
    text[start..].to_owned()
}

/// Drain the pipe without accumulating a build's entire output in memory.
fn read_tail(mut stream: impl Read) -> std::io::Result<(Vec<u8>, redact::CheckOutputMask)> {
    let mut out = Vec::with_capacity(2 * CHECK_OUTPUT_TAIL);
    let mut mask = redact::CheckOutputMask::default();
    loop {
        let room = 2 * CHECK_OUTPUT_TAIL - out.len();
        let n = stream.by_ref().take(room as u64).read_to_end(&mut out)?;
        if n < room {
            return Ok((out, mask));
        }
        // Keep the last block plus a byte for UTF-8 alignment. Process the
        // discarded prefix so a quote or label can span the moving boundary.
        let prefix = &out[..CHECK_OUTPUT_TAIL - 1];
        let cut = prefix
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(prefix.len(), |i| i + 1);
        mask.discard(&out[..cut]);
        out.drain(..cut);
    }
}

/// The environment of every check, wherever it runs.
pub(crate) fn private_env(cmd: &mut Command, tmp: &Path) {
    // check-tmpdir: a temp dir of this publish's own, so a tool cache that
    // lands in $TMPDIR (phpstan without tmpDir) never holds paths of another
    // session or of an earlier, removed layout.
    let mut t = tmp.as_os_str().to_os_string();
    t.push("/");
    cmd.env("TMPDIR", &t).env("TMP", tmp).env("TEMP", tmp);
    // The staging `.git` gitfile decides the repository; no inherited
    // GIT_* variable may point a check at the main checkout.
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(&k);
        }
    }
}

/// Run one check with `cwd` = the staged repo directory, no shell, stdin
/// closed, stdout and stderr captured in one pipe in order of arrival.
fn run_one(
    argv: &[String],
    display: &str,
    cwd: &Path,
    tmp: &Path,
) -> std::io::Result<(Option<i32>, Option<i32>, String)> {
    let _stage = strata_types::stage::start_on(Stage::Check, Some(display));
    let (reader, writer) = std::io::pipe()?;
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(writer.try_clone()?)
        .stderr(writer);
    private_env(&mut cmd, tmp);
    let mut child = cmd.spawn()?;
    drop(cmd); // Close both parent writers before reading to EOF.
    let out = read_tail(reader);
    let status = child.wait()?;
    use std::os::unix::process::ExitStatusExt;
    let (bytes, mask) = out?;
    let output = if status.success() {
        String::new()
    } else {
        mask.finish(&bytes)
    };
    Ok((status.code(), status.signal(), output))
}

/// Name of the per-publish temp dir directly under the layout root. `+` is
/// not legal in a repo name, so it can never be a sibling repo's directory.
pub const CHECK_TMP_DIR: &str = "+tmp";

/// `<layout root>/+tmp` for `staged` (`<layout root>/<repo>`), created 0700
/// (an existing one is reused). It leaves with the layout root.
pub fn check_tmp_dir(staged: &Path) -> std::io::Result<std::path::PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    let layout = staged.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "staged path has no parent",
        )
    })?;
    let tmp = layout.join(CHECK_TMP_DIR);
    match std::fs::DirBuilder::new().mode(0o700).create(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let m = std::fs::symlink_metadata(&tmp)?;
            if !m.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!("{} is not a directory", tmp.display()),
                ));
            }
        }
        Err(e) => {
            return Err(std::io::Error::new(
                e.kind(),
                format!("cannot create {}: {e}", tmp.display()),
            ));
        }
    }
    Ok(tmp)
}

/// §3 `check`: `validate_commands` first (a mutating command →
/// `CheckMutates`, nothing runs), then every check in order in `staged`
/// (`<layout root>/<repo>`). A failing check removes the layout root before
/// `CheckFailed` is returned; a removal that cannot finish is `Unknown`.
pub fn check(cfg: &RepoConfig, staged: &Path) -> Result<ChecksRan> {
    cfg.validate_commands()?;
    run_commands(cfg, &cfg.checks, staged, || Ok(())).map_err(|e| unstage(staged, e))
}

/// The caller validates the configuration and owns the whole layout.
pub(crate) fn run_commands(
    cfg: &RepoConfig,
    commands: &[String],
    staged: &Path,
    verify: impl Fn() -> Result<()>,
) -> Result<ChecksRan> {
    let mut ran = 0u32;
    let mut tmp: Option<std::path::PathBuf> = None;
    for (index, line) in commands.iter().enumerate() {
        let argv = argv_of(cfg, line)?;
        let line = redact::check_command(line);
        let result = match &tmp {
            Some(t) => run_one(&argv, &line, staged, t),
            None => check_tmp_dir(staged).and_then(|t| {
                let r = run_one(&argv, &line, staged, &t);
                tmp = Some(t);
                r
            }),
        };
        ran += 1;
        let failed = match result {
            Ok((Some(0), _, _)) => None,
            Ok((code, signal, out)) => Some(json!({
                "command": line, "index": index, "exit_code": code, "signal": signal, "output_tail": out,
            })),
            Err(e) => Some(
                json!({ "command": line, "index": index, "exit_code": null, "output_tail": "", "spawn_error": redact::diagnostic(&e.to_string()) }),
            ),
        };
        if let Some(mut detail) = failed {
            detail["checks_ran"] = json!(ran);
            let named = StrataError::new(
                Code::CheckFailed,
                format!("check `{line}` failed; nothing was committed"),
            )
            .with_detail(detail);
            return Err(named);
        }
        verify().map_err(|mut e| {
            let detail = e.detail.get_or_insert_with(|| json!({}));
            detail["command"] = json!(line);
            detail["index"] = json!(index);
            detail["checks_ran"] = json!(ran);
            e
        })?;
    }
    Ok(ChecksRan { ran })
}

/// §6: the refusal `named` takes the staging layout with it. A cleanup that
/// fails is `Unknown`; the original code and detail stay in `detail.cause`.
pub(crate) fn unstage(staged: &Path, named: StrataError) -> StrataError {
    match remove_staged_layout(staged) {
        Ok(()) => named,
        Err(mut u) => {
            u.detail.get_or_insert_with(|| json!({}))["cause"] = err_json(&named);
            u
        }
    }
}

/// Remove the layout root that holds `staged` (its parent directory).
pub(crate) fn remove_staged_layout(staged: &Path) -> Result<()> {
    let layout = staged
        .parent()
        .ok_or_else(|| StrataError::new(Code::InvalidInput, "staged path has no parent"))?;
    let (Some(root), Some(name)) = (layout.parent(), layout.file_name()) else {
        return Err(StrataError::new(
            Code::InvalidInput,
            "layout root has no parent",
        ));
    };
    let rel = RepoPath::try_from(name.to_string_lossy().into_owned())?;
    remove_layout(root, &rel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_quoted_value_stays_private_when_its_label_falls_out_of_the_tail() {
        let output = format!(
            "PASSWORD=\"{}\ncontinued-canary\"\nfinal diagnostic\n",
            "first line\n".repeat(3000)
        );
        let (bytes, mask) = read_tail(output.as_bytes()).unwrap();
        let text = mask.finish(&bytes);
        assert!(!text.contains("continued-canary"));
        assert!(text.ends_with("final diagnostic\n"));
        assert!(text.len() <= CHECK_OUTPUT_TAIL);
    }

    #[test]
    fn check_tail_is_byte_bounded_even_after_lossy_decoding() {
        for bytes in [vec![0xff; 100_000], "汉".repeat(50_000).into_bytes()] {
            let mut bytes = bytes;
            bytes.extend_from_slice(b"final diagnostic\n");
            let (kept, _) = read_tail(bytes.as_slice()).unwrap();
            assert!(kept.len() <= 2 * CHECK_OUTPUT_TAIL);
            let text = tail(&kept);
            assert!(text.len() <= CHECK_OUTPUT_TAIL);
            assert!(text.ends_with("final diagnostic\n"));
            assert_eq!(text, tail(&bytes));
        }
        // An exact multiple of the read size must still remember that it
        // discarded a prefix, including the start of a four-byte character.
        let mut bytes = vec![b'a'; CHECK_OUTPUT_TAIL - 1];
        bytes.extend_from_slice("\u{10000}".as_bytes());
        bytes.resize(2 * CHECK_OUTPUT_TAIL, b'b');
        let (kept, _) = read_tail(bytes.as_slice()).unwrap();
        assert_eq!(tail(&kept), tail(&bytes));
    }
}
