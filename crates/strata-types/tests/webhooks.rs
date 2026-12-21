use std::path::Path;

use serde_json::json;
use strata_types::{
    Code, Config, DEFAULT_WEBHOOK_EVENTS, StrataError, WEBHOOK_EVENT_TEST, WEBHOOK_EVENTS,
    WebhookConfig, WebhookName, is_subscribable_webhook_event,
};

const BASE: &str = r#"
[paths]
root = "/Volumes/Code/.strata"
[repo.tool]
path = "/Volumes/Code/tool"
default_branch = "main"
deps_dirs = []
publish = { branch = "main", push = true, confirm = false }
"#;
const URL: &str = r#"url = "https://bot.example.com/hook""#;
const SECRET: &str = r#"secret_env = "HOOK_KEY""#;

fn parse(fields: &str) -> Result<Config, StrataError> {
    Config::parse(&format!("{BASE}[webhooks.grok]\n{fields}"))
}

fn hook(extra: &str) -> Result<WebhookConfig, StrataError> {
    let cfg = parse(&format!("{URL}\n{SECRET}\n{extra}"))?;
    Ok(cfg.webhooks.into_values().next().unwrap())
}

fn violation(err: StrataError, rule: &str, field: &str, index: Option<usize>) {
    assert_eq!(err.code, Code::InvalidInput);
    assert_eq!(
        err.detail,
        Some(json!({
            "repo": null, "field": field, "index": index, "rule": rule,
        })),
        "{err}"
    );
}

#[test]
fn defaults_omission_and_round_trip() {
    let cfg = Config::parse(BASE).unwrap();
    assert!(cfg.webhooks.is_empty());
    assert!(!toml::to_string(&cfg).unwrap().contains("webhooks"));

    let cfg = parse(&format!("{URL}\n{SECRET}")).unwrap();
    let h = &cfg.webhooks[&WebhookName::try_from("grok".to_owned()).unwrap()];
    assert_eq!(h.url, "https://bot.example.com/hook");
    assert_eq!(h.secret_env.as_deref(), Some("HOOK_KEY"));
    assert_eq!(h.secret_file, None);
    assert_eq!(h.signature_header, "X-Strata-Signature");
    assert_eq!(h.bearer_env, None);
    assert_eq!(h.bearer_file, None);
    assert!(h.headers.is_empty());
    assert!(h.enabled);
    assert_eq!(
        DEFAULT_WEBHOOK_EVENTS,
        [
            "flow.waiting_human",
            "flow.failed",
            "flow.parked",
            "flow.completed"
        ]
    );
    assert_eq!(h.events, DEFAULT_WEBHOOK_EVENTS);
    let text = toml::to_string(&cfg).unwrap();
    for omitted in ["secret_file", "bearer_env", "bearer_file", "headers"] {
        assert!(!text.contains(omitted));
    }
    assert_eq!(Config::parse(&text).unwrap(), cfg);
}

