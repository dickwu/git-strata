use std::ffi::OsString;
use std::fs::{self, Permissions};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

use serde_json::{Value, json};
use strata_notify::{Secret, SecretSource, load_secret, sign};
use strata_types::{Code, StrataError, WebhookConfig, WebhookName};

const CANARY: &str = "canary-for-tests";

fn file_key(path: &Path) -> Result<Secret, StrataError> {
    let hook = WebhookName::try_from("grok".to_owned()).unwrap();
    let config: WebhookConfig = serde_json::from_value(json!({
        "url": "https://example.invalid", "secret_file": path
    }))
    .unwrap();
    load_secret(&SecretSource::from_config(&hook, &config), &|_| {
        panic!("unexpected environment lookup")
    })
}

fn write(path: &Path, bytes: &[u8], mode: u32) {
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
}

fn fails(path: &Path, code: Code, reason: &str) -> Value {
    let err = file_key(path).err().expect("unsafe key accepted");
    assert!(!err.to_string().contains(CANARY));
    assert!(!format!("{err:?}").contains(CANARY));
    assert!(!serde_json::to_string(&err).unwrap().contains(CANARY));
    assert_eq!(err.code, code);
    let detail = err.detail.unwrap();
    assert_eq!(detail["reason"], reason);
    assert_eq!(detail["hook"], "grok");
    assert_eq!(detail["path"], json!(path));
    assert_eq!(
        detail.as_object().unwrap().len(),
        if reason == "webhook_secret_mode" {
            5
        } else {
            3
        }
    );
    detail
}

#[test]
fn reads_fresh_bytes_stripping_just_one_line_ending() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("key");
    for suffix in ["", "\n", "\r\n"] {
        write(&path, format!("{CANARY}{suffix}").as_bytes(), 0o600);
        assert_eq!(
            sign(&file_key(&path).unwrap(), 0, b"{}"),
            "t=0,v1=768225f5d47fff6909e6ed588757dd4b832c62e76e07716afd6fe65a88b48ec1"
        );
    }
    write(&path, b" \xff \r\n", 0o600);
    assert_eq!(
        sign(&file_key(&path).unwrap(), 0, b"{}"),
        "t=0,v1=1ffa71182dde417f175d2a7a77b4ea8ce32e0055a117576ca220a2cc38da5ee1"
    );
}

#[test]
fn checks_size_before_stripping_and_rejects_malformed_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("key");
    for len in [1, 4096] {
        write(&path, &vec![b'X'; len], 0o600);
        file_key(&path).unwrap();
    }
    write(&path, format!("{}\n", "X".repeat(4096)).as_bytes(), 0o600);
    fails(&path, Code::InvalidInput, "webhook_secret_empty");
    for bad in [
        "",
        "\n",
        "\r\n",
        "canary-for-tests\n1",
        "canary-for-tests\r",
        "canary-for-tests\0",
        "canary-for-tests\n\n",
    ] {
        write(&path, bad.as_bytes(), 0o600);
        fails(&path, Code::InvalidInput, "webhook_secret_empty");
    }
}

#[test]
fn missing_mode_and_link_diagnostics_are_redacted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("with space");
    fails(&path, Code::NoSuchPath, "webhook_secret_missing");
    fails(dir.path(), Code::InvalidInput, "webhook_secret_not_file");
    write(&path, CANARY.as_bytes(), 0o644);
    for mode in [0o644, 0o400, 0o000] {
        fs::set_permissions(&path, Permissions::from_mode(mode)).unwrap();
        let detail = fails(&path, Code::InvalidInput, "webhook_secret_mode");
        assert_eq!(detail["mode"], format!("{mode:04o}"));
        assert_eq!(detail["fix"], format!("chmod 600 {}", path.display()));
    }
    fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
    let link = dir.path().join("link");
    symlink(&path, &link).unwrap();
    fails(&link, Code::InvalidInput, "webhook_secret_not_file");
    file_key(&path).unwrap();
    let hard = dir.path().join("hard");
    fs::hard_link(&path, &hard).unwrap();
    for p in [&hard, &path] {
        fails(p, Code::InvalidInput, "webhook_secret_not_file");
    }
}

#[test]
fn injected_environment_is_byte_exact_and_unset_has_actionable_fix() {
    let hook = WebhookName::try_from("test-hook".to_owned()).unwrap();
    let src = SecretSource {
        hook: &hook,
        secret_env: Some("TEST_KEY"),
        secret_file: None,
    };
    for missing in [None, Some(OsString::new())] {
        let err = load_secret(&src, &|_| missing.clone()).err().unwrap();
        assert_eq!(err.code, Code::InvalidInput);
        let detail = err.detail.unwrap();
        assert_eq!(detail["reason"], "webhook_secret_env_unset");
        assert_eq!(detail["hook"], "test-hook");
        assert_eq!(detail["name"], "TEST_KEY");
        let fix = detail["fix"].as_str().unwrap();
        assert!(fix.contains("launchd") && fix.contains("secret_file"));
        assert_eq!(detail.as_object().unwrap().len(), 4);
    }
    let key = load_secret(&src, &|name| {
        assert_eq!(name, "TEST_KEY");
        Some(OsString::from_vec(b" \xff\n".to_vec()))
    })
    .unwrap();
    assert_eq!(
        sign(&key, 0, b"{}"),
        "t=0,v1=e0a515c259fc319e89b0d73263f5c48b54041833f3005a60849a1e7b457a87b1"
    );
}
