//! The CDHash of the image this process is running (Codex r3 #6, mythos
//! plan slice 7). Not the pathname's: Homebrew or an app update can replace
//! the file under a running daemon, and a `codesign -dv` of `current_exe`
//! then describes the new file, not this process.
//!
//! Order (peilin's decision 3): public Security.framework first
//! (`SecCodeCopySelf` + `SecCodeCopySigningInformation` with dynamic
//! information, `kSecCodeInfoUnique`), then the kernel's own record via
//! `csops(CS_OPS_CDHASH)`. When both answer and disagree, there is no hash
//! (`None`, logged as a warning): the app then treats the daemon as
//! unconfirmed and never stamps it (peilin, 2026-12-02). No answer is also
//! `None` (reported as `cdhash: null`); the pathname is never consulted.
//! Announced by the `daemon.cdhash_running` feature.

use std::sync::OnceLock;

/// Cached CDHash (lowercase hex) of this process's running image.
pub fn process_cdhash() -> Option<&'static str> {
    static HASH: OnceLock<Option<String>> = OnceLock::new();
    HASH.get_or_init(read).as_deref()
}

fn read() -> Option<String> {
    choose(security_cdhash(), kernel_cdhash())
}

/// Security.framework's answer, else the kernel's; no hash when both answer
/// and disagree (an identity the two sources dispute proves nothing).
fn choose(security: Option<String>, kernel: Option<String>) -> Option<String> {
    match (security, kernel) {
        (Some(s), Some(k)) if s != k => {
            tracing::warn!(
                security = %s,
                kernel = %k,
                "the running image's CDHash differs between Security.framework and csops; reporting no hash"
            );
            None
        }
        (Some(s), _) => Some(s),
        (None, k) => k,
    }
}

fn hex(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    Some(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(not(target_os = "macos"))]
fn security_cdhash() -> Option<String> {
    None
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn kernel_cdhash() -> Option<String> {
    None
}

#[cfg(target_os = "macos")]
mod ffi {
    use std::ffi::c_void;

    pub type CFTypeRef = *const c_void;
    pub const K_SEC_CS_DEFAULT_FLAGS: u32 = 0;
    /// `kSecCSSigningInformation` (1 << 1).
    pub const K_SEC_CS_SIGNING_INFORMATION: u32 = 1 << 1;
    /// `kSecCSDynamicInformation` (1 << 3).
    pub const K_SEC_CS_DYNAMIC_INFORMATION: u32 = 1 << 3;
    /// `CS_OPS_CDHASH` in xnu's `sys/codesign.h`.
    pub const CS_OPS_CDHASH: u32 = 5;
    pub const CDHASH_LEN: usize = 20;

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        pub fn SecCodeCopySelf(flags: u32, code: *mut CFTypeRef) -> i32;
        pub fn SecCodeCopySigningInformation(
            code: CFTypeRef,
            flags: u32,
            information: *mut CFTypeRef,
        ) -> i32;
        pub static kSecCodeInfoUnique: CFTypeRef;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        pub fn CFDictionaryGetValue(dict: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
        pub fn CFGetTypeID(cf: CFTypeRef) -> usize;
        pub fn CFDataGetTypeID() -> usize;
        pub fn CFDataGetLength(data: CFTypeRef) -> isize;
        pub fn CFDataGetBytePtr(data: CFTypeRef) -> *const u8;
        pub fn CFRelease(cf: CFTypeRef);
    }

    // Exported by libSystem (no SDK header).
    unsafe extern "C" {
        pub fn csops(pid: libc::pid_t, ops: u32, useraddr: *mut c_void, usersize: usize) -> i32;
    }

    /// Releases an owned CF object on drop.
    pub struct Owned(pub CFTypeRef);

    impl Drop for Owned {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: we own one reference (a Copy/Create result).
                unsafe { CFRelease(self.0) };
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn security_cdhash() -> Option<String> {
    use ffi::*;
    let mut code: CFTypeRef = std::ptr::null();
    // SAFETY: out-pointer to a CFTypeRef; on success we own the result.
    if unsafe { SecCodeCopySelf(K_SEC_CS_DEFAULT_FLAGS, &mut code) } != 0 || code.is_null() {
        return None;
    }
    let code = Owned(code);
    let mut info: CFTypeRef = std::ptr::null();
    let flags = K_SEC_CS_SIGNING_INFORMATION | K_SEC_CS_DYNAMIC_INFORMATION;
    // SAFETY: a valid SecCodeRef; on success we own the dictionary.
    if unsafe { SecCodeCopySigningInformation(code.0, flags, &mut info) } != 0 || info.is_null() {
        return None;
    }
    let info = Owned(info);
    // SAFETY: a valid dictionary and a framework constant key; the value
    // is borrowed (Get rule) and lives as long as `info`.
    let unique = unsafe { CFDictionaryGetValue(info.0, kSecCodeInfoUnique) };
    // SAFETY: type checks on a non-null CF object.
    if unique.is_null() || unsafe { CFGetTypeID(unique) != CFDataGetTypeID() } {
        return None;
    }
    // SAFETY: a CFData; the byte pointer is valid for its length while
    // `info` is alive.
    let bytes = unsafe {
        let len = usize::try_from(CFDataGetLength(unique)).ok()?;
        let ptr = CFDataGetBytePtr(unique);
        if ptr.is_null() {
            return None;
        }
        std::slice::from_raw_parts(ptr, len).to_vec()
    };
    drop(info);
    hex(&bytes)
}

#[cfg(target_os = "macos")]
pub(crate) fn kernel_cdhash() -> Option<String> {
    use ffi::*;
    let mut buf = [0_u8; CDHASH_LEN];
    // SAFETY: csops writes at most `usersize` bytes into our buffer.
    let rc = unsafe {
        csops(
            libc::getpid(),
            CS_OPS_CDHASH,
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    if rc != 0 || buf.iter().all(|b| *b == 0) {
        return None;
    }
    hex(&buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_disagreement_between_the_two_sources_reports_no_hash() {
        let (s, k) = (Some("aa".to_owned()), Some("bb".to_owned()));
        assert_eq!(choose(s.clone(), k.clone()), None);
        assert_eq!(choose(s.clone(), s.clone()), s);
        assert_eq!(choose(s.clone(), None), s);
        assert_eq!(choose(None, k.clone()), k);
        assert_eq!(choose(None, None), None);
    }

    /// Read-only `codesign -dv` of this test binary (linker-signed on
    /// arm64); both sides `None` when it is unsigned.
    #[cfg(target_os = "macos")]
    fn codesign_of_this_binary() -> Option<String> {
        let path = std::env::current_exe().unwrap();
        let output = std::process::Command::new("/usr/bin/codesign")
            .args(["-dv", "--verbose=4"])
            .arg(&path)
            .output()
            .unwrap();
        strata_types::cdhash::parse_cdhash(&String::from_utf8_lossy(&output.stderr))
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_kernel_hash_matches_codesign_for_this_test_binary() {
        assert_eq!(kernel_cdhash(), codesign_of_this_binary());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn security_framework_reports_the_running_image_hash() {
        let expected = codesign_of_this_binary();
        assert_eq!(security_cdhash(), expected);
        assert_eq!(process_cdhash(), expected.as_deref());
        if let Some(hash) = expected {
            assert_eq!(hash.len(), 40);
        }
    }
}
