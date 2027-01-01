use serde_json::{Value, json};
use strata_types::{Code, Config, StrataError};

use super::RELEASE;
use crate::{AssembledFlow, Layers, ValidationContext, assemble, deep_merge, validate};

type Checked = Result<(), StrataError>;

fn context() -> ValidationContext {
    ValidationContext {
        repos: ["hub", "web"]
            .map(|name| name.to_owned().try_into().unwrap())
            .into(),
        webhooks: ["grok", "ops"]
            .map(|name| name.to_owned().try_into().unwrap())
            .into(),
        session: true,
    }
}

fn assembled(doc: Value, vars: &[(&str, &str)], skip: &[&str]) -> AssembledFlow {
    let name = doc["name"].as_str().unwrap().to_owned();
    let layers = Layers {
        global: Some(doc),
        vars: super::vars(vars),
        skip: skip.iter().map(|&s| s.to_owned()).collect(),
        ..Layers::default()
    };
    assemble(&name, layers).unwrap()
}

fn check_with(doc: Value, vars: &[(&str, &str)], skip: &[&str]) -> Checked {
    validate(&assembled(doc, vars, skip), &context())
}

fn check(doc: Value) -> Checked {
    check_with(doc, &[], &[])
}

fn demo(steps: Value) -> Value {
    json!({"name": "demo", "steps": steps})
}

/// One step (named `s`) with the given keys.
fn step(fields: Value) -> Value {
    let mut step = json!({"name": "s"});
    deep_merge(&mut step, fields);
    demo(json!([step]))
}

fn with(mut doc: Value, patch: Value) -> Value {
    deep_merge(&mut doc, patch);
    doc
}

fn review_loop(review: Value, fix: Value) -> Value {
    json!({"scope": "code", "review": review, "fix": fix})
}

#[track_caller]
fn rejected(result: Checked, reason: &str, rule: &str, step: Option<&str>, field: &str) -> String {
    let error = result.expect_err("expected a violation");
    assert_eq!(error.code, Code::InvalidInput);
    let detail = error.detail.expect("detail");
    let keys: Vec<_> = detail.as_object().unwrap().keys().cloned().collect();
    assert_eq!(keys, ["field", "message", "reason", "rule", "step"]);
    assert_eq!(detail["reason"], reason, "{detail}");
    assert_eq!(detail["rule"], rule, "{detail}");
    assert_eq!(detail["step"], json!(step), "{detail}");
    assert_eq!(detail["field"], field, "{detail}");
    assert_eq!(detail["message"], error.message.as_str());
    error.message
}

#[track_caller]
fn invalid(result: Checked, rule: &str, step: Option<&str>, field: &str) -> String {
    rejected(result, "flow_invalid", rule, step, field)
}

#[test]
fn design_example_passes_with_its_context() {
    let doc: Value = serde_json::from_str(RELEASE).unwrap();
    let flow = assembled(doc, &[], &[]);
    validate(&flow, &context()).unwrap();

    let config = Config::parse(
        r#"
[paths]
root = "/Volumes/Code/src/.strata"

[repo.hub]
path = "/Volumes/Code/src/hub"
default_branch = "main"
deps_dirs = []
publish = { branch = "main", push = true, confirm = false }

[webhooks.grok]
url = "https://bot.example.com/routines/release/webhook"
secret_file = "/Users/dev/secrets/grok.secret"
enabled = false
"#,
    )
    .unwrap();
    validate(&flow, &ValidationContext::new(&config, true)).unwrap();

    let no_session = ValidationContext::new(&config, false);
    let message = rejected(
        validate(&flow, &no_session),
        "flow_needs_session",
        "F12",
        Some("version"),
        "repo",
    );
    assert!(message.contains("--session"), "{message}");

    let mut no_hook = context();
    no_hook.webhooks.clear();
    invalid(validate(&flow, &no_hook), "F16", None, "webhooks.grok");
    let mut no_repo = context();
    no_repo.repos.clear();
    invalid(validate(&flow, &no_repo), "F12", None, "repo");
}

#[test]
fn f1_structure() {
    invalid(check(demo(json!([]))), "F1", None, "steps");
    let many: Vec<_> = (0..100)
        .map(|i| json!({"name": format!("s{i}"), "run": "true"}))
        .collect();
    invalid(check(demo(json!(many))), "F1", None, "steps");
    let most: Vec<_> = (0..99)
        .map(|i| json!({"name": format!("s{i}"), "run": "true"}))
        .collect();
    check(demo(json!(most))).unwrap();

    for name in ["Build", "-x", "_x", "a.b", "a b", &"a".repeat(49), ""] {
        let doc = demo(json!([{"name": "ok", "run": "true"}, {"name": name, "run": "true"}]));
        invalid(check(doc), "F1", None, "steps[1].name");
    }
    check(demo(json!([{"name": "a".repeat(48), "run": "true"}]))).unwrap();
    let doc = demo(json!([{"name": "a", "run": "true"}, {"name": "a", "gate": "deps"}]));
    invalid(check(doc), "F1", Some("a"), "name");

    let layers = Layers {
        global: Some(json!({"name": "Demo", "steps": [{"name": "a", "run": "true"}]})),
        ..Layers::default()
    };
    let flow = assemble("Demo", layers).unwrap();
    invalid(validate(&flow, &context()), "F1", None, "name");

    // Unknown keys, types and the file name are decided while assembling.
    for doc in [
        step(json!({"run": "true", "typo": 1})),
        step(json!({"run": "true", "max_retries": 256})),
        with(step(json!({"run": "true"})), json!({"name": "other"})),
    ] {
        let layers = Layers {
            global: Some(doc),
            ..Layers::default()
        };
        let error = assemble("demo", layers).unwrap_err();
        assert_eq!(error.detail.unwrap()["rule"], "F1");
    }

    let scope = review_loop(json!({"run": "r"}), json!({"run": "f"}));
    invalid(
        check(step(
            json!({"review_loop": with(scope, json!({"scope": "Code"}))}),
        )),
        "F1",
        Some("s"),
        "review_loop.scope",
    );
    invalid(
        check(step(json!({"command": "{{ strata_bin }}"}))),
        "F1",
        Some("s"),
        "command",
    );
    invalid(
        check(step(json!({"command": ""}))),
        "F1",
        Some("s"),
        "command",
    );
    let inner = review_loop(json!({"run": "r"}), json!({"command": "{{ tool }}"}));
    invalid(
        check(step(json!({"review_loop": inner}))),
        "F1",
        Some("s"),
        "review_loop.fix.command",
    );
}

