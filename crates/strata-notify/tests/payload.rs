use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use strata_notify::{ActionRequired, Body, EventFields, VerdictBrief, build};
use strata_types::{
    Code, FlowDiagnostics, FlowError, SessionId, WEBHOOK_EVENT_TEST, WEBHOOK_EVENTS, serde_rfc3339,
};

fn example() -> EventFields {
    EventFields {
        event: "flow.waiting_human".into(),
        event_id: "r-k3q7xm2abc.4".into(),
        timestamp: serde_rfc3339::parse("2026-12-18T21:41:07.999Z").unwrap(),
        run_id: Some("r-k3q7xm2abc".into()),
        flow: Some("release".into()),
        session: Some(SessionId::try_from("s-zdlxo47f".to_owned()).unwrap()),
        ticket: Some("10033".into()),
        step: Some("06-deps-gate".into()),
        status: Some("waiting_human".into()),
        reason: Some("deps_pending".into()),
        action_required: Some(ActionRequired {
            gate: Some("deps_approve".into()),
            command: Some("git-strata deps approve 612".into()),
            resume: Some("git-strata flow resume r-k3q7xm2abc".into()),
            see: None,
        }),
        verdict: None,
        handoff_manifest: Some("/Users/dev/.strata/handoff/r-k3q7xm2abc/manifest.json".into()),
        summary: Some("hub: dependency proposal 612 is pending approval".into()),
        diagnostics: None,
        proposal: None,
    }
}

fn review() -> VerdictBrief {
    VerdictBrief {
        kind: "review".into(),
        status: "blocked".into(),
        round: Some(2),
        scope: Some("code".into()),
        blocking: Some(3),
        summary: Some("blocked".into()),
        path: "reviews/r2-code/verdict.json".into(),
    }
}

fn checked(body: &Body) -> Value {
    assert!(body.json.len() <= 4095);
    let value: Value = serde_json::from_slice(body.json.as_bytes()).unwrap();
    if body.clipped.is_empty() {
        assert!(value.get("truncated").is_none());
    } else {
        assert_eq!(value["truncated"], json!(body.clipped));
    }
    value
}

#[test]
fn design_example_is_byte_exact() {
    // The literal compact JSON in §2.4 is 555 bytes, not 611 as captioned.
    let expected = r#"{"schema_version":1,"event":"flow.waiting_human","event_id":"r-k3q7xm2abc.4","timestamp":"2026-12-18T21:41:07Z","run_id":"r-k3q7xm2abc","flow":"release","session":"s-zdlxo47f","ticket":"10033","step":"06-deps-gate","status":"waiting_human","reason":"deps_pending","action_required":{"gate":"deps_approve","command":"git-strata deps approve 612","resume":"git-strata flow resume r-k3q7xm2abc","see":null},"verdict":null,"handoff_manifest":"/Users/dev/.strata/handoff/r-k3q7xm2abc/manifest.json","summary":"hub: dependency proposal 612 is pending approval"}"#;
    let body = build(&example()).unwrap();
    assert_eq!(body.json, expected);
    assert!(body.clipped.is_empty());
}

#[test]
fn failure_diagnostics_are_optional_redacted_and_limited_to_stop_events() {
    let mut fields = example();
    let old = build(&fields).unwrap().json;
    fields.diagnostics = Some(FlowDiagnostics {
        step_reason: Some("exit_status".into()),
        signal: Some(15),
        log_path: Some("/unrelated/run.log".into()),
        error: Some(FlowError {
            code: "InvalidInput".into(),
            reason: Some("invalid_value".into()),
            message: Some(
                concat!(
                    "\x1b[31mBad input\x1b[0m\n--password 'two words'\n",
                    "https://user:fake@host/private\nAuthorization: Bearer hidden\n",
                    "ghp_private\n--auth=named-canary\n[ghp_in_brackets]\n",
                    "curl -u account:example-value\nAfter error"
                )
                .into(),
            ),
        }),
        ..Default::default()
    });
    assert_eq!(build(&fields).unwrap().json, old);
    for event in ["flow.parked", "flow.failed"] {
        fields.event = event.into();
        let body = build(&fields).unwrap();
        let v = checked(&body);
        assert_eq!(v["schema_version"], 1);
        assert_eq!(v["signal"], 15);
        assert_eq!(v["step_reason"], "exit_status");
        assert_eq!(v["error"]["reason"], "invalid_value");
        assert!(
            v["error"]["message"]
                .as_str()
                .unwrap()
                .starts_with("Bad input")
        );
        for hidden in [
            "two",
            "words",
            "fake",
            "hidden",
            "private",
            "unrelated",
            "named-canary",
            "in_brackets",
            "example-value",
            "\\u001b",
        ] {
            assert!(!body.json.contains(hidden), "{hidden}: {}", body.json);
        }
        for key in [
            "log_path",
            "exit_code",
            "plan_id",
            "changed_paths",
            "diagnostics",
        ] {
            assert!(v.get(key).is_none(), "{v}");
        }
        assert_eq!(body.clipped, ["log_path"]);
    }
}

