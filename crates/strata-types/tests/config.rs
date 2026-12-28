use std::path::PathBuf;

use strata_types::{Code, Config, Paths, PublishTarget, RepoConfig, RepoName, RepoPath};

fn repo(name: &str) -> RepoName {
    RepoName::try_from(name.to_owned()).unwrap()
}

fn minimal(extra_repo: &str) -> String {
    format!(
        r#"
[paths]
root = "/Volumes/Code/src/.strata"

{extra_repo}
"#
    )
}

fn bare_repo(name: &str, path: &str) -> String {
    format!(
        r#"
[repo.{name}]
path = "{path}"
default_branch = "main"
deps_dirs = []
publish = {{ branch = "main", push = true, confirm = false }}
"#
    )
}

fn parse(text: &str) -> Result<Config, strata_types::StrataError> {
    Config::parse(text)
}

fn rule(err: &strata_types::StrataError) -> String {
    err.detail.as_ref().unwrap()["rule"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn minimal_config_applies_defaults_and_locates_a_repo() {
    let cfg = parse(&minimal(&bare_repo("tool", "/Volumes/Code/src/tool"))).unwrap();
    assert_eq!(cfg.paths.root, PathBuf::from("/Volumes/Code/src/.strata"));
    assert_eq!(
        cfg.paths.store(),
        PathBuf::from("/Volumes/Code/src/.strata/store")
    );
    assert_eq!(
        cfg.paths.bases(),
        PathBuf::from("/Volumes/Code/src/.strata/bases")
    );
    assert_eq!(
        cfg.paths.deps(),
        PathBuf::from("/Volumes/Code/src/.strata/deps")
    );
    assert_eq!(
        cfg.paths.sessions(),
        PathBuf::from("/Volumes/Code/src/.strata/sessions")
    );
    let tool = cfg.repo(&repo("tool")).unwrap();
    assert!(tool.deps_dirs.is_empty());
    assert!(!tool.needs_human_confirm());
    assert!(tool.pin_unpushed);
    let (seeds, explicit) = tool.seed_files();
    assert!(!explicit);
    assert_eq!(seeds.len(), 4);
    assert_eq!(
        cfg.repo(&repo("missing")).unwrap_err().code,
        Code::NoSuchRepo
    );
}

#[test]
fn omitted_paths_and_deps_lists_use_documented_defaults() {
    let text = r#"
[repo.tool]
path = "/Volumes/Code/src/tool"
default_branch = "main"
install_inputs = ["package.json"]
install = "bun install"
publish = { branch = "main", push = true, confirm = false }
"#;
    let cfg = parse(text).unwrap();
    assert_eq!(cfg.paths.root, Paths::default_root());
    let tool = cfg.repo(&repo("tool")).unwrap();
    assert_eq!(tool.deps_dirs, RepoConfig::default_deps_dirs());
    assert_eq!(tool.seed_caches, RepoConfig::default_seed_caches());
    assert!(tool.pin_unpushed);
}

#[test]
fn explicit_empty_seed_files_are_not_the_default_candidates() {
    let text = r#"
[repo.tool]
path = "/Volumes/Code/src/tool"
default_branch = "main"
deps_dirs = []
seed_files = []
publish = { branch = "main", push = true, confirm = false }
"#;
    let tool = parse(text).unwrap().repo(&repo("tool")).unwrap().clone();
    let (seeds, explicit) = tool.seed_files();
    assert!(explicit);
    assert!(seeds.is_empty());
}

#[test]
fn v1_name_must_match_path_basename_and_table_must_be_nonempty() {
    let err = parse(&minimal(&bare_repo("tool", "/Volumes/Code/src/other"))).unwrap_err();
    assert_eq!(err.code, Code::InvalidInput);
    assert_eq!(rule(&err), "V1");
    let empty = Config {
        paths: Paths::default(),
        repos: Default::default(),
        status: Default::default(),
        dev_ports: Default::default(),
        publish: Default::default(),
        webhooks: std::collections::BTreeMap::new(),
        store: Default::default(),
    };
    assert_eq!(rule(&empty.validate().unwrap_err()), "V1");
}

#[test]
fn quoted_repo_keys_with_dots_are_legal_names() {
    let text = r#"
[repo."foo.bar"]
path = "/Volumes/Code/src/foo.bar"
default_branch = "main"
deps_dirs = []
publish = { branch = "main", push = true, confirm = false }
"#;
    assert!(parse(text).is_ok());
}

#[test]
fn v2_rejects_relative_dot_and_trailing_slash() {
    for path in [
        "tool",
        "/Volumes/Code/src/../tool",
        "/Volumes/Code/src/tool/",
        "/Volumes//Code/src/tool",
        "~/src/tool",
    ] {
        let err = parse(&minimal(&bare_repo("tool", path))).unwrap_err();
        assert_eq!(rule(&err), "V2", "{path}");
    }
    let err = parse(&format!(
        "{}\n[paths]\nroot = \"relative\"\n",
        bare_repo("tool", "/Volumes/Code/src/tool")
    ));
    // paths table written twice is a toml error; use a single document instead.
    let _ = err;
    let text = r#"
[paths]
root = "relative/.strata"

[repo.tool]
path = "/Volumes/Code/src/tool"
default_branch = "main"
deps_dirs = []
publish = { branch = "main", push = true, confirm = false }
"#;
    assert_eq!(rule(&parse(text).unwrap_err()), "V2");
}

#[test]
fn v3_rejects_root_nested_in_a_checkout_or_the_reverse() {
    let inside_checkout = r#"
[paths]
root = "/Volumes/Code/src/tool/.strata"

[repo.tool]
path = "/Volumes/Code/src/tool"
default_branch = "main"
deps_dirs = []
publish = { branch = "main", push = true, confirm = false }
"#;
    assert_eq!(rule(&parse(inside_checkout).unwrap_err()), "V3");
    let checkout_inside_root = r#"
[paths]
root = "/Volumes/Code/src/.strata"

[repo.tool]
path = "/Volumes/Code/src/.strata/tool"
default_branch = "main"
deps_dirs = []
publish = { branch = "main", push = true, confirm = false }
"#;
    assert_eq!(rule(&parse(checkout_inside_root).unwrap_err()), "V3");
}

#[test]
fn v4_rejects_illegal_branch_names() {
    for branch in [
        "",
        "HEAD",
        "@",
        "-main",
        "refs/heads/main",
        "foo..bar",
        "foo@{1}",
        "foo//bar",
        "foo.lock",
        "a/b.lock",
        "has space",
        "has~tilde",
    ] {
        let text = format!(
            r#"
[repo.tool]
path = "/Volumes/Code/src/tool"
default_branch = "{branch}"
deps_dirs = []
publish = {{ branch = "main", push = true, confirm = false }}
"#
        );
        let err = parse(&text).unwrap_err();
        assert_eq!(rule(&err), "V4", "{branch}");
    }
}

#[test]
fn deploy_on_push_is_information_and_confirm_is_the_only_gate() {
    let text = r#"
[repo.billing-api]
path = "/Volumes/Code/src/billing-api"
default_branch = "master"
deps_dirs = []
deploy_on_push = true
publish = { branch = "master", push = false, confirm = false }
"#;
    // V5 is gone: deploy_on_push = true with confirm = false parses and
    // does not ask a human.
    let cfg = parse(text).unwrap_or_else(|err| panic!("{err} {:?}", err.detail));
    let staff = cfg.repo(&repo("billing-api")).unwrap();
    assert!(staff.deploy_on_push);
    assert!(!staff.needs_human_confirm());
    let mut built = RepoConfig {
        path: "/Volumes/Code/src/billing-api".into(),
        default_branch: "master".into(),
        deps_dirs: vec![],
        seed_caches: vec![],
        seed_files: Some(vec![]),
        install_inputs: vec![],
        install: None,
        checks: vec![],
        publish: PublishTarget {
            branch: "master".into(),
            push: true,
            confirm: false,
            auto_close: None,
        },
        deploy_on_push: true,
        pin_unpushed: true,
        group_checks: Vec::new(),
        file_groups: Vec::new(),
        check_siblings: Vec::new(),
        rm: Default::default(),
        rebase: Default::default(),
        sync: Default::default(),
    };
    assert!(!built.needs_human_confirm());
    built.publish.confirm = true;
    assert!(built.needs_human_confirm());
    built.deploy_on_push = false;
    assert!(built.needs_human_confirm());
}

#[test]
fn v6_rejects_git_duplicates_and_nesting_inside_one_list() {
    let text = r#"
[repo.tool]
path = "/Volumes/Code/src/tool"
default_branch = "main"
deps_dirs = [".git"]
install_inputs = ["package.json"]
install = "bun install"
publish = { branch = "main", push = true, confirm = false }
"#;
    assert_eq!(rule(&parse(text).unwrap_err()), "V6");
    let nested = r#"
[repo.tool]
path = "/Volumes/Code/src/tool"
default_branch = "main"
deps_dirs = ["node_modules", "node_modules/pkg"]
install_inputs = ["package.json"]
install = "bun install"
publish = { branch = "main", push = true, confirm = false }
"#;
    assert_eq!(rule(&parse(nested).unwrap_err()), "V6");
}

#[test]
fn v7_allows_seed_cache_under_deps_and_rejects_other_overlap() {
    let ok = r#"
[repo.tool]
path = "/Volumes/Code/src/tool"
default_branch = "main"
deps_dirs = ["node_modules"]
seed_caches = ["node_modules/.cache"]
install_inputs = ["package.json"]
install = "bun install"
publish = { branch = "main", push = true, confirm = false }
"#;
    assert!(parse(ok).is_ok());
    let equal = r#"
[repo.tool]
path = "/Volumes/Code/src/tool"
default_branch = "main"
deps_dirs = ["node_modules"]
seed_caches = ["node_modules"]
install_inputs = ["package.json"]
install = "bun install"
publish = { branch = "main", push = true, confirm = false }
"#;
    assert_eq!(rule(&parse(equal).unwrap_err()), "V7");
    let seed_file_under_deps = r#"
[repo.tool]
path = "/Volumes/Code/src/tool"
default_branch = "main"
deps_dirs = ["node_modules"]
seed_files = ["node_modules/.env"]
install_inputs = ["package.json"]
install = "bun install"
publish = { branch = "main", push = true, confirm = false }
"#;
    assert_eq!(rule(&parse(seed_file_under_deps).unwrap_err()), "V7");
}

#[test]
fn v8_requires_install_and_inputs_exactly_when_deps_dirs_are_present() {
    let deps_without_install = r#"
[repo.tool]
path = "/Volumes/Code/src/tool"
default_branch = "main"
deps_dirs = ["node_modules"]
publish = { branch = "main", push = true, confirm = false }
"#;
    assert_eq!(rule(&parse(deps_without_install).unwrap_err()), "V8");
    let install_without_deps = r#"
[repo.tool]
path = "/Volumes/Code/src/tool"
default_branch = "main"
deps_dirs = []
install = "bun install"
publish = { branch = "main", push = true, confirm = false }
"#;
    assert_eq!(rule(&parse(install_without_deps).unwrap_err()), "V8");
    let inputs_without_deps = r#"
[repo.tool]
path = "/Volumes/Code/src/tool"
default_branch = "main"
deps_dirs = []
install_inputs = ["package.json"]
publish = { branch = "main", push = true, confirm = false }
"#;
    assert_eq!(rule(&parse(inputs_without_deps).unwrap_err()), "V8");
}

#[test]
fn design_6_7_deps_repos_must_publish_the_default_branch_and_pin_unpushed() {
    let unpinned = r#"
[repo.tool]
path = "/Volumes/Code/src/tool"
default_branch = "main"
deps_dirs = ["node_modules"]
install_inputs = ["package.json"]
install = "bun install"
pin_unpushed = false
publish = { branch = "main", push = true, confirm = false }
"#;
    let err = parse(unpinned).unwrap_err();
    assert_eq!(err.code, Code::InvalidInput);
    assert_eq!(rule(&err), "design-6.7");
    let other_branch = r#"
[repo.tool]
path = "/Volumes/Code/src/tool"
default_branch = "main"
deps_dirs = ["node_modules"]
install_inputs = ["package.json"]
install = "bun install"
publish = { branch = "dev", push = true, confirm = false }
"#;
    assert_eq!(rule(&parse(other_branch).unwrap_err()), "design-6.7");
    let no_deps = r#"
[repo.billing-api]
path = "/Volumes/Code/src/billing-api"
default_branch = "master"
deps_dirs = []
pin_unpushed = false
publish = { branch = "release", push = false, confirm = true }
"#;
    assert!(parse(no_deps).is_ok(), "{:?}", parse(no_deps).err());
}

fn with_check(line: &str) -> String {
    let escaped = line.replace('\\', "\\\\").replace('"', "\\\"");
    format!(
        r#"
[repo.tool]
path = "/Volumes/Code/src/tool"
default_branch = "main"
deps_dirs = []
checks = ["{escaped}"]
publish = {{ branch = "main", push = true, confirm = false }}
"#
    )
}

#[test]
fn v9_rejects_shell_metacharacters_and_v10_rejects_mutating_checks() {
    assert_eq!(
        rule(&parse(&with_check("tsc && echo ok")).unwrap_err()),
        "V9"
    );
    for line in [
        "prettier --write .",
        "sh -c \"prettier --write .\"",
        "composer cs-fix -- src/Foo.php",
    ] {
        let err = parse(&with_check(line)).unwrap_err();
        assert_eq!(err.code, Code::CheckMutates, "{line}");
        assert_eq!(rule(&err), "V10", "{line}");
    }
    for line in [
        "composer cs-fix -- --dry-run --diff src/Foo.php",
        "vendor/bin/php-cs-fixer check --diff",
        "bunx tsc --noEmit --incremental false",
    ] {
        assert!(
            parse(&with_check(line)).is_ok(),
            "{line}: {:?}",
            parse(&with_check(line)).err()
        );
    }
}

#[test]
fn validate_commands_reports_repo_null_until_config_validate_fills_it() {
    let cfg = RepoConfig {
        path: "/Volumes/Code/src/tool".into(),
        default_branch: "main".into(),
        deps_dirs: vec![],
        seed_caches: vec![],
        seed_files: Some(vec![]),
        install_inputs: vec![],
        install: None,
        checks: vec!["prettier --write .".into()],
        publish: PublishTarget {
            branch: "main".into(),
            push: true,
            confirm: false,
            auto_close: None,
        },
        deploy_on_push: false,
        pin_unpushed: true,
        group_checks: Vec::new(),
        file_groups: Vec::new(),
        check_siblings: Vec::new(),
        rm: Default::default(),
        rebase: Default::default(),
        sync: Default::default(),
    };
    let err = cfg.validate_commands().unwrap_err();
    assert_eq!(err.code, Code::CheckMutates);
    assert!(err.detail.unwrap()["repo"].is_null());
}

/// §10 row 12: one repo with an optional `[publish]` table ahead of it, and
/// the per-repo `auto_close` in the inline `publish` table.
fn auto_close_config(global: &str, per_repo: &str) -> String {
    format!(
        r#"
{global}
[repo.tool]
path = "/Volumes/Code/src/tool"
default_branch = "main"
deps_dirs = []
publish = {{ branch = "main", push = true, confirm = false{per_repo} }}
"#
    )
}

#[test]
fn publish_auto_close_defaults_to_true_absent_or_empty() {
    assert!(strata_types::PublishDefaults::default().auto_close);
    let absent = parse(&auto_close_config("", "")).unwrap();
    assert!(absent.publish.auto_close);
    let empty = parse(&auto_close_config("[publish]\n", "")).unwrap();
    assert!(empty.publish.auto_close);
    let tool = absent.repo(&repo("tool")).unwrap();
    assert_eq!(tool.publish.auto_close, None);
}

#[test]
fn publish_auto_close_false_round_trips_and_the_default_writes_nothing() {
    let off = parse(&auto_close_config("[publish]\nauto_close = false\n", "")).unwrap();
    assert!(!off.publish.auto_close);
    let text = toml::to_string(&off).unwrap();
    assert!(!parse(&text).unwrap().publish.auto_close);

    let default = parse(&auto_close_config("[publish]\n", "")).unwrap();
    let text = toml::to_string(&default).unwrap();
    assert!(!text.contains("[publish]"), "{text}");
    assert!(parse(&text).unwrap().publish.auto_close);
}

#[test]
fn publish_auto_close_per_repo_key_is_kept_and_omitted_when_inherited() {
    for (global, per_repo, want) in [
        (
            "[publish]\nauto_close = false\n",
            ", auto_close = true",
            Some(true),
        ),
        (
            "[publish]\nauto_close = true\n",
            ", auto_close = false",
            Some(false),
        ),
        ("", ", auto_close = false", Some(false)),
        ("[publish]\nauto_close = false\n", "", None),
    ] {
        let cfg = parse(&auto_close_config(global, per_repo)).unwrap();
        assert_eq!(cfg.repo(&repo("tool")).unwrap().publish.auto_close, want);
        let back = parse(&toml::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(back.repo(&repo("tool")).unwrap().publish.auto_close, want);
    }
    let inherited = parse(&auto_close_config("", "")).unwrap();
    assert!(!toml::to_string(&inherited).unwrap().contains("auto_close"));
}

#[test]
fn publish_table_refuses_unknown_keys_and_wrong_types() {
    assert!(parse(&auto_close_config("[publish]\nauto_clse = true\n", "")).is_err());
    assert!(parse(&auto_close_config("[publish]\nauto_close = \"yes\"\n", "")).is_err());
    // `PublishTarget` stays `deny_unknown_fields` beside the new key.
    assert!(
        parse(&auto_close_config(
            "",
            ", auto_close = true, auto_clse = true"
        ))
        .is_err()
    );
}

#[test]
fn unknown_keys_are_v11_and_toml_syntax_errors_keep_the_parser_message() {
    let text = r#"
[repo.tool]
path = "/Volumes/Code/src/tool"
default_branch = "main"
deps_dirs = []
extra = true
publish = { branch = "main", push = true, confirm = false }
"#;
    let err = parse(text).unwrap_err();
    assert_eq!(err.code, Code::InvalidInput);
    assert_eq!(rule(&err), "V11");
    assert!(
        err.detail.unwrap()["message"]
            .as_str()
            .unwrap()
            .contains("unknown field")
    );
    let err = parse("[").unwrap_err();
    assert_eq!(rule(&err), "toml");
    assert!(err.detail.unwrap()["message"].is_string());
}

#[test]
fn only_the_first_violation_in_file_order_is_reported() {
    let text = r#"
[repo.zzz]
path = "/Volumes/Code/src/zzz"
default_branch = "main"
deps_dirs = []
checks = ["prettier --write ."]
publish = { branch = "main", push = true, confirm = false }

[repo.aaa]
path = "/not-the-basename"
default_branch = "main"
deps_dirs = []
publish = { branch = "main", push = true, confirm = false }
"#;
    let err = parse(text).unwrap_err();
    assert_eq!(rule(&err), "V10");
    assert_eq!(err.detail.unwrap()["repo"], "zzz");
    let text = r#"
[repo.zzz]
path = "/Volumes/Code/src/other"
default_branch = "main"
deps_dirs = []
publish = { branch = "main", push = true, confirm = false }

[repo.aaa]
path = "/Volumes/Code/src/aaa"
default_branch = "main"
deps_dirs = []
checks = ["prettier --write ."]
publish = { branch = "main", push = true, confirm = false }
"#;
    let err = parse(text).unwrap_err();
    assert_eq!(rule(&err), "V1");
    assert_eq!(err.detail.as_ref().unwrap()["repo"], "zzz");
}

#[test]
fn repo_path_lists_reject_illegal_entries_at_parse() {
    let text = r#"
[repo.tool]
path = "/Volumes/Code/src/tool"
default_branch = "main"
deps_dirs = ["../outside"]
install_inputs = ["package.json"]
install = "bun install"
publish = { branch = "main", push = true, confirm = false }
"#;
    assert_eq!(parse(text).unwrap_err().code, Code::InvalidInput);
    let _ = RepoPath::try_from("ok".to_owned()).unwrap();
}

#[test]
fn example_config_parses() {
    let text = include_str!("../../../examples/config.toml");
    let cfg = parse(text).unwrap_or_else(|err| panic!("{err} {:?}", err.detail));
    assert_eq!(cfg.repos.len(), 4);
    assert!(cfg.webhooks.is_empty());
    assert!(cfg.repo(&repo("web")).unwrap().deploy_on_push);
    assert!(cfg.repo(&repo("web")).unwrap().needs_human_confirm());
    // api: deploys on push but publishes headless, without pushing.
    assert!(!cfg.repo(&repo("api")).unwrap().needs_human_confirm());
    assert!(cfg.repo(&repo("api")).unwrap().deploy_on_push);
    assert!(!cfg.repo(&repo("api")).unwrap().publish.push);
    // D21: the checks' siblings.
    assert_eq!(
        cfg.repo(&repo("web")).unwrap().check_siblings,
        vec![repo("ui-kit")]
    );
    assert!(cfg.repo(&repo("worker")).unwrap().check_siblings.is_empty());
}

#[test]
fn example_webhook_parses_when_uncommented() {
    let text = include_str!("../../../examples/config.toml");
    let (base, fields) = text.split_once("# [webhooks.grok]").unwrap();
    let text = format!("{base}[webhooks.grok]{}", fields.replace("\n# ", "\n"));
    let cfg = parse(&text).unwrap();
    let (name, hook) = cfg.webhooks.first_key_value().unwrap();
    assert_eq!(name.as_str(), "grok");
    assert_eq!(hook.secret_env.as_deref(), Some("STRATA_GROK_SECRET"));
    assert!(hook.events.iter().any(|event| event == "review.blocked"));
}

fn sib_repo(name: &str, extra: &str) -> String {
    format!(
        r#"
[repo.{name}]
path = "/Volumes/Code/src/{name}"
default_branch = "main"
deps_dirs = []
publish = {{ branch = "main", push = true, confirm = false }}
{extra}
"#
    )
}

#[test]
fn group_checks_and_file_groups_are_optional_and_validated() {
    let cfg = parse(&sib_repo("web", "")).unwrap();
    let web = cfg.repo(&repo("web")).unwrap();
    assert!(web.group_checks.is_empty() && web.file_groups.is_empty());
    let old = serde_json::to_value(web).unwrap();
    assert!(old.get("group_checks").is_none() && old.get("file_groups").is_none());

    let extra = r#"group_checks = ["bun test contracts"]
file_groups = [["api/schema", "src/client.ts"], ["src/client.ts", "docs/api"]]"#;
    let cfg = parse(&sib_repo("web", extra)).unwrap();
    let web = cfg.repo(&repo("web")).unwrap();
    assert_eq!(web.group_checks, ["bun test contracts"]);
    assert_eq!(web.file_groups[0][1].as_str(), "src/client.ts");
    for (line, code, expected) in [
        (
            r#"group_checks = ["lint --write"]"#,
            Code::CheckMutates,
            "V10",
        ),
        (r#"group_checks = ["x | y"]"#, Code::InvalidInput, "V9"),
        (r#"file_groups = [["api"]]"#, Code::InvalidInput, "V19"),
        (r#"file_groups = [["a", "a"]]"#, Code::InvalidInput, "V6"),
        (
            r#"file_groups = [["a", ".git/index"]]"#,
            Code::InvalidInput,
            "V6",
        ),
    ] {
        let err = parse(&sib_repo("web", line)).unwrap_err();
        assert_eq!((err.code, rule(&err).as_str()), (code, expected), "{line}");
        assert_eq!(
            err.detail.unwrap()["field"],
            line.split(' ').next().unwrap()
        );
    }
    assert!(parse(&sib_repo("web", r#"file_groups = [["a", "../lib/api"]]"#)).is_err());
}

#[test]
fn check_siblings_defaults_to_empty_and_names_other_configured_repos() {
    let cfg = parse(&(sib_repo("tool", "") + &sib_repo("admin", ""))).unwrap();
    assert!(cfg.repo(&repo("tool")).unwrap().check_siblings.is_empty());
    let cfg = parse(&(sib_repo("tool", r#"check_siblings = ["admin"]"#) + &sib_repo("admin", "")))
        .unwrap();
    assert_eq!(
        cfg.repo(&repo("tool")).unwrap().check_siblings,
        vec![repo("admin")]
    );
}

#[test]
fn v12_rejects_self_unconfigured_and_duplicate_siblings() {
    for (list, index, needle) in [
        (r#"["tool"]"#, 0, "itself"),
        (r#"["admin", "nope"]"#, 1, "not configured"),
        (r#"["admin", "admin"]"#, 1, "twice"),
    ] {
        let text = sib_repo("tool", &format!("check_siblings = {list}")) + &sib_repo("admin", "");
        let err = parse(&text).unwrap_err();
        assert_eq!(err.code, Code::InvalidInput, "{list}");
        assert!(err.message.contains(needle), "{list}: {}", err.message);
        let d = err.detail.unwrap();
        assert_eq!(d["rule"], "V12", "{list}");
        assert_eq!(d["repo"], "tool");
        assert_eq!(d["field"], "check_siblings");
        assert_eq!(d["index"], index, "{list}");
    }
    let err = parse(&sib_repo("tool", r#"check_siblings = ["Bad/Name"]"#)).unwrap_err();
    assert_eq!(err.code, Code::InvalidInput);
}

#[test]
fn v12_keeps_the_file_order_of_violations() {
    // An earlier repo's V12 wins over a later repo's V1 (file order, not
    // name order: zzz comes first).
    let text = sib_repo("zzz", r#"check_siblings = ["nope"]"#)
        + r#"
[repo.aaa]
path = "/not-the-basename"
default_branch = "main"
deps_dirs = []
publish = { branch = "main", push = true, confirm = false }
"#;
    let err = parse(&text).unwrap_err();
    assert_eq!(rule(&err), "V12");
    assert_eq!(err.detail.unwrap()["repo"], "zzz");
    // Within one repo the per-repo rules (V10 here) come first.
    let text = sib_repo(
        "aaa",
        "checks = [\"prettier --write .\"]\ncheck_siblings = [\"nope\"]",
    );
    assert_eq!(rule(&parse(&text).unwrap_err()), "V10");
}

#[test]
fn a_misspelt_check_siblings_key_is_v11() {
    let err = parse(&(sib_repo("tool", r#"check_sibling = ["admin"]"#) + &sib_repo("admin", "")))
        .unwrap_err();
    assert_eq!(rule(&err), "V11");
}

/// status-perf D7: `[status] parallel` defaults to 4, accepts 1..=16, and
/// rejects anything else with V13; unknown keys in it are still V11.
#[test]
fn status_parallel_defaults_and_bounds() {
    let repo = bare_repo("tool", "/Volumes/Code/src/tool");
    let cfg = parse(&minimal(&repo)).unwrap();
    assert_eq!(cfg.status.parallel, 4);
    assert!(
        !toml::to_string(&cfg).unwrap().contains("[status]"),
        "the default table is not written back"
    );
    for ok in [1, 16] {
        let cfg = parse(&format!("{}\n[status]\nparallel = {ok}\n", minimal(&repo))).unwrap();
        assert_eq!(cfg.status.parallel, ok);
    }
    let cfg = parse(&format!("{}\n[status]\n", minimal(&repo))).unwrap();
    assert_eq!(cfg.status.parallel, 4, "an empty table keeps the default");
    for bad in [0, 17] {
        let err = parse(&format!("{}\n[status]\nparallel = {bad}\n", minimal(&repo))).unwrap_err();
        assert_eq!(err.code, Code::InvalidInput);
        assert_eq!(rule(&err), "V13");
        assert_eq!(err.detail.as_ref().unwrap()["field"], "parallel");
    }
    let err = parse(&format!(
        "{}\n[status]\nparallel = 2\nfast = true\n",
        minimal(&repo)
    ))
    .unwrap_err();
    assert_eq!(rule(&err), "V11");
}

#[test]
fn dev_ports_default_to_2500_blocks_and_validate_their_range() {
    let base = minimal(&bare_repo("tool", "/Volumes/Code/src/tool"));
    let c = parse(&base).unwrap();
    assert_eq!(c.dev_ports, strata_types::DevPorts::default());
    let blocks = c.dev_ports.blocks().unwrap();
    assert_eq!(
        (blocks.len(), blocks[0], *blocks.last().unwrap()),
        (2500, 20000, 29996)
    );

    let with = |t: &str| format!("{base}\n[dev_ports]\n{t}\n");
    let c = parse(&with("range = \"20001-20011\"\nexclude = [20005]")).unwrap();
    assert_eq!(c.dev_ports.blocks().unwrap(), vec![20008]);
    for (t, r, field) in [
        ("range = \"x\"", "P1", "dev_ports.range"),
        ("range = \"30000-20000\"", "P1", "dev_ports.range"),
        ("range = \"50000-50100\"", "P2", "dev_ports.range"),
        ("range = \"9000-9600\"", "P2", "dev_ports.range"),
        ("range = \"4000-4003\"", "P2", "dev_ports.range"),
        ("range = \"20001-20003\"", "P3", "dev_ports.range"),
        (
            "range = \"20000-20003\"\nexclude = [20002]",
            "P3",
            "dev_ports.range",
        ),
        ("exclude = [0]", "P1", "dev_ports.exclude"),
    ] {
        let e = parse(&with(t)).unwrap_err();
        assert_eq!(e.code, Code::InvalidInput, "{t}");
        assert_eq!(rule(&e), r, "{t}");
        assert_eq!(e.detail.as_ref().unwrap()["field"], field, "{t}");
    }
    assert_eq!(rule(&parse(&with("ranges = \"1-2\"")).unwrap_err()), "V11");
}

fn rm_repo(extra: &str) -> String {
    minimal(&format!(
        "{}{extra}\n",
        bare_repo("tool", "/Volumes/Code/src/tool")
    ))
}

#[test]
fn config_without_new_keys_loads_with_defaults() {
    let cfg = parse(&minimal(&bare_repo("tool", "/Volumes/Code/src/tool"))).unwrap();
    let tool = cfg.repo(&repo("tool")).unwrap();
    assert!(tool.rm.regenerable.is_empty());
    assert_eq!(
        tool.rebase.deps_changed,
        strata_types::DepsChanged::MoveSource
    );
    assert_eq!(tool.rebase.quiet_secs, 120);
}

#[test]
fn rm_and_rebase_tables_parse() {
    let cfg = parse(&rm_repo(
        "[repo.tool.rm]\nregenerable = [\"src/constants/permissionMap/generated.json\", \"generated/**\", \"!generated/keep.json\"]\n[repo.tool.rebase]\ndeps_changed = \"wait\"\nquiet_secs = 86400\n",
    ))
    .unwrap();
    let tool = cfg.repo(&repo("tool")).unwrap();
    assert_eq!(tool.rm.regenerable.len(), 3);
    assert_eq!(tool.rebase.deps_changed, strata_types::DepsChanged::Wait);
    assert_eq!(tool.rebase.quiet_secs, 86400);
}

#[test]
fn v14_rejects_bad_regenerable_patterns() {
    for bad in [
        "",
        " a.json",
        "a.json ",
        "! a.json",
        "#c",
        "%include x",
        "/abs.json",
        "!/abs",
        "a/../b",
        ".git/x",
        ".GIT/config",
        "*",
        "**",
        "?",
        "!*",
        "a/.g*/x",
        "*/?git",
    ] {
        let toml_pat = bad.replace('\\', "\\\\").replace('"', "\\\"");
        let err = parse(&rm_repo(&format!(
            "[repo.tool.rm]\nregenerable = [\"{toml_pat}\"]\n"
        )))
        .expect_err(bad);
        assert_eq!(err.code, Code::InvalidInput, "{bad}");
        assert_eq!(rule(&err), "V14", "{bad}");
        assert_eq!(err.detail.as_ref().unwrap()["field"], "rm.regenerable");
    }
    for nl in ["a\\nb", "a\\rb"] {
        let err = parse(&rm_repo(&format!(
            "[repo.tool.rm]\nregenerable = [\"{nl}\"]\n"
        )))
        .unwrap_err();
        assert_eq!(rule(&err), "V14", "{nl}");
    }
    for good in [
        "generated/**",
        "**/gen.json",
        "*.gen.ts",
        "!keep.json",
        "a/b/c.json",
    ] {
        parse(&rm_repo(&format!(
            "[repo.tool.rm]\nregenerable = [\"{good}\"]\n"
        )))
        .expect(good);
    }
}

#[test]
fn v15_bounds_quiet_secs_and_unknown_rm_keys_are_v11() {
    let err = parse(&rm_repo("[repo.tool.rebase]\nquiet_secs = 86401\n")).unwrap_err();
    assert_eq!(rule(&err), "V15");
    let err = parse(&rm_repo("[repo.tool.rm]\nregenerables = []\n")).unwrap_err();
    assert_eq!(err.code, Code::InvalidInput);
    let err = parse(&rm_repo("[repo.tool.rebase]\ndeps_changed = \"later\"\n")).unwrap_err();
    assert_eq!(err.code, Code::InvalidInput);
}

#[test]
fn v16_rejects_follow_main_true_on_split_repo() {
    let cfg = rm_repo("[repo.tool.sync]\nfollow_main = true\n").replace(
        "publish = { branch = \"main\"",
        "publish = { branch = \"release\"",
    );
    let e = parse(&cfg).unwrap_err();
    assert_eq!(rule(&e), "V16");
    assert_eq!(e.detail.unwrap()["field"], "sync.follow_main");
}

#[test]
fn v16_rejects_follow_main_false_with_apply() {
    let e = parse(&rm_repo("[repo.tool.sync]\nfollow_main = false\n")).unwrap_err();
    assert_eq!(rule(&e), "V16");
    parse(&rm_repo(
        "[repo.tool.sync]\nfollow_main = false\ndeps = \"confirm\"\n",
    ))
    .unwrap();
}

#[test]
fn sync_defaults_bounds_and_serialization() {
    use strata_types::SyncDeps;
    let c = parse(&rm_repo("")).unwrap();
    let r = c.repo(&repo("tool")).unwrap();
    assert!(r.follow_main());
    assert_eq!(r.sync.deps, SyncDeps::Apply);
    assert_eq!(r.sync.fetch_secs, 900);
    assert!(serde_json::to_value(r).unwrap().get("sync").is_none());
    let split = parse(&rm_repo("").replace(
        "publish = { branch = \"main\"",
        "publish = { branch = \"release\"",
    ))
    .unwrap();
    assert!(!split.repo(&repo("tool")).unwrap().follow_main());
    for n in [0, 60, 900, 86400] {
        parse(&rm_repo(&format!("[repo.tool.sync]\nfetch_secs = {n}\n"))).unwrap();
    }
    for n in [1, 59, 86401] {
        assert_eq!(
            rule(&parse(&rm_repo(&format!("[repo.tool.sync]\nfetch_secs = {n}\n"))).unwrap_err()),
            "V16"
        );
    }
    assert_eq!(
        rule(&parse(&rm_repo("[repo.tool.sync]\nunknown = true\n")).unwrap_err()),
        "V11"
    );
}

#[test]
fn quiet_skip_uses_relative_safe_globs_and_defaults_empty() {
    let text = minimal(&bare_repo("tool", "/Volumes/Code/src/tool"));
    assert!(
        parse(&text)
            .unwrap()
            .repo(&repo("tool"))
            .unwrap()
            .rebase
            .quiet_skip
            .is_empty()
    );
    for pat in ["/tmp/cache", "../cache", "node/../cache"] {
        let cfg = format!("{text}\n[repo.tool.rebase]\nquiet_skip = [\"{pat}\"]\n");
        let e = parse(&cfg).unwrap_err();
        assert_eq!(e.code, Code::InvalidInput);
        assert_eq!(rule(&e), "V17");
        assert_eq!(e.detail.as_ref().unwrap()["field"], "rebase.quiet_skip");
        assert!(e.message.contains("rebase.quiet_skip"));
        assert!(!e.message.contains("rm.regenerable"));
    }
    let cfg = format!(
        "{text}\n[repo.tool.rebase]\nquiet_skip = [\"**/.phpunit.result.cache\",\".eslintcache\"]\n"
    );
    assert_eq!(
        parse(&cfg)
            .unwrap()
            .repo(&repo("tool"))
            .unwrap()
            .rebase
            .quiet_skip
            .len(),
        2
    );
}

#[test]
fn store_archive_defaults_and_backwards_compat() {
    let base = "[paths]\nroot = \"/tmp/strata\"\n\n[repo.tool]\npath = \"/tmp/repos/tool\"\ndefault_branch = \"main\"\ndeps_dirs = []\n[repo.tool.publish]\nbranch = \"main\"\npush = false\nconfirm = false\n";
    let cfg = parse(base).expect("omitted [store.archive] must parse");
    assert!(cfg.store.is_default());
    assert!(cfg.store.archive.enabled);
    assert_eq!(cfg.store.archive.retention_secs, 7 * 24 * 3600);
    assert_eq!(cfg.store.archive.interval_secs, 3600);
    assert_eq!(cfg.store.archive.startup_delay_secs, 60);
    assert_eq!(cfg.store.archive.max_sessions_per_batch, 50);
    assert_eq!(cfg.store.archive.compact_min_freelist_ratio, 0.25);
    assert_eq!(
        cfg.store.archive.compact_min_freelist_bytes,
        64 * 1024 * 1024
    );
    assert_eq!(cfg.store.archive.max_open_shards, 4);
    assert_eq!(cfg.store.archive.shard_idle_ttl_secs, 300);
    let rendered = toml::to_string(&cfg).unwrap();
    assert!(
        !rendered.contains("[store"),
        "default [store] must be omitted: {rendered}"
    );
}

#[test]
fn store_archive_custom_and_validation() {
    let text = "[paths]\nroot = \"/tmp/strata\"\n\n[store.archive]\nenabled = false\nretention_secs = 0\ninterval_secs = 10\nstartup_delay_secs = 0\nmax_sessions_per_batch = 12\ncompact_min_freelist_ratio = 0.5\ncompact_min_freelist_bytes = 1024\nmax_open_shards = 2\nshard_idle_ttl_secs = 60\n\n[repo.tool]\npath = \"/tmp/repos/tool\"\ndefault_branch = \"main\"\ndeps_dirs = []\n[repo.tool.publish]\nbranch = \"main\"\npush = false\nconfirm = false\n";
    let cfg = parse(text).expect("custom [store.archive] must parse");
    assert!(!cfg.store.archive.enabled);
    assert_eq!(cfg.store.archive.retention_secs, 0);
    assert_eq!(cfg.store.archive.interval_secs, 10);
    assert_eq!(cfg.store.archive.startup_delay_secs, 0);
    assert_eq!(cfg.store.archive.max_sessions_per_batch, 12);
    assert_eq!(cfg.store.archive.compact_min_freelist_ratio, 0.5);
    assert_eq!(cfg.store.archive.compact_min_freelist_bytes, 1024);
    assert_eq!(cfg.store.archive.max_open_shards, 2);
    assert_eq!(cfg.store.archive.shard_idle_ttl_secs, 60);

    for (field, bad) in [
        ("interval_secs", "interval_secs = 0"),
        ("max_sessions_per_batch", "max_sessions_per_batch = 0"),
        (
            "compact_min_freelist_ratio",
            "compact_min_freelist_ratio = 1.5",
        ),
        (
            "compact_min_freelist_ratio",
            "compact_min_freelist_ratio = -0.1",
        ),
        (
            "compact_min_freelist_ratio",
            "compact_min_freelist_ratio = nan",
        ),
        ("max_open_shards", "max_open_shards = 0"),
    ] {
        let bad_toml = format!(
            "[paths]\nroot = \"/tmp/strata\"\n[store.archive]\n{bad}\n[repo.tool]\npath = \"/tmp/repos/tool\"\ndefault_branch = \"main\"\ndeps_dirs = []\n[repo.tool.publish]\nbranch = \"main\"\npush = false\nconfirm = false\n"
        );
        let e = parse(&bad_toml).expect_err(bad);
        assert_eq!(rule(&e), "V18", "{bad}");
        assert_eq!(
            e.detail.as_ref().unwrap()["field"],
            format!("store.archive.{field}"),
            "{bad}"
        );
    }
}