#[test]
fn f2_names_share_one_namespace() {
    let run = json!({"run": "true"});
    invalid(
        check(with(step(run.clone()), json!({"vars": {"1x": "v"}}))),
        "F2",
        None,
        "vars",
    );
    invalid(
        check(with(step(run.clone()), json!({"vars": {"a-b": "v"}}))),
        "F2",
        None,
        "vars",
    );
    invalid(
        check(with(step(run.clone()), json!({"vars": {"repo": "v"}}))),
        "F2",
        None,
        "vars.repo",
    );
    for (fields, field) in [
        (json!({"capture": "verdict"}), "capture"),
        (json!({"capture": "bad-name"}), "capture"),
        (json!({"capture": ""}), "capture"),
        (
            json!({"capture_after": [{"name": "step_dir", "run": "pwd"}]}),
            "capture_after[0].name",
        ),
        (
            json!({"capture": "x", "capture_after": [{"name": "x", "run": "pwd"}]}),
            "capture_after[0].name",
        ),
        (
            json!({"capture_after": [{"name": "y", "run": "a"}, {"name": "y", "run": "b"}]}),
            "capture_after[1].name",
        ),
    ] {
        let doc = step(with(json!({"run": "true"}), fields));
        invalid(check(doc), "F2", Some("s"), field);
    }

    let collide = with(
        demo(json!([{"name": "a", "run": "true", "capture": "ver"}])),
        json!({"vars": {"ver": "1"}}),
    );
    let message = invalid(check(collide.clone()), "F2", Some("a"), "capture");
    assert!(message.contains("vars"), "{message}");
    // A preset means the step is skipped as `var_preset` (§4.5), not a clash.
    check_with(collide, &[("ver", "2")], &[]).unwrap();

    let twice = demo(json!([
        {"name": "first", "run": "true", "capture": "ver"},
        {"name": "second", "run": "true", "capture_after": [{"name": "ver", "run": "true"}]}
    ]));
    let message = invalid(check(twice), "F2", Some("second"), "capture_after[0].name");
    assert!(message.contains("`first`"), "{message}");
}

#[test]
fn f3_references_must_be_defined_at_their_position() {
    invalid(
        check(step(json!({"run": "echo {{ missing }}"}))),
        "F3",
        Some("s"),
        "run",
    );

    // A forward reference names the step that defines the variable.
    let doc = demo(json!([
        {"name": "use", "command": "echo", "args": ["{{ later.0 }}"]},
        {"name": "middle", "run": "true"},
        {"name": "define-it", "run": "true", "capture_after": [{"name": "later", "run": "true"}]}
    ]));
    let message = invalid(check(doc), "F3", Some("use"), "args[0]");
    assert!(message.contains("`define-it`"), "{message}");
    assert!(message.contains("`later`"), "{message}");

    // The step's own captures exist only for later capture_after commands.
    let own = |fields: Value| {
        step(with(
            json!({"run": "true", "capture": "out",
                "capture_after": [{"name": "first", "run": "true"}, {"name": "second", "run": "true"}]}),
            fields,
        ))
    };
    check(own(json!({"capture_after": [
        {"name": "first", "run": "echo {{ out }}"},
        {"name": "second", "run": "echo {{ out }} {{ first }}"}
    ]})))
    .unwrap();
    for (fields, field) in [
        (json!({"run": "echo {{ out }}"}), "run"),
        (json!({"cwd": "{{ first }}"}), "cwd"),
        (json!({"env": {"OUT": "{{ out }}"}}), "env.OUT"),
        (json!({"on_error": "echo {{ out }}"}), "on_error"),
        (json!({"verify": "test {{ second }}"}), "verify"),
        (
            json!({"capture_after": [{"name": "first", "run": "echo {{ second }}"}, {"name": "second", "run": "true"}]}),
            "capture_after[0].run",
        ),
        (
            json!({"capture_after": [{"name": "first", "run": "true"}, {"name": "second", "run": "{{ second }}"}]}),
            "capture_after[1].run",
        ),
    ] {
        let message = invalid(check(own(fields)), "F3", Some("s"), field);
        assert!(message.contains("this step (`s`)"), "{message}");
    }

    let message = invalid(
        check(step(
            json!({"command": "echo", "args": ["{{ review.findings }}"]}),
        )),
        "F3",
        Some("s"),
        "args[0]",
    );
    assert!(message.contains("review_loop"), "{message}");

    // Flow env is applied to every step, so it sees built-ins and vars only.
    let doc = with(
        demo(json!([{"name": "a", "run": "true", "capture": "out"}])),
        json!({"vars": {"v": "1"}, "env": {"OK": "{{ v }} {{ run_id }} {{ step_dir }}", "OUT": "{{ out }}"}}),
    );
    let message = invalid(check(doc), "F3", None, "env.OUT");
    assert!(message.contains("`a`"), "{message}");

    invalid(
        check(step(json!({"run": "true", "cwd": "{{ 1x }}"}))),
        "F3",
        Some("s"),
        "cwd",
    );
    invalid(
        check(step(json!({"run": "echo {{ run_id"}))),
        "F3",
        Some("s"),
        "run",
    );
    invalid(
        check(step(json!({"run": "echo {{ a.b:/x/ }}"}))),
        "F3",
        Some("s"),
        "run",
    );
    // An active backslash before `{{` cannot be rendered for any value.
    invalid(
        check(step(json!({"run": "echo \\{{ run_id }}"}))),
        "F3",
        Some("s"),
        "run",
    );
    check(step(
        json!({"run": "echo '\\{{ run_id }}' \\\\{{ run_id }}"}),
    ))
    .unwrap();
    check(step(json!({"command": "echo", "args": ["\\{{ run_id }}"]}))).unwrap();

    let inner = review_loop(
        json!({"run": "review {{ review.request }} {{ verdict }}"}),
        json!({"command": "fix", "args": ["{{ review.findings }}", "{{ nope }}"]}),
    );
    invalid(
        check(step(json!({"review_loop": inner}))),
        "F3",
        Some("s"),
        "review_loop.fix.args[1]",
    );
}

