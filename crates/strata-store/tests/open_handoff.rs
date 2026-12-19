mod support;

use std::fs;

use strata_types::Code;
use support::{assert_code, detail, env};

#[test]
fn open_creates_store_in_root_with_only_handoff() {
    let env = env();
    let handoff = env.root.join("handoff");
    fs::create_dir_all(&handoff).unwrap();

    env.open().close().unwrap();
    assert!(env.db().is_file());
    assert!(handoff.is_dir());
}

#[test]
fn open_still_refuses_unknown_entries_alongside_handoff() {
    let env = env();
    fs::create_dir_all(env.root.join("handoff")).unwrap();
    fs::write(env.root.join("notes.txt"), b"mine").unwrap();

    let err = env
        .try_open()
        .err()
        .expect("foreign entry must block creation");
    assert_code(&err, Code::NotEmpty);
    assert_eq!(
        detail(&err, "entries"),
        Some(&serde_json::json!(["notes.txt"]))
    );
    assert!(!env.db().exists());
}
