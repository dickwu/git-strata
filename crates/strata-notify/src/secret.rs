use std::ffi::OsString;
use std::fmt::Write;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use hmac::{Hmac, KeyInit, Mac};
use serde_json::json;
use sha2::Sha256;
use strata_types::{Code, StrataError, WebhookConfig, WebhookName};

/// Only the references needed to resolve one credential, not the URL or headers.
pub struct SecretSource<'a> {
    pub hook: &'a WebhookName,
    pub secret_env: Option<&'a str>,
    pub secret_file: Option<&'a Path>,
}

impl<'a> SecretSource<'a> {
    pub fn from_config(hook: &'a WebhookName, config: &'a WebhookConfig) -> Self {
        Self {
            hook,
            secret_env: config.secret_env.as_deref(),
            secret_file: config.secret_file.as_deref(),
        }
    }

    /// Resolve this with `load_secret` just like the signing key. Absence of
    /// configuration is distinct from failure to load a configured credential.
    pub fn bearer_from_config(hook: &'a WebhookName, config: &'a WebhookConfig) -> Option<Self> {
        (config.bearer_env.is_some() || config.bearer_file.is_some()).then_some(Self {
            hook,
            secret_env: config.bearer_env.as_deref(),
            secret_file: config.bearer_file.as_deref(),
        })
    }
}

/// An opaque credential. Intentionally neither printable, serializable nor cloneable.
pub struct Secret(Vec<u8>);

impl Secret {
    pub(crate) fn bearer_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

pub(crate) fn wipe(bytes: &mut [u8]) {
    for byte in bytes {
        // SAFETY: each byte is uniquely borrowed and valid for a write. Volatile
        // stores keep the wipe from being elided just before deallocation.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
}

/// Resolve afresh on each call. Environment values are raw Unix bytes; only
/// files have a line terminator to strip. Never sign with an empty key.
pub fn load_secret(
    src: &SecretSource<'_>,
    env: &dyn Fn(&str) -> Option<OsString>,
) -> Result<Secret, StrataError> {
    let hook = src.hook;
    match (src.secret_env, src.secret_file) {
        (None, Some(path)) => read_file(hook, path),
        (Some(name), None) => env(name)
            .filter(|value| !value.is_empty())
            .map(|value| Secret(value.into_vec()))
            .ok_or_else(|| {
                StrataError::new(Code::InvalidInput, "webhook secret variable is unset or empty")
                    .with_detail(json!({
                        "reason": "webhook_secret_env_unset", "hook": hook, "name": name,
                        "fix": "The daemon is started by launchd, not your shell. Use secret_file instead."
                    }))
            }),
        // W3 already enforces this for parsed configs.
        _ => Err(StrataError::new(Code::InvalidInput, "expected exactly one webhook secret source")
            .with_detail(json!({"reason": "webhook_secret_source", "hook": hook}))),
    }
}

const MAX_FILE_BYTES: usize = 4096;

enum FileProblem {
    Missing,
    NotFile,
    Owner,
    Mode(u32),
    Content,
}

impl FileProblem {
    fn error(self, hook: &WebhookName, path: &Path) -> StrataError {
        let (reason, message) = match self {
            Self::Missing => (
                "webhook_secret_missing",
                "webhook secret file does not exist",
            ),
            Self::NotFile => (
                "webhook_secret_not_file",
                "expected a readable, singly linked regular file on a writable filesystem",
            ),
            Self::Owner => (
                "webhook_secret_owner",
                "webhook secret file has the wrong owner",
            ),
            Self::Mode(_) => (
                "webhook_secret_mode",
                "webhook secret file mode must be 0600",
            ),
            Self::Content => (
                "webhook_secret_empty",
                "webhook secret file is empty or malformed",
            ),
        };
        let code = if matches!(self, Self::Missing) {
            Code::NoSuchPath
        } else {
            Code::InvalidInput
        };
        let path = path.to_string_lossy();
        let mut detail = json!({"reason": reason, "hook": hook, "path": path});
        if let Self::Mode(mode) = self {
            detail["mode"] = json!(format!("{mode:04o}"));
            detail["fix"] = json!(format!("chmod 600 {path}"));
        }
        StrataError::new(code, message).with_detail(detail)
    }
}

fn check_metadata(meta: &Metadata, effective_uid: libc::uid_t) -> Result<(), FileProblem> {
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(FileProblem::NotFile);
    }
    if meta.uid() != effective_uid {
        return Err(FileProblem::Owner);
    }
    let mode = meta.mode() & 0o7777;
    if mode != 0o600 {
        return Err(FileProblem::Mode(mode));
    }
    Ok(())
}

// As in safe_file::read_revocable, the owner must be able to revoke the file.
fn writable_fs(file: &File) -> bool {
    // SAFETY: statvfs is plain data; the descriptor and out-pointer are valid.
    unsafe {
        let mut stat: libc::statvfs = std::mem::zeroed();
        libc::fstatvfs(file.as_raw_fd(), &mut stat) == 0 && stat.f_flag & libc::ST_RDONLY == 0
    }
}

fn read_file(hook: &WebhookName, path: &Path) -> Result<Secret, StrataError> {
    let error = |problem: FileProblem| problem.error(hook, path);
    // SAFETY: geteuid takes no arguments and has no failure mode.
    let uid = unsafe { libc::geteuid() };
    let file = OpenOptions::new()
        .read(true)
        // NONBLOCK also lets us reject a FIFO without waiting for a writer.
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| {
            error(match e.kind() {
                ErrorKind::NotFound => FileProblem::Missing,
                // Diagnose e.g. mode 0000. A path-based check can never authorize a read.
                ErrorKind::PermissionDenied => fs::symlink_metadata(path)
                    .ok()
                    .and_then(|meta| check_metadata(&meta, uid).err())
                    .unwrap_or(FileProblem::NotFile),
                _ => FileProblem::NotFile,
            })
        })?;
    let meta = file.metadata().map_err(|_| error(FileProblem::NotFile))?;
    check_metadata(&meta, uid).map_err(error)?;
    if !writable_fs(&file) {
        return Err(error(FileProblem::NotFile));
    }
    if !(1..=MAX_FILE_BYTES as u64).contains(&meta.len()) {
        return Err(error(FileProblem::Content));
    }