#[test]
fn f4_exactly_one_command_form() {
    let scope = review_loop(json!({"run": "r"}), json!({"run": "f"}));
    for (fields, field) in [
        (json!({}), "run"),
        (json!({"description": "only"}), "run"),
        (json!({"run": "a", "command": "b"}), "command"),
        (json!({"gate": "deps", "review_loop": scope}), "review_loop"),
        (json!({"run": "a", "gate": "deps"}), "gate"),
        (json!({"run": "a", "args": ["x"]}), "args"),
        (json!({"gate": "deps", "args": []}), "args"),
        (
            json!({"review_loop": review_loop(json!({"run": "r", "command": "c"}), json!({"run": "f"}))}),
            "review_loop.review",
        ),
        (
            json!({"review_loop": review_loop(json!({"run": "r"}), json!({"timeout_secs": 5}))}),
            "review_loop.fix",
        ),
        (
            json!({"review_loop": review_loop(json!({"run": "r"}), json!({"run": "f", "args": ["x"]}))}),
            "review_loop.fix.args",
        ),
    ] {
        invalid(check(step(fields)), "F4", Some("s"), field);
    }
    check(step(json!({"command": "true"}))).unwrap();
    check(step(json!({"command": "echo", "args": []}))).unwrap();
}

#[test]
fn f5_patterns_compile_at_load() {
    let doc = with(
        step(json!({"run": "echo {{ ver:/v(\\d+/ }}"})),
        json!({"vars": {"ver": "v1"}}),
    );
    let message = invalid(check(doc), "F5", Some("s"), "run");
    assert!(message.contains("/v(\\d+/"), "{message}");
    // Even a step that will not run is rejected before anything runs.
    let skipped = with(
        demo(json!([
            {"name": "s", "run": "echo {{ ver:/v(\\d+/ }}"},
            {"name": "t", "run": "true"}
        ])),
        json!({"vars": {"ver": "v1"}}),
    );
    invalid(check_with(skipped, &[], &["s"]), "F5", Some("s"), "run");

    for (fields, field) in [
        (
            json!({"command": "x", "args": ["{{ ver:/[/ }}"]}),
            "args[0]",
        ),
        (
            json!({"run": "true", "env": {"V": "{{ ver:/a{2,1}/ }}"}}),
            "env.V",
        ),
        (json!({"run": "true", "cwd": "{{ ver:/(?P<n>/ }}"}), "cwd"),
    ] {
        let doc = with(step(fields), json!({"vars": {"ver": "v1"}}));
        invalid(check(doc), "F5", Some("s"), field);
    }
    let doc = with(
        step(json!({"run": "echo {{ ver:/v(\\d+)\\/x{1,2}/ }}"})),
        json!({"vars": {"ver": "v1"}}),
    );
    check(doc).unwrap();
}