#[test]
fn stopped_events_mask_credential_shaped_labels_and_paths_before_clipping() {
    let mut fields = example();
    fields.event = "flow.failed".into();
    fields.summary = Some("step 01-test failed (InvalidInput / ghp_summary_canary)".into());
    fields.diagnostics = Some(FlowDiagnostics {
        step_reason: Some("exit_status".into()),
        changed_paths: vec![
            "src/tool/token.ts".into(),
            "src/tool/--token path-canary".into(),
        ],
        error: Some(FlowError {
            code: "InvalidInput".into(),
            reason: Some("ghp_reason_canary".into()),
            message: Some(
                "bad input\n--password\n  value-canary\n+ curl -u short-canary\nfinal diagnostic"
                    .into(),
            ),
        }),
        ..Default::default()
    });
    let body = build(&fields).unwrap();
    assert!(!body.json.contains("canary"), "{}", body.json);
    let v = checked(&body);
    assert_eq!(
        v["changed_paths"],
        json!(["src/tool/token.ts", "[redacted]"])
    );
    assert_eq!(v["step_reason"], "exit_status");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("final diagnostic")
    );
}

#[test]
fn stopped_events_mask_run_reasons_and_verdict_summaries_before_joining_lines() {
    let mut fields = example();
    fields.reason = Some("ghp_run_canary".into());
    fields.summary = Some("PASSWORD=\"summary-canary\ncontinued-canary\"\nuseful summary".into());
    fields.verdict = Some(VerdictBrief {
        summary: Some("Authorization: Bearer verdict-canary\nuseful verdict".into()),
        ..review()
    });
    for event in ["flow.failed", "flow.parked"] {
        fields.event = event.into();
        let body = build(&fields).unwrap();
        let value = checked(&body);
        assert!(!body.json.contains("canary"), "{}", body.json);
        assert_eq!(value["summary"], "[redacted] [redacted] useful summary");
        assert_eq!(value["verdict"]["summary"], "[redacted] useful verdict");
    }
}

#[test]
fn maximum_stop_fields_still_fit_the_signed_body() {
    let mut fields = large(900);
    fields.event = "flow.parked".into();
    fields.event_id = "e".repeat(64);
    fields.flow = Some("f".repeat(48));
    fields.step = Some(format!("01-{}", "s".repeat(48)));
    fields.reason = Some("\"".repeat(256));
    fields.ticket = Some("\0".repeat(128));
    fields.action_required.as_mut().unwrap().see =
        Some("git-strata flow status r-k3q7xm2abc".into());
    fields.diagnostics = Some(FlowDiagnostics {
        step_reason: Some("a".repeat(64)),
        exit_code: Some(i32::MAX),
        changed_paths: vec!["\\".repeat(4096); 20],
        changed_path_count: Some(usize::MAX),
        plan_id: Some("plan-abcdefgh".to_owned().try_into().unwrap()),
        error: Some(FlowError {
            code: "InvalidInput".into(),
            reason: Some("r".repeat(64)),
            message: Some("\"".repeat(1024)),
        }),
        ..Default::default()
    });
    let body = build(&fields).unwrap();
    let v = checked(&body);
    assert_eq!(v["event_id"], fields.event_id);
    assert_eq!(v["exit_code"], i32::MAX);
    assert_eq!(v["error"]["code"], "InvalidInput");
    assert_eq!(v["plan_id"], "plan-abcdefgh");
    assert_eq!(build(&fields).unwrap().json, body.json);
}