    // Bound the read even if the file grows after fstat. Read straight into
    // the guarded allocation so partial reads and malformed keys are wiped too.
    let mut secret = Secret(Vec::with_capacity(MAX_FILE_BYTES + 1));
    file.take((MAX_FILE_BYTES + 1) as u64)
        .read_to_end(&mut secret.0)
        .map_err(|_| error(FileProblem::Content))?;
    let bytes = &mut secret.0;
    if bytes.len() as u64 != meta.len() {
        return Err(error(FileProblem::Content));
    }
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
    }
    if bytes.is_empty() || bytes.iter().any(|b| matches!(b, b'\n' | b'\r' | 0)) {
        return Err(error(FileProblem::Content));
    }
    Ok(secret)
}

/// Sign the exact wire bytes, without re-encoding the body or adding a newline.
pub fn sign(secret: &Secret, t: u64, body: &[u8]) -> String {
    let t = t.to_string();
    let digest = mac_hex(secret, &[t.as_bytes(), b".", body]);
    format!("t={t},v1={digest}")
}

fn mac_hex(secret: &Secret, parts: &[&[u8]]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(&secret.0).expect("HMAC accepts any key length");
    for part in parts {
        mac.update(part);
    }
    let mut hex = String::with_capacity(64);
    for byte in mac.finalize().into_bytes() {
        write!(hex, "{byte:02x}").expect("writing to a String cannot fail");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;

    static_assertions::assert_not_impl_any!(Secret: std::fmt::Debug, std::fmt::Display, serde::Serialize, Clone);

    #[test]
    fn wrong_owner_is_rejected_even_with_private_permissions() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let meta = file.as_file().metadata().unwrap();
        let problem = check_metadata(&meta, meta.uid().wrapping_add(1)).unwrap_err();
        let hook = WebhookName::try_from("test".to_owned()).unwrap();
        let err = problem.error(&hook, file.path());
        assert_eq!(err.code, Code::InvalidInput);
        assert_eq!(
            err.detail,
            Some(json!({
                "reason": "webhook_secret_owner", "hook": "test", "path": file.path()
            }))
        );
    }

    #[test]
    fn rfc_4231_cases_1_2_and_6() {
        for (key, message, expected) in [
            (
                vec![0x0b; 20],
                "Hi There",
                "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7",
            ),
            (
                b"Jefe".to_vec(),
                "what do ya want for nothing?",
                "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
            ),
            (
                vec![0xaa; 131],
                "Test Using Larger Than Block-Size Key - Hash Key First",
                "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54",
            ),
        ] {
            assert_eq!(mac_hex(&Secret(key), &[message.as_bytes()]), expected);
        }
    }

    #[test]
    fn signs_decimal_timestamp_dot_and_unmodified_body() {
        let key = Secret(b"synthetic-key".to_vec());
        // Independent HMAC-SHA256 answer for 1700000000.{"msg":"café"} followed by LF.
        assert_eq!(
            sign(&key, 1_700_000_000, "{\"msg\":\"café\"}\n".as_bytes()),
            "t=1700000000,v1=8590beb0f8bfb7f6c77b2ac7bed62142b79fb6cb94ff0e48f70cea2b0b71a52c"
        );
    }
}