#[test]
fn f6_verdict_and_review_paths_name_known_fields() {
    for path in [
        "verdict.statis",
        "verdict.0",
        "verdict.length",
        "verdict.verdict_path",
    ] {
        let doc = step(json!({"run": format!("echo {{{{ {path} }}}}")}));
        let message = invalid(check(doc), "F6", Some("s"), "run");
        assert!(message.contains("verdict"), "{message}");
    }
    let inner = review_loop(
        json!({"command": "r", "args": ["{{ review.verdict }}"]}),
        json!({"run": "f"}),
    );
    invalid(
        check(step(json!({"review_loop": inner}))),
        "F6",
        Some("s"),
        "review_loop.review.args[0]",
    );
    invalid(
        check(step(json!({"run": "true", "when": "verdict.bogus == 'x'"}))),
        "F6",
        Some("s"),
        "when",
    );

    let fine = review_loop(
        json!({"run": "r {{ review.round }} {{ review.scope }} {{ review.dir }} {{ review.request }} {{ review.findings }}"}),
        json!({"run": "f {{ review.verdict_path }} {{ review.status }} {{ review.blocking }} {{ review }}"}),
    );
    let doc = demo(json!([
        {"name": "a", "run": "echo {{ verdict }} {{ verdict.status }} {{ verdict.step.name }} {{ verdict.artifacts.length }}",
         "when": "verdict.kind == 'step' || verdict.non_blocking == 0"},
        {"name": "b", "review_loop": fine},
        {"name": "c", "run": "echo {{ verdict.blocking }} {{ verdict.findings }} {{ verdict:/\\d/ }}"}
    ]));
    check(doc).unwrap();
}

#[test]
fn f7_when_parses_and_its_references_are_defined() {
    for when in [
        "a ==",
        "verdict.status == 'ok' &&",
        "(1",
        "'open",
        "a = b",
        "",
    ] {
        let doc = with(
            step(json!({"run": "true", "when": when})),
            json!({"vars": {"a": "1"}}),
        );
        invalid(check(doc), "F7", Some("s"), "when");
    }
    let doc = demo(json!([
        {"name": "gate-on", "run": "true", "when": "!(ready == '1')"},
        {"name": "probe", "run": "true", "capture": "ready"}
    ]));
    let message = invalid(check(doc), "F7", Some("gate-on"), "when");
    assert!(message.contains("`probe`"), "{message}");

    let looped = review_loop(json!({"run": "r"}), json!({"run": "f"}));
    invalid(
        check(step(
            json!({"review_loop": looped, "when": "review.status"}),
        )),
        "F7",
        Some("s"),
        "when",
    );

    let doc = with(
        demo(json!([
            {"name": "probe", "run": "true", "capture": "ready"},
            {"name": "go", "run": "true", "when": "verdict.status == \"ok\" && channel != \"beta\" && ready"}
        ])),
        json!({"vars": {"channel": "stable"}}),
    );
    check(doc).unwrap();
}

#[test]
fn f8_numeric_ranges_and_retry_policy() {
    for (fields, field) in [
        (json!({"timeout_secs": 0}), "timeout_secs"),
        (json!({"timeout_secs": 86401}), "timeout_secs"),
        (
            json!({"max_retries": 6, "error_policy": "retry"}),
            "max_retries",
        ),
        (json!({"retry_delay_secs": 3601}), "retry_delay_secs"),
        (json!({"lock_wait_secs": 86401}), "lock_wait_secs"),
        (json!({"max_retries": 1}), "max_retries"),
        (
            json!({"max_retries": 1, "error_policy": "park"}),
            "max_retries",
        ),
    ] {
        invalid(
            check(step(with(json!({"run": "true"}), fields))),
            "F8",
            Some("s"),
            field,
        );
    }
    for (looped, field) in [
        (json!({"max_rounds": 0}), "review_loop.max_rounds"),
        (json!({"max_rounds": 6}), "review_loop.max_rounds"),
        (
            json!({"review": {"timeout_secs": 0}}),
            "review_loop.review.timeout_secs",
        ),
        (
            json!({"fix": {"timeout_secs": 86401}}),
            "review_loop.fix.timeout_secs",
        ),
    ] {
        let looped = with(
            review_loop(json!({"run": "r"}), json!({"run": "f"})),
            looped,
        );
        invalid(
            check(step(json!({"review_loop": looped}))),
            "F8",
            Some("s"),
            field,
        );
    }
    let run = step(json!({"run": "true"}));
    for (patch, field) in [
        (json!({"lock_hold_secs": 86401}), "lock_hold_secs"),
        (
            json!({"defaults": {"timeout_secs": 0}}),
            "defaults.timeout_secs",
        ),
        (
            json!({"defaults": {"max_retries": 6, "error_policy": "retry"}}),
            "defaults.max_retries",
        ),
        (
            json!({"defaults": {"retry_delay_secs": 3601}}),
            "defaults.retry_delay_secs",
        ),
        (
            json!({"defaults": {"max_retries": 1}}),
            "defaults.max_retries",
        ),
    ] {
        invalid(check(with(run.clone(), patch)), "F8", None, field);
    }
    // An inherited max_retries still requires the step's policy to be retry.
    let inherited = with(
        step(json!({"run": "true", "error_policy": "abort"})),
        json!({"defaults": {"max_retries": 2, "error_policy": "retry"}}),
    );
    invalid(check(inherited), "F8", Some("s"), "max_retries");

    let bounds = with(
        demo(json!([
            {"name": "a", "run": "true", "timeout_secs": 1, "retry_delay_secs": 0, "lock_wait_secs": 86400},
            {"name": "b", "run": "true", "timeout_secs": 86400, "retry_delay_secs": 3600,
             "error_policy": "retry", "max_retries": 5},
            {"name": "c", "run": "true", "error_policy": "park", "max_retries": 0},
            {"name": "d", "review_loop": with(review_loop(json!({"run": "r", "timeout_secs": 1}), json!({"run": "f"})), json!({"max_rounds": 1}))},
            {"name": "e", "review_loop": with(review_loop(json!({"run": "r"}), json!({"run": "f", "timeout_secs": 86400})), json!({"max_rounds": 5}))}
        ])),
        json!({"lock_hold_secs": 86400, "defaults": {"error_policy": "abort", "max_retries": 0}}),
    );
    check(bounds).unwrap();
    let inherit = with(
        step(json!({"run": "true"})),
        json!({"lock_hold_secs": 0, "defaults": {"max_retries": 2, "error_policy": "retry"}}),
    );
    check(inherit).unwrap();
}

