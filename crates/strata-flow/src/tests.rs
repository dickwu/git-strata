mod cancel;
mod detached;
mod exec;
mod fixture;
mod prewait;
mod queue;
mod review_gate;
mod run;
mod runner;
mod sanitize;
mod state;
mod template;
mod validate;
mod when;

use std::collections::BTreeMap;

use serde_json::{Value, json};
use strata_types::Code;

use super::*;

fn vars(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|&(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

#[test]
fn recursive_objects_and_null_deletions() {
    let mut base = json!({
        "keep": 1, "drop": true,
        "a": {"b": {"keep": 2, "change": "old", "drop": 3}}
    });
    deep_merge(
        &mut base,
        json!({
            "drop": null, "absent": null,
            "a": {"b": {"change": "new", "drop": null}, "c": {"d": 4, "gone": null}}
        }),
    );
    assert_eq!(
        base,
        json!({
            "keep": 1, "a": {"b": {"keep": 2, "change": "new"}, "c": {"d": 4}}
        })
    );
}

#[test]
fn arrays_and_scalars_replace_even_across_types() {
    let mut base = json!({"a": [1, 2], "b": {"old": 1}, "c": "text", "d": false});
    let next = json!({"a": [null], "b": true, "c": 2, "d": {"new": 4}});
    deep_merge(&mut base, next.clone());
    assert_eq!(base, next);
    deep_merge(&mut base, json!([{"a": null}]));
    assert_eq!(base, json!([{"a": null}]));
    deep_merge(&mut base, json!("scalar"));
    assert_eq!(base, "scalar");
}

#[test]
fn layer_zero_is_not_a_named_flow() {
    assert_eq!(
        builtin_defaults(),
        json!({
            "schema_version": 1, "vars": {}, "env": {},
            "defaults": {"timeout_secs": 3600, "error_policy": "abort", "max_retries": 0, "capture_mode": "stdout"},
            "steps": []
        })
    );
    assert!(assemble("release", Layers::default()).is_err());
}

#[test]
fn five_layers_replace_steps_and_apply_cli_last() {
    let layers = Layers {
        global: Some(json!({
            "name": "release", "repo": "hub", "defaults": {"timeout_secs": 100},
            "env": {"KEEP": "yes", "REMOVE": "yes"},
            "vars": {"channel": "global", "source": "global"},
            "steps": [{"name": "old", "run": "old"}, {"name": "extra", "gate": "deps"}],
            "repos": {
                "hub": {"vars": {"channel": "repo", "target": "repo"}},
                "other": {"lock": "unused"}
            },
            "branches": {"main": {"vars": {"channel": "branch", "target": "branch"}}}
        })),
        checkout: Some(json!({
            "env": {"REMOVE": null}, "vars": {"channel": "checkout", "source": "checkout", "target": "checkout"},
            "steps": [{"name": "test", "command": "cargo", "args": ["test"]}],
            "defaults": {"capture_mode": "stderr"},
            "repos": {"hub": {"defaults": {"capture_mode": "both"}}}
        })),
        publish_branch: Some("main".into()),
        vars: [("channel".into(), "cli=1".into())].into(),
        skip: ["test".into(), "unknown".into()].into(),
        ..Layers::default()
    };
    assert_eq!(layers.checkout_repo().unwrap().unwrap().as_str(), "hub");
    let result = assemble("release", layers).unwrap();
    let flow = result.flow;
    assert_eq!(flow.schema_version, 1);
    assert_eq!(flow.defaults.timeout_secs, 100);
    assert_eq!(flow.defaults.capture_mode, CaptureMode::Both);
    assert_eq!(flow.defaults.error_policy, ErrorPolicy::Abort);
    assert_eq!(flow.env, [("KEEP".into(), "yes".into())].into());
    assert_eq!(flow.vars["source"], "checkout");
    assert_eq!(flow.vars["target"], "branch");
    assert_eq!(flow.vars["channel"], "cli=1");
    assert_eq!(result.preset_vars, ["channel".into()].into());
    assert!(result.skip.contains(&flow.steps[0].name));
    assert!(result.skip.contains("unknown")); // Preserve for F11, not a JSON field.
    assert!(flow.lock.is_none());
    let merged = serde_json::to_value(flow).unwrap();
    assert_eq!(
        merged["steps"],
        json!([{"name":"test", "command":"cargo", "args":["test"]}])
    );
    assert!(merged.get("repos").is_none());
    assert!(merged.get("branches").is_none());
}

#[test]
fn only_the_final_document_is_decoded() {
    let layers = Layers {
        global: Some(json!({
            "name": "placeholder", "repo": "hub", "steps": [{"unfinished": true}],
            "vars": {"removed": "old"}
        })),
        checkout: Some(json!({"vars": null, "branches": {
            "main": {"name": "release", "steps": [{"name": "test", "run": "test"}]}
        }})),
        publish_branch: Some("main".into()),
        vars: [("fresh".into(), "null".into())].into(),
        ..Layers::default()
    };
    let flow = assemble("release", layers).unwrap().flow;
    assert_eq!(flow.steps[0].name, "test");
    assert_eq!(json!(flow.vars), json!({"fresh": "null"}));
}

#[test]
fn cli_selectors_override_global_repo_and_publish_branch() {
    let layers = Layers {
        global: Some(json!({
            "repo": "other",
            "repos": {"other": {"description": "wrong"}, "hub": {"description": "right"}},
            "branches": {"main": {"lock": "wrong"}, "beta": {"lock": "right"}}
        })),
        checkout: Some(json!({"name": "release"})),
        publish_branch: Some("main".into()),
        repo: Some("hub".to_owned().try_into().unwrap()),
        branch: Some("beta".into()),
        ..Layers::default()
    };
    assert_eq!(layers.checkout_repo().unwrap().unwrap().as_str(), "hub");
    let result = assemble("release", layers).unwrap();
    assert_eq!(result.flow.repo.unwrap().as_str(), "hub");
    assert_eq!(result.branch.as_deref(), Some("beta"));
    assert_eq!(result.flow.description.as_deref(), Some("right"));
    assert_eq!(result.flow.lock.as_deref(), Some("right"));
}

#[test]
fn absent_selectors_skip_checkout_and_discard_tables() {
    let layers = Layers {
        global: Some(json!({
            "name": "release", "repos": {"hub": {"lock": "repo"}},
            "branches": {"*": {"lock": "branch"}}
        })),
        checkout: Some(json!({"repo": "hub", "lock": "checkout"})),
        ..Layers::default()
    };
    assert_eq!(layers.checkout_repo().unwrap(), None);
    let flow = assemble("release", layers).unwrap().flow;
    assert!(flow.repo.is_none());
    assert!(flow.lock.is_none());
}

#[test]
fn all_matching_globs_sort_by_text_across_layers_and_star_crosses_slashes() {
    let specific = json!({
        "release/*": {"vars": {"winner": "specific", "specific": "yes"}},
        "[r]elease/team/desktop": {"vars": {"winner": "earlier", "exact": "yes"}},
        "main": {"lock": "nonmatch"}
    });
    let general = json!({
        "r*": {"vars": {"winner": "middle", "middle": "yes"}},
        "*": {"vars": {"winner": "general", "all": "yes"}}
    });
    for (first, second) in [(&specific, &general), (&general, &specific)] {
        let layers = Layers {
            global: Some(json!({"name": "release", "repo": "hub", "branches": first})),
            checkout: Some(json!({"branches": second})),
            publish_branch: Some("release/team/desktop".into()),
            ..Layers::default()
        };
        let flow = assemble("release", layers).unwrap().flow;
        assert_eq!(
            json!(flow.vars),
            json!({
                "winner": "specific", "specific": "yes", "middle": "yes", "all": "yes", "exact": "yes"
            })
        );
        assert!(flow.lock.is_none());
    }
}

#[test]
fn delete_selectors_before_matching_but_fields_when_the_patch_applies() {
    let layers = Layers {
        global: Some(json!({
            "name": "release", "repo": "hub", "vars": {"remove": "global"},
            "repos": {"hub": {"lock": "unused"}},
            "branches": {
                "*": {"lock": "unused"},
                "main": {"vars": {"remove": null, "keep": "yes"}}
            }
        })),
        checkout: Some(json!({
            "description": "remove", "repos": null,
            "branches": {"*": null, "main": {"description": null, "vars": {"add": "yes"}}}
        })),
        publish_branch: Some("main".into()),
        ..Layers::default()
    };
    let flow = assemble("release", layers).unwrap().flow;
    assert_eq!(json!(flow.vars), json!({"keep": "yes", "add": "yes"}));
    assert!(flow.lock.is_none());
    assert!(flow.description.is_none());
}

#[test]
fn cli_cannot_shadow_any_builtin() {
    for key in [
        "run_id",
        "flow",
        "handoff_dir",
        "handoff_manifest",
        "step_name",
        "step_index",
        "step_dir",
        "session_id",
        "session_dir",
        "ticket",
        "repo",
        "repo_dir",
        "repo_main",
        "branch",
        "origin_head",
        "strata_bin",
        "date",
        "now",
        "home",
        "verdict",
        "review",
    ] {
        let layers = Layers {
            global: Some(json!({"name": "release"})),
            vars: [(key.into(), "override".into())].into(),
            ..Layers::default()
        };
        let error = assemble("release", layers).unwrap_err();
        assert_eq!(error.code, Code::InvalidInput);
        let detail = error.detail.unwrap();
        assert_eq!(detail["reason"], "flow_invalid");
        assert_eq!(detail["rule"], "F2", "{key}");
    }
}

#[test]
fn malformed_layers_selectors_and_merged_documents_fail_closed() {
    for layer in [
        json!(false),
        json!(null),
        json!([]),
        json!({"name": "other"}),
        json!({"name": "release", "schema_version": 2}),
        json!({"name": "release", "schema_version": null}),
        json!({"name": "release", "repos": []}),
        json!({"name": "release", "branches": {"[": {}}}),
        json!({"name": "release", "branches": {"*": 1}}),
        json!({"name": "release", "repos": {"hub": {"branches": {}}}}),
        json!({"name": "release", "branches": {"*": {"repos": {}}}}),
        json!({"name": "release", "typo": true}),
        json!({"name": "release", "vars": {"x": 1}}),
    ] {
        let layers = Layers {
            global: Some(layer),
            ..Layers::default()
        };
        let error = assemble("release", layers).unwrap_err();
        assert_eq!(error.code, Code::InvalidInput);
        assert_eq!(error.detail.unwrap()["rule"], "F1");
    }
    let layers = Layers {
        global: Some(json!({"name": "release", "repo": "hub"})),
        checkout: Some(json!([])),
        ..Layers::default()
    };
    assert!(assemble("release", layers).is_err());
}

// DESIGN §4.3. These strings are data, not commands to evaluate.
const RELEASE: &str = r#"{
  "schema_version": 1,
  "name": "release",
  "description": "Test, review, build and publish one desktop release",
  "repo": "hub",
  "lock": "gwd-release",
  "cutoff": "15:45",
  "env": { "PATH": "$HOME/.cargo/bin:$HOME/.bun/bin:$PATH" },
  "vars": { "publish_path": "src" },
  "webhooks": { "grok": { "events": ["flow.waiting_human", "flow.failed", "flow.parked", "flow.completed"] } },
  "steps": [
    { "name": "version", "run": "grep -m1 '^version' Cargo.toml", "repo": "hub",
      "capture": "ver_line", "timeout_secs": 30 },
    { "name": "test", "command": "cargo", "args": ["test", "--workspace"], "repo": "hub",
      "timeout_secs": 3600, "error_policy": "retry", "max_retries": 1, "retry_then": "park" },
    { "name": "review",
      "review_loop": {
        "scope": "code", "max_rounds": 2, "on_exhausted": "park",
        "review": { "command": "codex", "repo": "hub", "timeout_secs": 1800,
          "args": ["exec", "Review the change described in {{ review.request }}. Write findings to {{ review.findings }}. Finish by running: {{ strata_bin }} handoff verdict --run {{ run_id }} --review {{ review.round }}:code --status approved, changes_requested or blocked, with --blocking N and --summary TEXT."] },
        "fix": { "command": "claude", "repo": "hub", "timeout_secs": 3600,
          "args": ["-p", "Fix every blocking finding in {{ review.findings }}, then checkpoint."] } } },
    { "name": "build", "run": "bun run tauri build", "repo": "hub",
      "lock": "tauri-build", "lock_wait_secs": 900, "timeout_secs": 5400, "milestone": true },
    { "name": "publish", "command": "git-strata", "repo": "hub", "timeout_secs": 900,
      "args": ["publish", "--from", "{{ session_id }}:hub:{{ publish_path }}"] },
    { "name": "deps-gate", "gate": "deps" },
    { "name": "announce", "run": "echo released {{ ver_line:/(\\d+\\.\\d+\\.\\d+)/ }}", "cutoff": false }
  ]
}"#;

#[test]
fn design_example_decodes_and_round_trips() {
    let flow: Flow = serde_json::from_str(RELEASE).unwrap();
    assert_eq!(flow.lock_hold_secs, 14400);
    assert_eq!(flow.defaults.retry_delay_secs, 10);
    assert_eq!(flow.defaults.retry_then, FailureAction::Abort);
    assert_eq!(flow.steps.len(), 7);
    assert_eq!(flow.steps[0].after_human, AfterHuman::Rerun);
    assert_eq!(flow.steps[1].error_policy, Some(ErrorPolicy::Retry));
    assert_eq!(flow.steps[2].review_loop.as_ref().unwrap().scope, "code");
    assert_eq!(flow.steps[5].gate, Some(Gate::Deps));
    assert_eq!(flow.steps[6].cutoff, Some(StepCutoff::Disabled));
    let encoded = json!(flow);
    assert_eq!(encoded["cutoff"], "15:45");
    assert_eq!(encoded["steps"][6]["cutoff"], false);
    assert_eq!(serde_json::from_value::<Flow>(encoded).unwrap(), flow);
}

#[test]
fn only_false_disables_and_review_defaults_to_two_rounds_then_park() {
    let flow: Flow = serde_json::from_value(json!({
        "schema_version": 1, "name": "review", "webhooks": {"ops": false},
        "handoff": {"keep_days": 7},
        "steps": [{"name": "review", "cutoff": "11:00", "review_loop": {
            "scope": "code", "review": {"run": "review"}, "fix": {"run": "fix"}
        }}]
    }))
    .unwrap();
    assert_eq!(json!(flow)["webhooks"]["ops"], false);
    assert_eq!(flow.handoff.unwrap().keep_days, 7);
    let review = flow.steps[0].review_loop.as_ref().unwrap();
    assert_eq!(review.max_rounds, 2);
    assert_eq!(review.on_exhausted, FailureAction::Park);
    assert_eq!(flow.steps[0].cutoff, Some(StepCutoff::At("11:00".into())));
    assert!(serde_json::from_value::<StepCutoff>(json!(true)).is_err());
    assert!(serde_json::from_value::<WebhookOverride>(json!(true)).is_err());
}

#[test]
fn deny_unknown_fields_at_each_level() {
    for path in [
        "",
        "/steps/0",
        "/steps/2/review_loop",
        "/steps/2/review_loop/review",
        "/steps/2/review_loop/fix",
        "/webhooks/grok",
    ] {
        let mut value: Value = serde_json::from_str(RELEASE).unwrap();
        value.pointer_mut(path).unwrap()["typo"] = json!(true);
        assert!(serde_json::from_value::<Flow>(value).is_err(), "{path}");
    }
    for bad in [
        json!({"defaults": {"timeout_sec": 1}}),
        json!({"steps": [{"name": "test", "run": "test", "skip": true}]}),
        json!({"steps": [{"name": "test", "capture_after": [{"name":"a", "run":"b", "extra": 1}]}]}),
        json!({"webhooks": {"ops": {"events": [], "url": "override"}}}),
        json!({"handoff": {"keep_days": 7, "extra": true}}),
    ] {
        let mut value: Value = serde_json::from_str(RELEASE).unwrap();
        deep_merge(&mut value, bad);
        assert!(serde_json::from_value::<Flow>(value).is_err());
    }
}
