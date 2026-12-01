//! Best-effort CDHash of this process's executable.

use std::sync::OnceLock;

/// Cached `codesign` CDHash of `current_exe`, if it can be read.
pub fn process_cdhash() -> Option<&'static str> {
    static HASH: OnceLock<Option<String>> = OnceLock::new();
    HASH.get_or_init(read).as_deref()
}

fn read() -> Option<String> {
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
    #[cfg(target_os = "macos")]
    {
        let path = std::env::current_exe().ok()?;
        let output = std::process::Command::new("/usr/bin/codesign")
            .args(["-dv", "--verbose=4"])
            .arg(&path)
            .output()
            .ok()?;
        let text = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
        );
        strata_types::cdhash::parse_cdhash(&text)
    }
}