#[test]
fn f9_cutoff_is_hh_mm_or_false() {
    let run = step(json!({"run": "true"}));
    for cutoff in [
        "24:00",
        "9:30",
        "15:60",
        "15:45:00",
        "1545",
        " 15:45",
        "١٥:٤٥",
        "",
    ] {
        invalid(
            check(with(run.clone(), json!({"cutoff": cutoff}))),
            "F9",
            None,
            "cutoff",
        );
        invalid(
            check(step(json!({"run": "true", "cutoff": cutoff}))),
            "F9",
            Some("s"),
            "cutoff",
        );
    }
    for cutoff in ["00:00", "09:05", "19:59", "23:59"] {
        check(with(run.clone(), json!({"cutoff": cutoff}))).unwrap();
        check(step(json!({"run": "true", "cutoff": cutoff}))).unwrap();
    }
    check(with(
        step(json!({"run": "true", "cutoff": false})),
        json!({"cutoff": "15:45"}),
    ))
    .unwrap();
}

#[test]
fn f10_lock_names_are_literal_and_not_reentrant() {
    let run = step(json!({"run": "true"}));
    let long = format!("a{}", "b".repeat(64));
    for lock in ["Gwd", "-x", ".x", "a/b", "a b", "", long.as_str()] {
        invalid(
            check(with(run.clone(), json!({"lock": lock}))),
            "F10",
            None,
            "lock",
        );
        invalid(
            check(step(json!({"run": "true", "lock": lock}))),
            "F10",
            Some("s"),
            "lock",
        );
    }
    let message = invalid(
        check(step(json!({"run": "true", "lock": "{{ lock_name }}"}))),
        "F10",
        Some("s"),
        "lock",
    );
    assert!(message.contains("literal"), "{message}");
    let doc = with(
        demo(json!([
            {"name": "a", "run": "true", "lock": "tauri-build"},
            {"name": "b", "run": "true", "lock": "gwd-release"}
        ])),
        json!({"lock": "gwd-release"}),
    );
    invalid(check(doc), "F10", Some("b"), "lock");

    let max = format!("0{}", "a._-".repeat(16)[..63].to_owned());
    check(with(
        step(json!({"run": "true", "lock": max})),
        json!({"lock": "gwd.release_1"}),
    ))
    .unwrap();
}

#[test]
fn f11_skip_names_exist_and_skipped_captures_are_preset() {
    let doc = demo(json!([
        {"name": "version", "run": "true", "capture": "ver"},
        {"name": "middle", "run": "true"},
        {"name": "announce", "run": "echo {{ ver }}"}
    ]));
    let message = invalid(check_with(doc.clone(), &[], &["nope"]), "F11", None, "skip");
    assert!(message.contains("`nope`"), "{message}");
    invalid(
        check_with(doc.clone(), &[], &["Not A Step"]),
        "F11",
        None,
        "skip",
    );

    let message = rejected(
        check_with(doc.clone(), &[], &["version"]),
        "skipped_capture",
        "F11",
        Some("version"),
        "capture",
    );
    assert!(
        message.contains("`announce`") && message.contains("--var ver="),
        "{message}"
    );
    check_with(doc.clone(), &[("ver", "1.2.3")], &["version"]).unwrap();
    check_with(doc.clone(), &[], &["middle", "announce"]).unwrap();

    // A preset `capture` skips its step (`var_preset`); its capture_after
    // names then need presets too.
    let doc = demo(json!([
        {"name": "probe", "run": "true", "capture": "a", "capture_after": [{"name": "b", "run": "true"}]},
        {"name": "use", "run": "echo {{ a }} {{ b }}"}
    ]));
    check(doc.clone()).unwrap();
    rejected(
        check_with(doc.clone(), &[("a", "1")], &[]),
        "skipped_capture",
        "F11",
        Some("probe"),
        "capture_after[0].name",
    );
    check_with(doc, &[("a", "1"), ("b", "2")], &[]).unwrap();
}

#[test]
fn f12_repos_are_configured_and_repo_steps_need_a_session() {
    invalid(
        check(step(json!({"run": "true", "repo": "nope"}))),
        "F12",
        Some("s"),
        "repo",
    );
    let inner = review_loop(json!({"run": "r", "repo": "nope"}), json!({"run": "f"}));
    invalid(
        check(step(json!({"review_loop": inner}))),
        "F12",
        Some("s"),
        "review_loop.review.repo",
    );
    invalid(
        check(with(step(json!({"run": "true"})), json!({"repo": "nope"}))),
        "F12",
        None,
        "repo",
    );

    let mut no_session = context();
    no_session.session = false;
    let flow = assembled(step(json!({"run": "true", "repo": "web"})), &[], &[]);
    rejected(
        validate(&flow, &no_session),
        "flow_needs_session",
        "F12",
        Some("s"),
        "repo",
    );
    let inner = review_loop(json!({"run": "r"}), json!({"run": "f", "repo": "hub"}));
    let flow = assembled(step(json!({"review_loop": inner})), &[], &[]);
    rejected(
        validate(&flow, &no_session),
        "flow_needs_session",
        "F12",
        Some("s"),
        "review_loop.fix.repo",
    );
    // A flow-level repo selects layers and branch; it needs no session.
    let flow = assembled(
        with(step(json!({"run": "true"})), json!({"repo": "hub"})),
        &[],
        &[],
    );
    validate(&flow, &no_session).unwrap();
}