#[test]
fn the_body_budget_includes_mask_expansion_and_json_escaping() {
    let mut fields = large(700);
    fields.event = "flow.failed".into();
    fields.diagnostics = Some(FlowDiagnostics {
        step_reason: Some("publish_failed".into()),
        exit_code: Some(23),
        changed_paths: vec!["A=b".into(); 20],
        changed_path_count: Some(20),
        error: Some(FlowError {
            code: "CheckFailed".into(),
            reason: None,
            message: Some(format!("{}{}", "A=b\n".repeat(220), "\"".repeat(40))),
        }),
        ..Default::default()
    });
    let body = build(&fields).unwrap();
    let value = checked(&body);
    assert_eq!(value["exit_code"], 23);
    assert_eq!(value["error"]["code"], "CheckFailed");
    assert!(!body.json.contains("A=b"));
    assert_eq!(
        body.clipped
            .iter()
            .filter(|&&key| key == "error.message")
            .count(),
        1
    );
    assert_eq!(build(&fields).unwrap().json, body.json);
}

#[test]
fn failure_paths_and_messages_fit_even_after_json_escaping() {
    let mut fields = large(450);
    fields.event = "flow.parked".into();
    fields.diagnostics = Some(FlowDiagnostics {
        step_reason: Some("candidate_changed".into()),
        exit_code: Some(2),
        plan_id: Some("plan-abcdefgh".to_owned().try_into().unwrap()),
        changed_paths: (0..35)
            .map(|n| format!("{n}-{}", "🦀\\\"".repeat(100)))
            .collect(),
        changed_path_count: Some(35),
        error: Some(FlowError {
            code: "Drift".into(),
            reason: Some("candidate_changed".into()),
            message: Some("文\\\"".repeat(500)),
        }),
        ..Default::default()
    });
    let body = build(&fields).unwrap();
    let v = checked(&body);
    assert_eq!(v["changed_path_count"], 35);
    assert_eq!(v["step_reason"], "candidate_changed");
    assert_eq!(v["exit_code"], 2);
    assert_eq!(v["plan_id"], "plan-abcdefgh");
    assert!(v["error"]["message"].as_str().unwrap().len() <= 1024);
    for key in ["changed_paths", "error.message"] {
        assert_eq!(body.clipped.iter().filter(|&&k| k == key).count(), 1);
    }
    assert_eq!(build(&fields).unwrap().json, body.json);
    let mut normal = example();
    normal.event = "flow.failed".into();
    normal.diagnostics = Some(FlowDiagnostics {
        changed_paths: (0..25).map(|n| format!("src/tool/{n}")).collect(),
        changed_path_count: Some(25),
        ..Default::default()
    });
    let body = build(&normal).unwrap();
    let v = checked(&body);
    assert_eq!(v["changed_paths"].as_array().unwrap().len(), 20);
    assert_eq!(v["changed_paths"][19], "src/tool/19");
    assert_eq!(body.clipped, ["changed_paths"]);
}

#[test]
fn absent_fields_stay_null_including_for_test_events() {
    let fields = EventFields {
        event: WEBHOOK_EVENT_TEST.into(),
        event_id: "evt-test".into(),
        timestamp: SystemTime::UNIX_EPOCH,
        run_id: None,
        flow: None,
        session: None,
        ticket: None,
        step: None,
        status: None,
        reason: None,
        action_required: None,
        verdict: None,
        handoff_manifest: None,
        summary: None,
        diagnostics: None,
        proposal: None,
    };
    let body = build(&fields).unwrap();
    assert_eq!(
        body.json,
        r#"{"schema_version":1,"event":"webhook.test","event_id":"evt-test","timestamp":"1970-01-01T00:00:00Z","run_id":null,"flow":null,"session":null,"ticket":null,"step":null,"status":null,"reason":null,"action_required":null,"verdict":null,"handoff_manifest":null,"summary":null}"#
    );
    assert!(body.clipped.is_empty());
}