#[test]
fn explicit_fields_and_credentials_need_no_io() {
    let cfg = parse(
        r#"
url = "https://bot.example.com:443/grok?team=abc"
secret_file = "/Users/you/keys/signing"
signature_header = "X-Hook-Sig"
bearer_env = "_TOKEN2"
headers = { X-Team = "release" }
events = ["step.completed", "review.blocked"]
enabled = false
"#,
    )
    .unwrap();
    let h = cfg.webhooks.values().next().unwrap();
    assert_eq!(
        h.secret_file.as_deref(),
        Some(Path::new("/Users/you/keys/signing"))
    );
    assert_eq!(h.secret_env, None);
    assert_eq!(h.signature_header, "X-Hook-Sig");
    assert_eq!(h.bearer_env.as_deref(), Some("_TOKEN2"));
    assert_eq!(h.headers["X-Team"], "release");
    assert_eq!(h.events, ["step.completed", "review.blocked"]);
    assert!(!h.enabled);
    assert_eq!(Config::parse(&toml::to_string(&cfg).unwrap()).unwrap(), cfg);
    let h = hook(r#"bearer_file = "/Users/you/keys/bearer""#).unwrap();
    assert_eq!(
        h.bearer_file.as_deref(),
        Some(Path::new("/Users/you/keys/bearer"))
    );
}

#[test]
fn url_is_required_and_unknown_fields_are_v11() {
    assert_eq!(parse(SECRET).unwrap_err().detail.unwrap()["rule"], "toml");
    assert_eq!(
        hook("typo = true").unwrap_err().detail.unwrap()["rule"],
        "V11"
    );
}

#[test]
fn w1_names_validate_as_keys_and_plain_strings() {
    for raw in ["A", "9-Bot_1.v2", &"a".repeat(64)] {
        let name = WebhookName::try_from(raw.to_owned()).unwrap();
        assert_eq!(name.as_str(), raw);
        assert_eq!(name.to_string(), raw);
        assert_eq!(json!(name), raw);
        let cfg = Config::parse(&format!("{BASE}[webhooks.\"{raw}\"]\n{URL}\n{SECRET}")).unwrap();
        assert!(cfg.webhooks.contains_key(&name));
    }
    for raw in [
        "",
        ".x",
        "-x",
        "_x",
        "a/b",
        "bad name",
        "café",
        &"a".repeat(65),
    ] {
        assert!(WebhookName::try_from(raw.to_owned()).is_err());
        assert!(serde_json::from_value::<WebhookName>(json!(raw)).is_err());
        let err =
            Config::parse(&format!("{BASE}[webhooks.\"{raw}\"]\n{URL}\n{SECRET}")).unwrap_err();
        violation(err, "W1", &format!("webhooks.{raw}"), None);
    }
}

#[test]
fn w1_eight_hooks_including_disabled_ones() {
    let mut text = BASE.to_owned();
    for i in 0..8 {
        text.push_str(&format!("[webhooks.h{i}]\n{URL}\n{SECRET}\n"));
    }
    let mut cfg = Config::parse(&text).unwrap();
    assert_eq!(cfg.webhooks.len(), 8);
    text.push_str(&format!(
        "[webhooks.extra]\n{URL}\n{SECRET}\nenabled = false"
    ));
    violation(Config::parse(&text).unwrap_err(), "W1", "webhooks", None);
    cfg.webhooks.insert(
        WebhookName::try_from("extra".to_owned()).unwrap(),
        hook("enabled = false").unwrap(),
    );
    violation(cfg.validate().unwrap_err(), "W1", "webhooks", None);
}

#[test]
fn w2_https_or_an_exact_http_loopback_host() {
    let with_url = |url: &str| parse(&format!("url = {}\n{SECRET}", toml::Value::from(url)));
    let limit = format!("https://a/{}", "é".repeat(1019));
    assert_eq!(limit.len(), 2048);
    for url in [
        "https://host",
        "https://host?who=a@b",
        "https://bot.example.com:8443/@me?q=%23",
        "https://[2001:db8::1]:443/hook",
        "http://127.0.0.1:8080/hook",
        "http://[::1]:8080/hook",
        "http://[::1]",
        "http://localhost/hook",
        "http://LoCaLhOsT:8080?x=1",
        &limit,
    ] {
        with_url(url).unwrap_or_else(|e| panic!("{url}: {e:?}"));
    }
    for url in [
        "",
        "https://",
        "https:///path",
        "https://?query",
        "https://:443/path",
        "https://[]",
        "ftp://localhost/",
        "http://example.com/hook",
        "http://127.0.0.2/",
        "http://[::2]",
        "http://::1/",
        "http://localhost.evil/",
        "http://127.0.0.1.evil/",
        "http://[::1]evil",
        "http://localhost:80.evil",
        "http://localhost:65536",
        "http://localhost:",
        "https://user@host/",
        "http://localhost@evil/",
        "https://host/#frag",
        "https://host#",
        "https://host/a b",
        "https://host/\t",
        "https://host/\u{7f}",
        "https://host/\u{a0}",
        &format!("{limit}x"),
    ] {
        violation(with_url(url).unwrap_err(), "W2", "webhooks.grok.url", None);
    }
}

#[test]
fn w3_one_signing_source_even_when_disabled_and_optional_bearer() {
    violation(
        parse(&format!("{URL}\nenabled = false")).unwrap_err(),
        "W3",
        "webhooks.grok.secret_env",
        None,
    );
    violation(
        hook(r#"secret_file = "/keys/signing""#).unwrap_err(),
        "W3",
        "webhooks.grok.secret_env",
        None,
    );
    violation(
        hook("bearer_env = 'TOKEN'\nbearer_file = '/keys/token'").unwrap_err(),
        "W3",
        "webhooks.grok.bearer_env",
        None,
    );
}

#[test]
fn w4_environment_variable_syntax_for_both_sources() {
    for field in ["secret_env", "bearer_env"] {
        let signing = if field == "secret_env" { "" } else { SECRET };
        let with_env = |env: &str| parse(&format!("{URL}\n{signing}\n{field} = '{env}'"));
        for env in ["_", "_abc", "KEY_1", "a"] {
            with_env(env).unwrap();
        }
        for env in ["", "1KEY", "A-B", "A.B", "KÉY", "$KEY", "KEY "] {
            violation(
                with_env(env).unwrap_err(),
                "W4",
                &format!("webhooks.grok.{field}"),
                None,
            );
        }
    }
}

#[test]
fn w5_files_must_be_absolute_without_home_expansion() {
    for path in ["", "keys/token", "~/key"] {
        violation(
            parse(&format!("{URL}\nsecret_file = '{path}'")).unwrap_err(),
            "W5",
            "webhooks.grok.secret_file",
            None,
        );
        violation(
            hook(&format!("bearer_file = '{path}'")).unwrap_err(),
            "W5",
            "webhooks.grok.bearer_file",
            None,
        );
    }
}

#[test]
fn w6_http_tokens_and_reserved_names_apply_to_both_header_kinds() {
    let token = "!#$%&'*+-.^_`|~0aZ";
    hook(&format!(
        "signature_header = \"{token}\"\nheaders = {{ \"X-{token}\" = 'ok' }}"
    ))
    .unwrap();
    for key in [
        "",
        "X Bad",
        "X:Bad",
        "X/Y",
        "X-É",
        "hOsT",
        "CONTENT-LENGTH",
        "content-type",
        "transfer-encoding",
        "CONNECTION",
        "user-agent",
        "authorization",
        "X-STRATA-EVENT",
        "x-strata-event-id",
        "x-strata-delivery-attempt",
    ] {
        violation(
            hook(&format!("signature_header = '{key}'")).unwrap_err(),
            "W6",
            "webhooks.grok.signature_header",
            None,
        );
        violation(
            hook(&format!("headers = {{ '{key}' = 'value' }}")).unwrap_err(),
            "W6",
            &format!("webhooks.grok.headers.{key}"),
            None,
        );
    }
}

#[test]
fn w6_custom_headers_cannot_overwrite_the_signature() {
    for (extra, key) in [
        ("", "x-strata-SIGNATURE"),
        ("signature_header = 'X-Mac'", "X-MAC"),
    ] {
        violation(
            hook(&format!("{extra}\nheaders = {{ {key} = 'x' }}")).unwrap_err(),
            "W6",
            &format!("webhooks.grok.headers.{key}"),
            None,
        );
    }
}

#[test]
fn w7_header_values_have_a_byte_limit_and_no_line_breaks_or_nul() {
    let with_header = |value: &str| {
        hook(&format!(
            "headers = {{ X-Token = {} }}",
            toml::Value::from(value)
        ))
    };
    let limit = "é".repeat(512);
    with_header(&limit).unwrap();
    with_header("\t").unwrap();
    for value in [
        "private\rv",
        "private\nv",
        "private\0v",
        &format!("{limit}x"),
    ] {
        let err = with_header(value).unwrap_err();
        assert!(!format!("{err:?}").contains("private"));
        violation(err, "W7", "webhooks.grok.headers.X-Token", None);
    }
}

#[test]
fn w8_closed_list_is_unique_and_excludes_test_deliveries() {
    let all = [
        "flow.waiting_human",
        "flow.failed",
        "flow.parked",
        "flow.completed",
        "review.blocked",
        "deps.proposal_created",
        "step.completed",
        "deps.proposal_approved",
        "deps.proposal_rejected",
        "deps.proposal_applied",
    ];
    assert_eq!(WEBHOOK_EVENTS, all);
    assert!(all.iter().all(|e| is_subscribable_webhook_event(e)));
    assert_eq!(
        hook(&format!("events = {}", json!(all))).unwrap().events,
        all
    );
    assert!(hook("events = []").unwrap().events.is_empty());
    assert_eq!(WEBHOOK_EVENT_TEST, "webhook.test");
    for event in [
        WEBHOOK_EVENT_TEST,
        "Flow.failed",
        "unknown",
        "",
        "deps.proposal_pending",
        "deps.proposal_Approved",
        "deps.proposal_superseded",
    ] {
        assert!(!is_subscribable_webhook_event(event));
        violation(
            hook(&format!("events = ['flow.failed', '{event}']")).unwrap_err(),
            "W8",
            "webhooks.grok.events",
            Some(1),
        );
    }
    violation(
        hook("events = ['flow.failed', 'flow.completed', 'flow.failed']").unwrap_err(),
        "W8",
        "webhooks.grok.events",
        Some(2),
    );
}

#[test]
fn debug_shows_only_scheme_host_and_masked_headers() {
    let mut cfg = parse(
        r#"
url = "https://bot.example.com:8443/private-path?token=query-secret"
secret_env = "SIGN_KEY"
headers = { X-Token = "header-secret", X-Other = "other-secret" }
"#,
    )
    .unwrap();
    let debug = format!("{cfg:?}");
    assert!(debug.contains("https://bot.example.com"));
    assert!(debug.contains(r#""X-Token": "***""#));
    assert!(debug.contains(r#""X-Other": "***""#));
    for hidden in [
        "8443",
        "private-path",
        "query-secret",
        "header-secret",
        "other-secret",
    ] {
        assert!(!debug.contains(hidden), "{debug}");
    }
    let h = cfg.webhooks.values_mut().next().unwrap();
    h.url = "https://user:password@bot.example.com/hidden".to_owned();
    let debug = format!("{h:#?}");
    for hidden in ["user", "password", "hidden", "header-secret"] {
        assert!(!debug.contains(hidden));
    }
    violation(cfg.validate().unwrap_err(), "W2", "webhooks.grok.url", None);
}