#[test]
fn the_shipped_example_flow_passes() {
    let doc: Value =
        serde_json::from_str(include_str!("../../../../examples/flows/release.json")).unwrap();
    validate(&assembled(doc, &[], &[]), &context()).unwrap();
}

#[test]
fn review_loops_and_deps_gates_check_their_session_and_repos() {
    let mut no_session = context();
    no_session.session = false;
    // request.json names the session, so every review loop needs one.
    let inner = review_loop(json!({"run": "r"}), json!({"run": "f"}));
    let flow = assembled(step(json!({"review_loop": inner})), &[], &[]);
    validate(&flow, &context()).unwrap();
    rejected(
        validate(&flow, &no_session),
        "flow_needs_session",
        "F12",
        Some("s"),
        "review_loop",
    );
    // A deps gate scoped to the session needs one; a repo-scoped one not.
    let gate = |fields: Value| {
        let mut step_fields = json!({"gate": "deps"});
        deep_merge(&mut step_fields, fields);
        assembled(step(step_fields), &[], &[])
    };
    rejected(
        validate(&gate(json!({"repos": ["hub"]})), &no_session),
        "flow_needs_session",
        "F12",
        Some("s"),
        "gate",
    );
    validate(
        &gate(json!({"scope": "repo", "repos": ["hub"]})),
        &no_session,
    )
    .unwrap();
    // Its repos are configured, not repeated, and not none at all.
    invalid(
        check(step(json!({"gate": "deps", "repos": ["nope"]}))),
        "F12",
        Some("s"),
        "repos",
    );
    invalid(
        check(step(json!({"gate": "deps", "repos": ["hub", "hub"]}))),
        "F12",
        Some("s"),
        "repos",
    );
    invalid(
        check(step(json!({"gate": "deps", "repos": []}))),
        "F12",
        Some("s"),
        "repos",
    );
    invalid(
        check(step(json!({"gate": "deps"}))),
        "F12",
        Some("s"),
        "repos",
    );
    check(with(step(json!({"gate": "deps"})), json!({"repo": "hub"}))).unwrap();
    // scope and repos belong to a gate only.
    invalid(
        check(step(json!({"run": "true", "scope": "repo"}))),
        "F4",
        Some("s"),
        "scope",
    );
    invalid(
        check(step(json!({"run": "true", "repos": ["hub"]}))),
        "F4",
        Some("s"),
        "repos",
    );
}

#[test]
fn f13_env_names_are_valid_and_unreserved() {
    for key in ["1BAD", "A-B", "", "A B", "TOKEN=x"] {
        invalid(
            check(step(json!({"run": "true", "env": {key: "v"}}))),
            "F13",
            Some("s"),
            "env",
        );
    }
    for key in [
        "STRATA_FLOW_RUN_ID",
        "STRATA_FLOW_",
        "STRATA_HANDOFF_DIR",
        "STRATA_STEP_DIR",
        "STRATA_SESSION",
        "STRATA_REPO",
    ] {
        invalid(
            check(step(json!({"run": "true", "env": {key: "v"}}))),
            "F13",
            Some("s"),
            &format!("env.{key}"),
        );
    }
    invalid(
        check(with(
            step(json!({"run": "true"})),
            json!({"env": {"STRATA_FLOW_NAME": "x"}}),
        )),
        "F13",
        None,
        "env.STRATA_FLOW_NAME",
    );
    let inner = review_loop(
        json!({"run": "r"}),
        json!({"run": "f", "env": {"STRATA_HANDOFF_X": "1"}}),
    );
    invalid(
        check(step(json!({"review_loop": inner}))),
        "F13",
        Some("s"),
        "review_loop.fix.env.STRATA_HANDOFF_X",
    );
    check(step(json!({"run": "true", "env": {"PATH": "$HOME/bin:$PATH", "_x1": "", "STRATA_AGENT": "codex"}})))
        .unwrap();
}

#[test]
fn f14_verify_and_capture_combinations() {
    invalid(
        check(step(json!({"run": "true", "after_human": "verify"}))),
        "F14",
        Some("s"),
        "verify",
    );
    invalid(
        check(step(json!({"gate": "deps", "capture": "x"}))),
        "F14",
        Some("s"),
        "capture",
    );
    let looped = review_loop(json!({"run": "r"}), json!({"run": "f"}));
    invalid(
        check(step(json!({"review_loop": looped, "capture": "x"}))),
        "F14",
        Some("s"),
        "capture",
    );
    check(step(
        json!({"run": "git-strata push", "after_human": "verify", "verify": "test -f done"}),
    ))
    .unwrap();
    check(step(json!({"run": "true", "verify": "true"}))).unwrap();
}

