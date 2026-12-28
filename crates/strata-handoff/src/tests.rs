mod retention;

use std::fmt::Debug;
use std::fs::{self, DirBuilder};
use std::io::{self, Write};
use std::num::NonZeroU32;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, symlink};
use std::path::Path;
use std::sync::Barrier;
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use strata_types::{Code, StrataError};
use tempfile::{TempDir, tempdir};

use super::*;
use layout::{DIR_MODE, review_dir_name, step_dir_name, valid_scope, valid_step_name};
use storage::{lock_manifest, write_atomic};

// DESIGN §3.3 verbatim. None of the illustrative paths are opened.
const MANIFEST: &[u8] = include_bytes!("fixtures/manifest.json");
const INPUT: &[u8] = include_bytes!("fixtures/input.json");
const STEP_VERDICT: &[u8] = include_bytes!("fixtures/step-verdict.json");
const REQUEST: &[u8] = include_bytes!("fixtures/request.json");
const REVIEW_VERDICT: &[u8] = include_bytes!("fixtures/review-verdict.json");

fn assert_error(err: StrataError, code: Code, reason: &str) {
    assert_eq!(err.code, code);
    assert_eq!(err.detail.unwrap()["reason"], reason);
}

fn round_trip<T: HandoffFile + Debug + Eq>(example: &[u8], limit: usize) {
    let value = T::decode(example).unwrap();
    let bytes = value.encode().unwrap();
    assert!(bytes.starts_with(br#"{"schema_version":1,"#));
    assert_eq!(T::decode(&bytes).unwrap(), value);
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap(),
        serde_json::from_slice::<Value>(example).unwrap()
    );

    let mut unknown: Value = serde_json::from_slice(example).unwrap();
    unknown["unknown"] = json!(true);
    assert_eq!(
        T::decode(&serde_json::to_vec(&unknown).unwrap())
            .unwrap_err()
            .code,
        Code::InvalidInput
    );
    let future = json!({"schema_version": T::LATEST_VERSION + 1, "new_layout": true});
    assert_error(
        T::decode(future.to_string().as_bytes()).unwrap_err(),
        Code::Unsupported,
        "handoff_schema",
    );
    assert_eq!(
        T::decode(br#"{"schema_version":0}"#).unwrap_err().code,
        Code::InvalidInput
    );

    // An exact fit (including whitespace) passes. Size beats even malformed
    // syntax and future versions, both in memory and on the file path.
    assert_eq!(T::MAX_BYTES, limit);
    let mut padded = bytes;
    padded.resize(limit, b' ');
    assert_eq!(T::decode(&padded).unwrap(), value);
    padded.push(b'!');
    assert_error(
        T::decode(&padded).unwrap_err(),
        Code::TooLarge,
        T::SIZE_REASON,
    );
    let dir = tempdir().unwrap();
    let draft = dir.path().join("draft.json");
    let mut future = br#"{"schema_version":2}"#.to_vec();
    future.resize(limit + 1, b' ');
    fs::write(&draft, future).unwrap();
    assert_error(T::read(&draft).unwrap_err(), Code::TooLarge, T::SIZE_REASON);
}

#[test]
fn strict_reviews_require_the_full_version_and_leave_v1_unbound() {
    let version = json!({
        "plan_id":"plan-abcdefgh", "inputs":"a".repeat(64),
        "repos":{"hub":{"tree":"b".repeat(40),"base_tree":"c".repeat(40)}}
    });
    let mut request: Value = serde_json::from_slice(REQUEST).unwrap();
    let mut verdict: Value = serde_json::from_slice(REVIEW_VERDICT).unwrap();
    assert!(ReviewRequest::decode(REQUEST).unwrap().version.is_none());
    assert!(
        ReviewVerdict::decode(REVIEW_VERDICT)
            .unwrap()
            .version
            .is_none()
    );
    request["version"] = Value::Null;
    verdict["version"] = Value::Null;
    assert!(ReviewRequest::decode(request.to_string().as_bytes()).is_err());
    assert!(ReviewVerdict::decode(verdict.to_string().as_bytes()).is_err());
    for doc in [&mut request, &mut verdict] {
        doc["schema_version"] = json!(2);
    }
    let documents = |request: &Value, verdict: &Value| {
        (
            ReviewRequest::decode(request.to_string().as_bytes()),
            ReviewVerdict::decode(verdict.to_string().as_bytes()),
        )
    };
    for bad in [Value::Null, json!({}), json!({"plan_id":"plan-abcdefgh"})] {
        request["version"] = bad.clone();
        verdict["version"] = bad;
        let (r, v) = documents(&request, &verdict);
        assert!(r.is_err() && v.is_err());
    }
    request["version"] = version.clone();
    verdict["version"] = version;
    let (r, v) = documents(&request, &verdict);
    let (r, v) = (r.unwrap(), v.unwrap());
    assert_eq!(v.version, r.version);
    assert_eq!(ReviewRequest::decode(&r.encode().unwrap()).unwrap(), r);
    assert_eq!(ReviewVerdict::decode(&v.encode().unwrap()).unwrap(), v);
    for (path, bad) in [
        ("/schema_version", json!(1)),
        ("/version/plan_id", json!("other")),
        ("/version/inputs", json!("short")),
        ("/version/repos/hub/tree", json!("invalid")),
        ("/version/repos/hub/base_tree", Value::Null),
        ("/version/repos", json!({})),
    ] {
        let mut changed = request.clone();
        let mut draft = verdict.clone();
        *changed.pointer_mut(path).unwrap() = bad.clone();
        *draft.pointer_mut(path).unwrap() = bad;
        let (r, v) = documents(&changed, &draft);
        assert!(r.is_err() && v.is_err(), "{path}");
    }
    request["target"]["repos"] = json!({});
    assert!(documents(&request, &verdict).0.is_err());
}

#[test]
fn v1_design_examples_and_read_limits() {
    round_trip::<Manifest>(MANIFEST, 256 * 1024);
    round_trip::<StepInput>(INPUT, 64 * 1024);
    round_trip::<StepVerdict>(STEP_VERDICT, 2048);
    round_trip::<ReviewRequest>(REQUEST, 64 * 1024);
    round_trip::<ReviewVerdict>(REVIEW_VERDICT, 2048);
}

#[test]
fn nulls_and_omitted_agent() {
    let mut m = Manifest::decode(MANIFEST).unwrap();
    m.created_by.agent = None;
    m.flow = None;
    m.session = None;
    m.ticket = None;
    m.state = RunState::Closed;
    m.closed_at = Some(m.updated);
    let bytes = m.encode().unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(json["created_by"], json!({"pid":4242}));
    for field in ["flow", "session", "ticket", "session_gone_at"] {
        assert_eq!(json.get(field), Some(&Value::Null));
    }
    for field in ["flow", "session", "ticket", "closed_at", "session_gone_at"] {
        let mut missing = json.clone();
        missing.as_object_mut().unwrap().remove(field);
        assert!(Manifest::decode(&serde_json::to_vec(&missing).unwrap()).is_err());
    }
    assert_eq!(Manifest::decode(&bytes).unwrap(), m);
}

fn rejects<T: HandoffFile + Debug>(example: &[u8], cases: &[(&str, Value)]) {
    for (key, replacement) in cases {
        let mut value: Value = serde_json::from_slice(example).unwrap();
        *value.pointer_mut(key).unwrap() = replacement.clone();
        let bytes = serde_json::to_vec(&value).unwrap();
        assert_eq!(
            T::decode(&bytes).unwrap_err().code,
            Code::InvalidInput,
            "{key}"
        );
    }
}

#[test]
fn nested_unknown_fields_bad_ids_and_invalid_manifest_references() {
    rejects::<Manifest>(
        MANIFEST,
        &[
            ("/created_by", json!({"pid":1, "extra":true})),
            (
                "/repos/hub",
                json!({"workspace":"/Users/dev", "extra":true}),
            ),
            ("/retention", json!({"keep_days":14, "extra":true})),
            ("/session", json!("s-notgood1")),
            ("/run_id", json!("r-0123456789")),
            ("/root", json!("relative")),
            ("/flow", json!("../flow")),
            ("/created", json!("1969-12-31T23:59:59Z")),
            ("/updated", json!("2026-03-00T00:00:00Z")),
            ("/closed_at", json!("invalid")),
            ("/state", json!("waiting")),
            ("/steps/0/dir", json!("1-version")),
            ("/steps/0/verdict", json!("../verdict.json")),
            ("/steps/0/status", json!("approved")),
            ("/reviews/0/dir", json!("r01-code")),
            ("/reviews/0/verdict", json!("/reviews/r1-code/verdict.json")),
            ("/reviews/0/status", json!("skipped")),
        ],
    );
    let mut m = Manifest::decode(MANIFEST).unwrap();
    m.steps.push(m.steps[0].clone());
    assert!(m.encode().is_err());
    m.steps.clear();
    m.reviews.push(m.reviews[0].clone());
    assert!(m.encode().is_err());
}

#[test]
fn input_and_review_references_are_checked() {
    rejects::<StepInput>(
        INPUT,
        &[
            ("/step/index", json!(0)),
            ("/step/name", json!("a/b")),
            ("/instructions", json!("")),
            ("/inputs/0/path", json!("bad\0path")),
            ("/inputs/0/kind", json!("binary")),
            (
                "/inputs/0",
                json!({"name":"x", "path":"x", "kind":"file", "extra":1}),
            ),
            ("/vars/ticket", json!(10033)),
            ("/expects/output", json!("../output.md")),
        ],
    );
    rejects::<ReviewRequest>(
        REQUEST,
        &[
            ("/round", json!(1)),
            ("/round", json!(100)),
            ("/scope", json!("Code")),
            ("/criteria", json!("")),
            ("/previous/verdict", json!("reviews/r1-other/verdict.json")),
            ("/previous/findings", json!("../../findings.md")),
            ("/expects/verdict", json!("../verdict.json")),
            (
                "/target/repos/hub",
                json!({"workspace":"/Users/dev", "extra":1}),
            ),
        ],
    );
    let mut r = ReviewRequest::decode(REQUEST).unwrap();
    r.round = 1;
    r.previous = None;
    assert_eq!(ReviewRequest::decode(&r.encode().unwrap()).unwrap(), r);
}

#[test]
fn verdict_kinds_statuses_and_counts_are_strict() {
    rejects::<StepVerdict>(
        STEP_VERDICT,
        &[
            ("/kind", json!("review")),
            ("/status", json!("pending")),
            ("/status", json!("skipped")),
            ("/step", json!({"index":3, "name":"implement", "extra":1})),
            ("/step/name", json!("Implement")),
            ("/output", json!("output.a1.md")),
            ("/artifacts/0/path", json!("")),
            ("/artifacts/0", json!({"name":"x", "path":"x", "extra":1})),
        ],
    );
    rejects::<ReviewVerdict>(
        REVIEW_VERDICT,
        &[
            ("/kind", json!("step")),
            ("/status", json!("pending")),
            ("/round", json!(0)),
            ("/scope", json!("_scope")),
            ("/blocking", json!(-1)),
            ("/non_blocking", json!(1.5)),
            ("/findings", json!("../findings.md")),
        ],
    );
}

fn oversized<T: HandoffFile + Debug>(value: &T, field: &str) {
    let bytes = serde_json::to_vec(value).unwrap();
    for err in [value.encode().unwrap_err(), T::decode(&bytes).unwrap_err()] {
        assert_eq!(err.detail.as_ref().unwrap()["field"], field);
        assert_error(err, Code::TooLarge, T::SIZE_REASON);
    }
}

#[test]
fn field_limits_count_utf8_bytes_and_artifacts() {
    let mut input = StepInput::decode(INPUT).unwrap();
    input.vars.insert("x".into(), "é".repeat(512));
    input.encode().unwrap();
    input.vars.get_mut("x").unwrap().push('a');
    oversized(&input, "vars");

    let mut v = StepVerdict::decode(STEP_VERDICT).unwrap();
    v.summary = "🦀".repeat(128);
    v.artifacts.resize(8, v.artifacts[0].clone());
    assert_eq!(StepVerdict::decode(&v.encode().unwrap()).unwrap(), v);
    v.summary.push('x');
    oversized(&v, "summary");
    v.summary.pop();
    v.artifacts.push(v.artifacts[0].clone());
    oversized(&v, "artifacts");
}

#[test]
fn all_serialized_size_limits_include_json_escapes() {
    let mut m = Manifest::decode(MANIFEST).unwrap();
    m.ticket = Some("x".repeat(Manifest::MAX_BYTES));
    oversized(&m, "file");
    let mut input = StepInput::decode(INPUT).unwrap();
    input.instructions = "x".repeat(StepInput::MAX_BYTES).into();
    oversized(&input, "file");
    let mut request = ReviewRequest::decode(REQUEST).unwrap();
    request.target.diff_hint = "x".repeat(ReviewRequest::MAX_BYTES);
    oversized(&request, "file");
    let mut v = StepVerdict::decode(STEP_VERDICT).unwrap();
    v.next = Some("\"".repeat(1024));
    oversized(&v, "file");
    let mut r = ReviewVerdict::decode(REVIEW_VERDICT).unwrap();
    // In §3.3 the per-summary limit applies to step verdicts; review
    // verdicts have the same limit on the whole encoded file.
    r.summary = String::new();
    r.summary = "x".repeat(ReviewVerdict::MAX_BYTES - r.encode().unwrap().len());
    assert_eq!(r.encode().unwrap().len(), 2048);
    r.summary.push('x');
    oversized(&r, "file");
}

#[test]
fn canonical_names_and_paths_without_creating_a_run() {
    for bad in [
        "", "-leading", "_leading", "WithCase", "a/B", "..", "a.b", "a\n", "é",
    ] {
        assert!(!valid_step_name(bad));
        assert!(!valid_scope(bad));
    }
    assert!(valid_step_name(&"a".repeat(48)));
    assert!(!valid_step_name(&"a".repeat(49)));
    assert!(valid_scope(&"0".repeat(32)));
    assert!(!valid_scope(&"0".repeat(33)));
    for n in [0, 100, 255] {
        assert!(step_dir_name(n, "s").is_err());
        assert!(review_dir_name(n, "s").is_err());
    }
    assert_eq!(step_dir_name(99, "a-b_c1").unwrap(), "99-a-b_c1");
    assert_eq!(review_dir_name(99, "0").unwrap(), "r99-0");
    let temp = tempdir().unwrap();
    let layout = Layout::new(temp.path(), Manifest::decode(MANIFEST).unwrap().run_id);
    let run = temp.path().join("handoff/r-k3q7xm2abc");
    assert_eq!(layout.run_dir(), run);
    assert_eq!(layout.manifest(), run.join("manifest.json"));
    assert_eq!(layout.lock(), run.join(".lock"));
    assert_eq!(layout.flow(), run.join("flow"));
    let step = layout.step(1, "s").unwrap();
    assert_eq!(step.dir(), run.join("steps/01-s"));
    assert_eq!(step.input(), step.dir().join("input.json"));
    assert_eq!(step.output(), step.dir().join("output.md"));
    assert_eq!(step.log(), step.dir().join("run.log"));
    assert_eq!(step.verdict(), step.dir().join("verdict.json"));
    let attempt = NonZeroU32::new(2).unwrap();
    assert_eq!(
        step.archived_output(attempt),
        step.dir().join("output.a2.md")
    );
    assert_eq!(
        step.archived_verdict(attempt),
        step.dir().join("verdict.a2.json")
    );
    let review = layout.review(1, "code").unwrap();
    assert_eq!(review.dir(), run.join("reviews/r1-code"));
    assert_eq!(review.request(), review.dir().join("request.json"));
    assert_eq!(review.findings(), review.dir().join("findings.md"));
    assert_eq!(review.verdict(), review.dir().join("verdict.json"));
    assert!(!run.exists());
}

fn mkdir(path: &Path) {
    DirBuilder::new().mode(DIR_MODE).create(path).unwrap();
    assert_eq!(fs::metadata(path).unwrap().mode() & 0o7777, 0o700);
}

fn setup() -> (TempDir, Layout) {
    let temp = tempdir().unwrap();
    let mut manifest = Manifest::decode(MANIFEST).unwrap();
    let layout = Layout::new(temp.path(), manifest.run_id.clone());
    manifest.root = layout.run_dir().to_owned();
    mkdir(&layout::handoff_dir(temp.path()));
    mkdir(layout.run_dir());
    layout.create_manifest(&manifest).unwrap();
    (temp, layout)
}

#[test]
fn typed_writes_publish_private_complete_files_with_no_leftovers() {
    let (_temp, run) = setup();
    let step = run.step(3, "implement").unwrap();
    let review = run.review(2, "code").unwrap();
    mkdir(&run.steps());
    mkdir(step.dir());
    mkdir(&run.reviews());
    mkdir(review.dir());
    let input = StepInput::decode(INPUT).unwrap();
    let request = ReviewRequest::decode(REQUEST).unwrap();
    let mut sv = StepVerdict::decode(STEP_VERDICT).unwrap();
    let rv = ReviewVerdict::decode(REVIEW_VERDICT).unwrap();
    run.write_step_input(&input).unwrap();
    run.write_step_verdict(&sv).unwrap();
    run.write_review_request(&request).unwrap();
    run.write_review_verdict(&rv).unwrap();
    assert_eq!(StepInput::read(&step.input()).unwrap(), input);
    assert_eq!(ReviewRequest::read(&review.request()).unwrap(), request);
    assert_eq!(ReviewVerdict::read(&review.verdict()).unwrap(), rv);
    let original = sv.clone();
    sv.summary = "x".repeat(513);
    assert_error(
        run.write_step_verdict(&sv).unwrap_err(),
        Code::TooLarge,
        "verdict_size",
    );
    assert_eq!(StepVerdict::read(&step.verdict()).unwrap(), original);
    for path in [
        run.manifest(),
        run.lock(),
        step.input(),
        step.verdict(),
        review.request(),
        review.verdict(),
    ] {
        assert_eq!(fs::metadata(path).unwrap().mode() & 0o7777, 0o600);
    }
    assert_eq!(fs::read_dir(run.run_dir()).unwrap().count(), 4);
    for path in [step.dir(), review.dir()] {
        assert_eq!(fs::read_dir(path).unwrap().count(), 2);
    }
}

#[test]
fn interruption_before_rename_keeps_old_file_and_cleans_temp() {
    let temp = tempdir().unwrap();
    let path = temp.path().join("manifest.json");
    fs::write(&path, MANIFEST).unwrap();
    let err = write_atomic(&path, |file| {
        file.write_all(b"{\"schema_version\":")?;
        assert_eq!(fs::read(&path)?, MANIFEST);
        Err(io::ErrorKind::Interrupted.into())
    })
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    assert_eq!(fs::read(&path).unwrap(), MANIFEST);
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
}

#[test]
fn atomic_replacement_does_not_write_through_links() {
    let temp = tempdir().unwrap();
    let file = temp.path().join("other");
    let dest = temp.path().join("verdict.json");
    fs::write(&file, STEP_VERDICT).unwrap();
    symlink(&file, &dest).unwrap();
    assert!(StepVerdict::read(&dest).is_err());
    write_atomic(&dest, |f| f.write_all(REVIEW_VERDICT)).unwrap();
    assert_eq!(fs::read(&file).unwrap(), STEP_VERDICT);
    assert_eq!(fs::read(&dest).unwrap(), REVIEW_VERDICT);
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 2);
}

#[test]
fn other_runs_cannot_supply_a_manifest_or_verdict() {
    let (_temp, run) = setup();
    let mut draft = StepVerdict::decode(STEP_VERDICT).unwrap();
    draft.run_id = strata_types::RunId::try_from("r-abcdefghij".to_owned()).unwrap();
    assert_eq!(
        run.write_step_verdict(&draft).unwrap_err().code,
        Code::InvalidInput
    );
    let original = run.read_manifest().unwrap();
    let changed = run.update_manifest(|m| {
        m.root = Manifest::decode(MANIFEST)?.root;
        Ok(())
    });
    assert_eq!(changed.unwrap_err().code, Code::InvalidInput);
    assert_eq!(run.read_manifest().unwrap(), original);
}

#[test]
fn failed_update_or_second_init_preserves_the_manifest() {
    let (_temp, run) = setup();
    let original = run.read_manifest().unwrap();
    assert_eq!(
        run.create_manifest(&original).unwrap_err().code,
        Code::Exists
    );
    let abort = run.update_manifest(|m| {
        m.steps.clear();
        Err::<(), _>(StrataError::new(Code::Conflict, "abort"))
    });
    assert_eq!(abort.unwrap_err().code, Code::Conflict);
    let invalid = run.update_manifest(|m| {
        m.steps[0].name = "../escape".into();
        Ok(())
    });
    assert_eq!(invalid.unwrap_err().code, Code::InvalidInput);
    assert_eq!(run.read_manifest().unwrap(), original);
    assert_eq!(fs::read_dir(run.run_dir()).unwrap().count(), 2);
}

#[test]
fn concurrent_read_modify_write_loses_no_updates() {
    let (_temp, run) = setup();
    const WRITERS: usize = 8;
    const UPDATES: usize = 4;
    let start = Barrier::new(WRITERS);
    thread::scope(|scope| {
        for _ in 0..WRITERS {
            scope.spawn(|| {
                start.wait();
                for _ in 0..UPDATES {
                    run.update_manifest(|m| {
                        let before = m.retention.keep_days;
                        thread::yield_now();
                        m.retention.keep_days = before + 1;
                        Ok(())
                    })
                    .unwrap();
                    run.read_manifest().unwrap();
                }
            });
        }
    });
    assert_eq!(
        run.read_manifest().unwrap().retention.keep_days,
        14 + (WRITERS * UPDATES) as u32
    );
    assert_eq!(fs::read_dir(run.run_dir()).unwrap().count(), 2);
}

#[test]
fn lock_timeout_is_busy_readers_never_wait_for_writers() {
    let (_temp, run) = setup();
    let held = lock_manifest(&run.lock(), Duration::ZERO).unwrap();
    let err = lock_manifest(&run.lock(), Duration::from_millis(25)).unwrap_err();
    assert_error(err, Code::Busy, "handoff_locked");
    run.read_manifest().unwrap();
    drop(held);
    run.update_manifest(|m| {
        m.ticket = None;
        // Probe independently while the closure holds the lock: only the
        // original is visible, and a second writer cannot enter.
        let err = lock_manifest(&run.lock(), Duration::ZERO).unwrap_err();
        assert_error(err, Code::Busy, "handoff_locked");
        assert!(run.read_manifest()?.ticket.is_some());
        Ok(())
    })
    .unwrap();
    assert!(run.read_manifest().unwrap().ticket.is_none());
}