#[test]
fn cleans_only_display_text_and_keeps_verdict_key_order() {
    let dirty = "  \x1b[1;32mOK\x1b[0m\n\t \x1b]8;;https://example.invalid\x07link\x1b]8;;\x1b\\\x00\r\u{9b}0m文\x7f ";
    let mut fields = example();
    fields.ticket = Some("  123 \t".into());
    fields.reason = Some(dirty.into());
    fields.summary = Some(dirty.into());
    fields.verdict = Some(VerdictBrief {
        summary: Some(dirty.into()),
        ..review()
    });
    let body = build(&fields).unwrap();
    let result = checked(&body);
    assert!(body.clipped.is_empty());
    assert_eq!(result["summary"], "OK link 文");
    assert_eq!(result["reason"], "OK link 文");
    assert_eq!(result["ticket"], "  123 \t");
    assert!(body.json.contains(r#""verdict":{"kind":"review","status":"blocked","round":2,"scope":"code","blocking":3,"summary":"OK link 文","path":"reviews/r2-code/verdict.json"}"#));
}

#[test]
fn budgets_include_ellipsis_and_back_up_to_utf8_boundaries() {
    let mut fields = example();
    fields.summary = Some("🦀".repeat(257));
    fields.reason = Some("x".repeat(257));
    fields.verdict = Some(VerdictBrief {
        summary: Some("文".repeat(86)),
        ..review()
    });
    fields.ticket = Some("π".repeat(65));
    let body = build(&fields).unwrap();
    assert_eq!(
        body.clipped,
        ["summary", "reason", "verdict.summary", "ticket"]
    );
    let v = checked(&body);
    assert_eq!(v["summary"], "🦀".repeat(255) + "…");
    assert_eq!(v["reason"], "x".repeat(253) + "…");
    assert_eq!(v["verdict"]["summary"], "文".repeat(84) + "…");
    assert_eq!(v["ticket"], "π".repeat(62) + "…");
}

fn manifest(bytes: usize) -> String {
    let suffix = "/handoff/r-k3q7xm2abc/manifest.json";
    format!("/{}{suffix}", "m".repeat(bytes - 1 - suffix.len()))
}

#[test]
fn commands_and_manifest_are_whole_or_null_by_escaped_size() {
    let mut fields = example();
    let command = "\"".repeat(384);
    let resume = "\\".repeat(384);
    let path = manifest(1099).replacen('m', "\"", 1);
    fields.action_required = Some(ActionRequired {
        command: Some(command.clone()),
        resume: Some(resume.clone()),
        ..Default::default()
    });
    fields.handoff_manifest = Some(path.clone());
    let body = build(&fields).unwrap();
    let v = checked(&body);
    assert!(body.clipped.is_empty());
    assert_eq!(v["action_required"]["command"], command);
    assert_eq!(v["action_required"]["resume"], resume);
    assert_eq!(v["handoff_manifest"], path);

    fields.action_required.as_mut().unwrap().command = Some(command + "!");
    let body = build(&fields).unwrap();
    let v = checked(&body);
    assert_eq!(body.clipped, ["action_required.command"]);
    assert!(v["action_required"]["command"].is_null());
    assert_eq!(v["action_required"]["resume"], resume);
    assert_eq!(
        v["action_required"]["see"],
        "git-strata flow status r-k3q7xm2abc"
    );

    fields.action_required.as_mut().unwrap().resume = Some(resume + "!");
    fields.handoff_manifest = Some(path.replacen('m', "\\", 1));
    let body = build(&fields).unwrap();
    assert_eq!(
        body.clipped,
        [
            "action_required.command",
            "action_required.resume",
            "handoff_manifest"
        ]
    );
    let v = checked(&body);
    assert!(v["action_required"]["resume"].is_null());
    assert!(v["handoff_manifest"].is_null());

    // Script events have no run to resume. Never invent a status command.
    fields.run_id = None;
    fields.handoff_manifest = None;
    let v = checked(&build(&fields).unwrap());
    assert!(v["action_required"]["see"].is_null());
}

fn large(path_bytes: usize) -> EventFields {
    let mut fields = example();
    fields.action_required.as_mut().unwrap().command = Some("a".repeat(768));
    fields.action_required.as_mut().unwrap().resume = Some("b".repeat(768));
    fields.handoff_manifest = Some(manifest(1100));
    fields.reason = Some("r".repeat(256));
    fields.ticket = Some("t".repeat(128));
    fields.summary = Some("s".repeat(1024));
    fields.verdict = Some(VerdictBrief {
        path: "p".repeat(path_bytes),
        summary: Some("v".repeat(256)),
        ..review()
    });
    fields
}

#[test]
fn shrink_stops_at_first_fit_including_truncated_metadata() {
    // With 71 bytes for the path the 256-byte summary fits exactly. One
    // extra byte forces another halving, not a partial command or verdict.
    for (path, budget) in [(71, 256), (72, 128)] {
        let fields = large(path);
        let body = build(&fields).unwrap();
        assert_eq!(build(&fields).unwrap().json, body.json);
        if path == 71 {
            assert_eq!(body.json.len(), 4095);
        }
        assert_eq!(body.clipped, ["summary"]);
        let v = checked(&body);
        assert_eq!(v["summary"], "s".repeat(budget - 3) + "…");
        assert_eq!(v["verdict"]["round"], 2);
    }
    for (path, reason_bytes) in [(500, 256), (700, 64), (900, 64)] {
        let fields = large(path);
        let body = build(&fields).unwrap();
        let v = checked(&body);
        assert!(v["summary"].is_null());
        assert_eq!(v["reason"].as_str().unwrap().len(), reason_bytes);
        assert_eq!(v["ticket"], "t".repeat(128));
        if path == 500 {
            assert_eq!(body.clipped, ["summary", "verdict"]);
        } else {
            assert_eq!(body.clipped, ["summary", "verdict", "reason"]);
        }
        if path == 900 {
            assert!(v["verdict"].is_null());
        } else {
            assert_eq!(
                v["verdict"],
                json!({"kind":"review", "status":"blocked", "path":"p".repeat(path)})
            );
        }
    }
    let mut fields = large(900);
    fields.event_id = "e".repeat(64);
    fields.flow = Some("f".repeat(48));
    fields.step = Some(format!("01-{}", "s".repeat(48)));
    fields.action_required.as_mut().unwrap().see =
        Some("git-strata flow status r-k3q7xm2abc".into());
    fields.reason = Some("\"".repeat(256));
    fields.ticket = Some("\0".repeat(128)); // each byte expands to six in JSON
    let body = build(&fields).unwrap();
    assert_eq!(body.clipped, ["summary", "verdict", "reason", "ticket"]);
    let v = checked(&body);
    assert!(v["ticket"].is_null() && v["verdict"].is_null());
}

#[test]
fn mixed_unicode_escapes_and_controls_stay_bounded_and_repeatable() {
    // Reproducible xorshift sequence, no extra dependency or flaky seed.
    let mut seed = 0x5734_ab29_u32;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as usize
    };
    let alphabet = [
        'a', '文', '🦀', 'π', '"', '\\', '\n', '\t', '\0', '\x7f', ' ',
    ];
    let mut text = |max| -> String {
        (0..next() % max)
            .map(|_| alphabet[next() % alphabet.len()])
            .collect()
    };
    for _ in 0..128 {
        let mut fields = large(500);
        fields.summary = Some(text(3000));
        fields.reason = Some(text(400));
        fields.verdict.as_mut().unwrap().summary = Some(text(400));
        fields.ticket = Some(text(200));
        let command = text(400);
        fields.action_required.as_mut().unwrap().command = Some(command.clone());
        let body = build(&fields).unwrap();
        let v = checked(&body);
        let sent = &v["action_required"]["command"];
        assert!(sent.is_null() || sent == &command);
        assert_eq!(build(&fields).unwrap().json, body.json);
    }
}

#[test]
fn rejects_unknown_event_invalid_ids_and_unshrinkable_bodies() {
    let mut fields = example();
    for event in WEBHOOK_EVENTS {
        fields.event = (*event).into();
        build(&fields).unwrap();
    }
    fields.event = "flow.started".into();
    let err = build(&fields).err().unwrap();
    assert_eq!(err.code, Code::InvalidInput);
    assert_eq!(err.detail.unwrap()["reason"], "webhook_event");
    for id in ["short", "evt-1234\n", &"a".repeat(65)] {
        let fields = EventFields {
            event_id: id.into(),
            ..example()
        };
        assert_eq!(
            build(&fields).err().unwrap().detail.unwrap()["reason"],
            "webhook_event_id"
        );
    }
    fields = example();
    fields.run_id = Some("r-k3q7xm2abc;echo".into());
    assert_eq!(
        build(&fields).err().unwrap().detail.unwrap()["reason"],
        "webhook_run_id"
    );
    fields = example();
    fields.flow = Some("-release".into());
    assert_eq!(
        build(&fields).err().unwrap().detail.unwrap()["reason"],
        "webhook_flow"
    );
    fields = example();
    fields.step = Some("00-setup".into());
    assert_eq!(
        build(&fields).err().unwrap().detail.unwrap()["reason"],
        "webhook_step"
    );
    fields = example();
    fields.timestamp = SystemTime::UNIX_EPOCH - Duration::from_secs(1);
    assert!(build(&fields).is_err());
    fields = example();
    fields.status = Some("x".repeat(4096));
    assert_eq!(build(&fields).err().unwrap().code, Code::Corrupt);
}