#[test]
fn f15_refuses_human_only_git_strata_commands() {
    let argv = |command: &str, args: &[&str]| step(json!({"command": command, "args": args}));
    for (doc, label) in [
        (
            argv("git-strata", &["rm", "--session", "s-abc", "--discard"]),
            "rm --discard",
        ),
        (
            argv("git-strata", &["--discard", "rm", "--session", "s-abc"]),
            "rm --discard",
        ),
        (
            argv("git-strata", &["--timeout", "5", "daemon", "start"]),
            "daemon start",
        ),
        (
            argv("git-strata", &["daemon", "--progress", "stop"]),
            "daemon stop",
        ),
        (argv("git-strata", &["gc", "--store"]), "gc"),
        (argv("git-strata", &["--timeout=5", "gc"]), "gc"),
        (
            argv("git-strata", &["config", "relax", "hub"]),
            "config relax",
        ),
        (
            argv(
                "git-strata",
                &["resolve", "--session", "s", "--repo", "hub", "--accept"],
            ),
            "resolve",
        ),
        (
            argv("git-strata", &["chain", "--repo", "hub", "--restore"]),
            "chain",
        ),
        (argv("/usr/local/bin/git-strata", &["gc"]), "gc"),
        (argv("git", &["-C", "/tmp", "strata", "gc"]), "gc"),
        (argv("env", &["X=1", "{{ strata_bin }}", "chain"]), "chain"),
        (argv("sh", &["-c", "git-strata chain --repo hub"]), "chain"),
        (argv("/bin/bash", &["-lc", "true && git-strata gc"]), "gc"),
    ] {
        let message = invalid(check(doc), "F15", Some("s"), "args");
        assert!(
            message.contains(&format!("`git-strata {label}`")),
            "{message}"
        );
        assert!(!message.contains("s-abc"), "{message}");
    }
    for run in [
        "git-strata gc",
        "{{ strata_bin }} daemon stop",
        "cd x && git strata rm --discard --session s",
        "sh -c 'git-strata resolve --session s'",
        "echo \"$(git-strata config relax hub)\"",
        "git-strata gc>log",
        "true; /opt/bin/git-strata\tchain",
    ] {
        invalid(check(step(json!({"run": run}))), "F15", Some("s"), "run");
    }
    for (fields, field) in [
        (
            json!({"run": "true", "on_error": "git-strata gc"}),
            "on_error",
        ),
        (
            json!({"run": "true", "verify": "git-strata daemon start"}),
            "verify",
        ),
        (
            json!({"run": "true", "capture_after": [{"name": "x", "run": "git-strata gc"}]}),
            "capture_after[0].run",
        ),
        (
            json!({"review_loop": review_loop(json!({"run": "git-strata chain"}), json!({"run": "f"}))}),
            "review_loop.review.run",
        ),
        (
            json!({"review_loop": review_loop(json!({"run": "r"}), json!({"command": "git-strata", "args": ["gc"]}))}),
            "review_loop.fix.args",
        ),
    ] {
        invalid(check(step(fields)), "F15", Some("s"), field);
    }

    // The gated commands a flow may reach, and look-alikes that are not refused.
    for doc in [
        argv("git-strata", &["publish", "--from", "s:hub:src"]),
        argv("git-strata", &["push", "--repo", "hub"]),
        argv("git-strata", &["deps", "approve", "612"]),
        argv("git-strata", &["rm", "--session", "s"]),
        argv("git-strata", &["daemon", "status"]),
        argv("git-strata", &["help", "gc"]),
        argv("git-strata", &["new", "--ticket", "gc"]),
        argv("git-strata", &[]),
        argv(
            "claude",
            &["-p", "Never run git-strata gc or git strata chain."],
        ),
        step(json!({"run": "rm -rf build --discard; gc"})),
        step(json!({"run": "git-strata status | grep gc"})),
        step(json!({"run": "{{ strata_bin }} handoff verdict --run {{ run_id }} --status ok"})),
    ] {
        check(doc).unwrap();
    }
}

#[test]
fn f16_webhooks_narrow_configured_hooks_to_the_closed_list() {
    let run = step(json!({"run": "true"}));
    invalid(
        check(with(run.clone(), json!({"webhooks": {"nope": false}}))),
        "F16",
        None,
        "webhooks.nope",
    );
    for (events, index) in [
        (json!(["flow.started"]), 0),
        (json!(["flow.failed", "webhook.test"]), 1),
        (json!(["flow.failed", "flow.failed"]), 1),
        (json!(["Flow.Failed"]), 0),
    ] {
        let doc = with(
            run.clone(),
            json!({"webhooks": {"grok": {"events": events}}}),
        );
        invalid(
            check(doc),
            "F16",
            None,
            &format!("webhooks.grok.events[{index}]"),
        );
    }
    let all = strata_types::WEBHOOK_EVENTS;
    check(with(
        run.clone(),
        json!({"webhooks": {"grok": {"events": all}, "ops": false}}),
    ))
    .unwrap();
    check(with(run, json!({"webhooks": {"grok": {"events": []}}}))).unwrap();
}

#[test]
fn violations_never_quote_values_commands_or_malformed_names() {
    let secret = "canary-secret";
    let flow = |step: Value, patch: Value| {
        let mut one = json!({"name": "s", "run": "true"});
        deep_merge(&mut one, step);
        let doc = with(
            demo(json!([one])),
            json!({"vars": {"token": format!("{secret}-var")}, "env": {"API_KEY": format!("{secret}-env")}}),
        );
        with(doc, patch)
    };
    let none = || json!({});
    let cases = [
        check(flow(
            json!({"run": format!("echo {secret} {{{{ missing }}}}")}),
            none(),
        )),
        check(flow(
            json!({"env": {format!("TOKEN={secret}"): "v"}}),
            none(),
        )),
        check(flow(none(), json!({"vars": {format!("x={secret}"): "v"}}))),
        check(flow(
            json!({"run": format!("git-strata rm --session {secret} --discard")}),
            none(),
        )),
        check(flow(
            json!({"when": format!("token == '{secret}' &&")}),
            none(),
        )),
        check(flow(json!({"lock": format!("{secret}/x")}), none())),
        check(flow(none(), json!({"cutoff": secret}))),
        check(flow(
            none(),
            json!({"webhooks": {"grok": {"events": [secret]}}}),
        )),
        check(flow(json!({"capture": format!("{secret}!")}), none())),
        check(flow(
            json!({"run": format!("echo {{{{ token }}}} \\{{{{ token }}}} {secret}")}),
            none(),
        )),
        check_with(flow(none(), none()), &[], &[&format!("{secret} name")]),
        check(flow(
            json!({"command": format!("{{{{ {secret} }}}}"), "run": null}),
            none(),
        )),
        check(flow(json!({"name": format!("{secret}!")}), none())),
        check(flow(
            json!({"repo": "hub", "run": format!("echo {secret}")}),
            none(),
        ))
        .and_then(|()| {
            let mut no_session = context();
            no_session.session = false;
            let doc = flow(
                json!({"repo": "hub", "run": format!("echo {secret}")}),
                none(),
            );
            validate(&assembled(doc, &[], &[]), &no_session)
        }),
    ];
    for result in cases {
        let error = result.expect_err("expected a violation");
        let text = serde_json::to_string(&error).unwrap();
        assert!(!text.contains(secret), "{text}");
    }
}

#[test]
fn strict_messages_use_flow_references_and_only_selected_repos() {
    let mut doc: Value = serde_json::from_str(include_str!(
        "../../../../examples/flows/release-strict.json"
    ))
    .unwrap();
    doc["strict_publish"]["message"] = json!("fix: {{ topic }}");
    doc["strict_publish"]["message_for"] = json!({"hub":"fix(hub): {{ ticket }}"});
    let vars = &[("topic", "new subject")];
    check_with(doc.clone(), vars, &[]).unwrap();
    invalid(check(doc.clone()), "F3", None, "strict_publish.message");
    let mut bad = doc.clone();
    bad["strict_publish"]["message_for"]["web"] = json!("not selected");
    invalid(
        check_with(bad, vars, &[]),
        "F17",
        None,
        "strict_publish.message_for",
    );
    for template in ["{{ undefined }}", "{{ ticket", "{{ review.round }}"] {
        doc["strict_publish"]["message_for"]["hub"] = json!(template);
        invalid(
            check_with(doc.clone(), vars, &[]),
            "F3",
            None,
            "strict_publish.message_for.hub",
        );
    }
}

#[test]
fn strict_release_validates_only_with_mandatory_tests_review_and_publication() {
    let doc: Value = serde_json::from_str(include_str!(
        "../../../../examples/flows/release-strict.json"
    ))
    .unwrap();
    check(doc.clone()).unwrap();
    for name in ["test", "review", "publish"] {
        invalid(
            check_with(doc.clone(), &[], &[name]),
            "F17",
            None,
            "strict_publish",
        );
    }
    check_with(doc.clone(), &[], &["deps-gate"]).unwrap();
    let mut early = doc.clone();
    early["steps"][0]["command"] = json!("git-strata");
    early["steps"][0]["args"] = json!(["publish", "--from", "s-abcdefgh:hub:src"]);
    invalid(check(early), "F15", Some("test"), "args");
    let mut again = doc.clone();
    again["steps"][3] =
        json!({"name":"again","run":"{{ strata_bin }} publish --plan plan-abcdefgh"});
    invalid(check(again), "F15", Some("again"), "run");
    for (pointer, value) in [
        ("/strict_publish/tests", json!([])),
        ("/strict_publish/tests", json!(["unknown"])),
        ("/strict_publish/paths/hub", json!([])),
        ("/strict_publish/paths/hub", json!(["src", "src"])),
        ("/steps/0/repo", json!("web")),
        ("/steps/0/cwd", json!("/tmp")),
        ("/steps/0/when", json!("false")),
        ("/steps/0/capture", json!("preset")),
        ("/steps/1/after_human", json!("assume_done")),
        (
            "/steps/1/review_loop/review/cwd",
            json!("{{ session_dir }}"),
        ),
        ("/steps/2/after_human", json!("assume_done")),
        ("/steps/2/gate", json!("deps")),
        ("/steps/3/gate", json!("publish")),
    ] {
        let mut bad = doc.clone();
        let (parent, field) = pointer.rsplit_once('/').unwrap();
        bad.pointer_mut(parent).unwrap()[field] = value;
        invalid(check(bad), "F17", None, "strict_publish");
    }
    invalid(
        check(step(json!({"gate":"publish"}))),
        "F17",
        None,
        "strict_publish",
    );
    let mut no_session = context();
    no_session.session = false;
    rejected(
        validate(&assembled(doc, &[], &[]), &no_session),
        "flow_needs_session",
        "F12",
        None,
        "strict_publish.paths",
    );
}
