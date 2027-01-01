//! CLI -> in-process daemon -> real curl -> loopback. Only synthetic credentials.
mod support;

use std::fs::{self, OpenOptions, Permissions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use clap::Parser;
use git_strata::args::Cli;
use serde_json::{Value, json};
use strata_notify::{SecretSource, load_secret, sign};
use strata_types::WebhookName;
use support::live::Live;
use support::{FakeDaemon, Home, Run};

const KEY: &str = "synthetic-cli-signing-canary";
const TOKEN: &str = "synthetic-cli-bearer-canary";
const ROUTE: &str = "/cli-path-canary?cli-query-canary";
const UNSET: &str = "GIT_STRATA_WEBHOOK_CLI_FIXTURE_758C2_UNSET";
const ID: &str = "rc2-20261218-deps-612";

fn fixture() -> (Live, TcpListener) {
    let live = Live::new(&["tool"], &[]);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let dir = live.home.config_dir();
    let mut config = OpenOptions::new()
        .append(true)
        .open(dir.join("config.toml"))
        .unwrap();
    let url = format!("http://{}{ROUTE}", listener.local_addr().unwrap());
    for (name, value) in [("key", KEY), ("token", TOKEN)] {
        let path = dir.join(name);
        fs::write(&path, value).unwrap();
        fs::set_permissions(path, Permissions::from_mode(0o600)).unwrap();
    }
    for hook in ["bot", "quiet"] {
        writeln!(
            config,
            r#"
[webhooks.{hook}]
url = {url:?}
secret_file = {:?}
bearer_file = {:?}
headers = {{ X-Team = "cli-header-canary" }}"#,
            dir.join("key"),
            dir.join("token")
        )
        .unwrap();
    }
    writeln!(
        config,
        r#"events = []
[webhooks.unset]
url = {url:?}
secret_env = {UNSET:?}
events = []"#
    )
    .unwrap();
    (live, listener)
}

struct Post {
    body: Value,
    bytes: usize,
    hex: String,
}

// Bound accept and both directions of the exchange, even when a test fails.
fn receive(listener: &TcpListener, code: u16) -> Post {
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            _ => panic!("missing loopback webhook POST"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut r = BufReader::new(&stream);
    let mut headers = String::new();
    while !headers.ends_with("\r\n\r\n") {
        assert!(r.read_line(&mut headers).unwrap() > 0 && headers.len() <= 16384);
    }
    assert!(headers.starts_with(&format!("POST {ROUTE} HTTP/1.1\r\n")));
    let header = |name: &str| {
        headers
            .lines()
            .filter_map(|l| l.split_once(": "))
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .unwrap()
            .1
    };
    let bytes: usize = header("Content-Length").parse().unwrap();
    assert!(bytes <= 4095);
    let mut raw = vec![0; bytes];
    r.read_exact(&mut raw).unwrap();
    assert!(header("Authorization") == format!("Bearer {TOKEN}"));
    assert!(header("X-Team") == "cli-header-canary");
    assert_eq!(header("X-Strata-Delivery-Attempt"), "1");
    let signature = header("X-Strata-Signature");
    let (t, hex) = signature
        .strip_prefix("t=")
        .unwrap()
        .split_once(",v1=")
        .unwrap();
    let source = SecretSource {
        hook: &WebhookName::try_from("bot".to_owned()).unwrap(),
        secret_env: Some("MOCK_SIGNING_KEY"),
        secret_file: None,
    };
    let key = load_secret(&source, &|_| Some(KEY.into())).unwrap();
    assert!(signature == sign(&key, t.parse().unwrap(), &raw));
    let body: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(body["event"], header("X-Strata-Event"));
    assert_eq!(body["event_id"], header("X-Strata-Event-Id"));
    let reply = "cli-response-canary";
    write!(
        stream,
        "HTTP/1.1 {code} Response\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    )
    .unwrap();
    Post {
        body,
        bytes,
        hex: hex.to_owned(),
    }
}

fn post(live: &Live, listener: &TcpListener, args: &[&str], code: u16) -> (Run, Post) {
    thread::scope(|s| {
        let receiver = s.spawn(|| receive(listener, code));
        (live.run(args), receiver.join().unwrap())
    })
}

// The delivery and RPC threads do not inherit a thread-local subscriber.
#[derive(Clone, Default)]
struct Trace(Arc<Mutex<String>>);

impl tracing::Subscriber for Trace {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::Id {
        tracing::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::Id, _: &tracing::Id) {}
    fn enter(&self, _: &tracing::Id) {}
    fn exit(&self, _: &tracing::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut text = self.0.lock().unwrap();
        event.record(
            &mut |_: &tracing::field::Field, value: &dyn std::fmt::Debug| {
                text.push_str(&format!("{value:?}"));
            },
        );
    }
}

#[test]
fn flow_stops_send_signed_diagnostics_for_the_failed_attempt_only() {
    let (live, listener) = fixture();
    let dir = live.home.config_dir();
    let config = dir.join("config.toml");
    let check = "sh typecheck.sh --token ghp_command_canary";
    let text = fs::read_to_string(&config).unwrap().replace(
        "[repo.tool]\n",
        &format!("[repo.tool]\nchecks = [{check:?}]\n"),
    );
    fs::write(config, text).unwrap();
    fs::create_dir_all(dir.join("flows")).unwrap();
    let flow = |test: &str| {
        let f = json!({"name":"diagnose", "schema_version":1, "repo":"tool",
            "strict_publish":{"paths":{"tool":["typecheck.sh"]}, "tests":["test"]},
            "vars":{"value":"plain-var-canary"}, "env":{"SERVICE":"plain-env-canary"},
            "defaults":{"error_policy":"abort"},
            "steps":[
                {"name":"test","run":test,"env":{"OUTPUT_NAME":"filename-canary"}},
                {"name":"review","review_loop":{"scope":"code","max_rounds":1,
                    "review":{"run":"{{ strata_bin }} handoff verdict --run {{ run_id }} --review 1:code --evidence {{ review.evidence }} --status approved"},
                    "fix":{"run":"false"}}},
                {"name":"publish","gate":"publish"}
            ]
        });
        fs::write(dir.join("flows/diagnose.json"), f.to_string()).unwrap();
    };
    live.serve_with_background(|_| {
        let session = live.new_session("hook-diag", "tool");
        support::live::write(&live.ws(&session, "tool"), "typecheck.sh",
            b"echo first-line\nprintf '%010000d' 1\necho\necho 'Authorization: Bearer auth-canary'\necho 'https://u:url-canary@host.invalid/private'\necho 'plain-var-canary plain-env-canary'\necho final-diagnostic\nexit 23\n");
        let args = ["flow","run","diagnose","--session",session.as_str()];
        flow("echo generated > tsconfig.tsbuildinfo; touch \"$OUTPUT_NAME\"; exit 2");
        let parked = live.run(&args);
        assert_eq!(parked.reason(), "flow_parked", "{parked:?}");
        let body = receive(&listener, 200).body;
        assert_eq!(body["schema_version"], 1);
        assert_eq!(body["event"], "flow.parked");
        assert_eq!(body["step_reason"], "candidate_changed", "{body:#}");
        assert_eq!(body["exit_code"], 2);
        assert!(body.get("signal").is_none());
        assert_eq!(body["changed_paths"], json!(["[redacted]", "src/tool/tsconfig.tsbuildinfo"]));
        assert_eq!(body["changed_path_count"], 2);
        assert!(!body.to_string().contains("filename-canary"));
        assert_eq!(body["plan_id"], parked.env()["error"]["detail"]["plan_id"]);
        assert_ne!(body["plan_id"], parked.env()["data"]["plan_id"]);
        assert_eq!(body["error"]["code"], "Drift");
        assert_eq!(body["error"]["reason"], "candidate_changed");
        assert!(body["summary"].as_str().unwrap().contains("$STRATA_FLOW_OUTPUT_DIR"));
        let path = Path::new(body["log_path"].as_str().unwrap());
        assert!(path.is_file() && path.ends_with("steps/01-test/run.log"));

        flow("true");
        let failed = live.run(&args);
        assert_eq!(failed.err_code(), "CheckFailed", "{failed:?}");
        let body = receive(&listener, 200).body;
        assert_eq!(body["event"], "flow.failed");
        assert_eq!(body["step_reason"], "publish_failed", "{body:#}");
        assert_eq!(body["plan_id"], failed.env()["data"]["plan_id"]);
        assert_eq!(body["exit_code"], 23);
        assert_eq!(body["error"]["code"], "CheckFailed");
        let message = body["error"]["message"].as_str().unwrap();
        assert!(message.len() <= 1024 && message.contains("sh typecheck.sh"), "{message}");
        assert!(message.ends_with("final-diagnostic"), "{message}");
        let path = Path::new(body["log_path"].as_str().unwrap());
        assert!(path.is_file() && path.ends_with("steps/03-publish/run.log"));
        assert!(body.get("changed_paths").is_none());
        let log = fs::read_to_string(path).unwrap();
        let status = live.run(&["flow", "status", body["run_id"].as_str().unwrap()]).ok();
        for hidden in ["first-line", "ghp_command_canary", "auth-canary", "url-canary", "plain-var-canary", "plain-env-canary", KEY, TOKEN] {
            assert!(!body.to_string().contains(hidden), "leaked {hidden}");
            assert!(!failed.stdout.contains(hidden), "CLI leaked {hidden}");
            assert!(!log.contains(hidden), "publish log leaked {hidden}");
            assert!(!status.to_string().contains(hidden), "status leaked {hidden}");
        }
    });
}

#[test]
fn webhook_signed_emit_dedup_sync_test_and_redaction() {
    let trace = Trace::default();
    tracing::subscriber::set_global_default(trace.clone()).unwrap();
    let (live, listener) = fixture();
    let dir = live.home.config_dir();
    let audit = dir.join("webhook-audit.jsonl");
    let outbox = dir.join("webhook-outbox.jsonl");
    let mut signatures = Vec::new();
    let mut runs = Vec::new();
    live.serve_with_background(|_| {
        let args = [
            "webhook",
            "emit",
            "--event",
            "flow.waiting_human",
            "--flow",
            "release-chain2",
            "--ticket",
            "10033",
            "--status",
            "waiting_human",
            "--reason",
            "deps_pending",
            "--gate",
            "deps_approve",
            "--action",
            "git-strata deps approve 612",
            "--summary",
            "hub: proposal 612 needs approval",
            "--event-id",
            ID,
            "--hook",
            "bot",
            "--hook",
            "quiet",
        ];
        let (sent, first) = post(&live, &listener, &args, 200);
        assert_eq!(
            sent.ok(),
            json!({"event_id": ID, "bytes":first.bytes, "clipped":[],
            "deliveries":[{"hook":"bot","state":"queued"},
                          {"hook":"quiet","state":"skipped","why":"not_subscribed"}]})
        );
        assert!(sent.stderr.is_empty());
        assert_eq!(first.body["event"], "flow.waiting_human");
        assert_eq!(first.body["event_id"], ID);
        assert_eq!(first.body["flow"], "release-chain2");
        assert_eq!(first.body.get("run_id"), Some(&Value::Null));
        assert_eq!(first.body.get("handoff_manifest"), Some(&Value::Null));
        assert_eq!(first.body["ticket"], "10033");
        assert_eq!(first.body["status"], "waiting_human");
        assert_eq!(first.body["reason"], "deps_pending");
        assert_eq!(
            first.body["action_required"],
            json!({"gate":"deps_approve",
            "command":"git-strata deps approve 612", "resume":null, "see":null})
        );
        assert_eq!(first.body["summary"], "hub: proposal 612 needs approval");
        signatures.push(first.hex);
        let duplicate = live.run(&args);
        assert_eq!(duplicate.ok()["deliveries"][0]["state"], "deduped");
        runs.extend([sent, duplicate]);

        let summary = r#"测试 "quote" \path"#;
        let (sync, second) = post(
            &live,
            &listener,
            &[
                "webhook",
                "emit",
                "--event",
                "flow.completed",
                "--summary",
                summary,
                "--sync",
                "--hook",
                "bot",
            ],
            200,
        );
        let data = sync.ok();
        assert_eq!(
            data["deliveries"],
            json!([{"hook":"bot","state":"delivered"}])
        );
        assert_eq!(data["bytes"], second.bytes);
        assert_eq!(data["event_id"], second.body["event_id"]);
        assert!(data["event_id"].as_str().unwrap().starts_with("evt-"));
        assert_eq!(second.body["summary"], summary);
        assert!(second.body["action_required"].is_null());
        signatures.push(second.hex);
        runs.push(sync);

        let before = fs::read(&outbox).unwrap();
        for code in [200, 401, 503] {
            // Even the hook with an empty event list accepts a signed probe.
            let (probe, request) = post(&live, &listener, &["webhook", "test", "quiet"], code);
            let data = if code == 200 {
                probe.ok()
            } else {
                if code == 401 {
                    assert_eq!(probe.err_code(), "InvalidInput");
                    assert_eq!(probe.reason(), "webhook_rejected");
                } else {
                    assert_eq!(probe.err_code(), "Busy");
                    assert_eq!(probe.reason(), "webhook_delivery_failed");
                    assert_eq!(probe.env()["error"]["detail"]["retry_safe"], true);
                }
                let envelope = probe.env();
                assert_eq!(envelope["data"], envelope["error"]["detail"]["diagnostic"]);
                envelope["data"].clone()
            };
            assert_eq!(data["hook"], "quiet");
            assert_eq!(
                data["url"],
                json!({"scheme":"http", "host":"127.0.0.1",
                "port":listener.local_addr().unwrap().port(), "path":"<redacted>"})
            );
            for (key, file) in [("secret", "key"), ("bearer", "token")] {
                assert_eq!(
                    data[key],
                    json!({"source":"file","path":dir.join(file),
                    "present":true,"mode":"0600","owner_ok":true})
                );
            }
            assert_eq!(data["headers"], json!(["X-Team"]));
            assert_eq!(data["events"], json!([]));
            assert_eq!(data["signature_header"], "X-Strata-Signature");
            assert_eq!(data["request"]["event"], "webhook.test");
            assert_eq!(request.body["event"], "webhook.test");
            assert_eq!(data["request"]["event_id"], request.body["event_id"]);
            assert_eq!(data["request"]["bytes"], request.bytes);
            let t = data["request"]["signed_at"].as_u64().unwrap();
            assert_eq!(data["request"]["signature"], format!("t={t},v1=<redacted>"));
            assert_eq!(data["response"]["http_status"], code);
            assert_eq!(data["response"]["ok"], code == 200);
            assert!(data["response"]["duration_ms"].is_u64());
            assert!(data["audit_error"].is_null());
            runs.push(probe);
            signatures.push(request.hex);
        }
        assert!(before == fs::read(&outbox).unwrap());
    });
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    let audit = fs::read_to_string(audit).unwrap();
    let outbox = fs::read_to_string(outbox).unwrap();
    let alerts = live.alerts.lock().unwrap().join("\n");
    let trace = trace.0.lock().unwrap();
    assert!(trace.contains(ID) && trace.contains("test_failed"));
    assert!(outbox.contains(ID) && audit.contains(ID));
    let clean = |text: &str| {
        for canary in [
            KEY,
            TOKEN,
            "cli-path-canary",
            "cli-query-canary",
            "cli-header-canary",
            "cli-response-canary",
        ] {
            assert!(!text.contains(canary), "webhook canary leaked");
        }
        for hex in &signatures {
            assert!(!text.contains(hex), "webhook signature leaked");
        }
    };
    for run in runs {
        clean(&run.stdout);
        clean(&run.stderr);
    }
    for sink in [&audit, &outbox, &alerts, &*trace] {
        clean(sink);
    }
}

#[test]
fn webhook_test_credential_failures_keep_diagnostic_without_posting() {
    let (live, listener) = fixture();
    let key = live.home.config_dir().join("key");
    fs::remove_file(&key).unwrap();
    live.serve(|_| {
        let probe = |name, code, reason| {
            let run = live.run(&["webhook", "test", name]);
            assert_eq!(run.err_code(), code);
            assert_eq!(run.reason(), reason);
            let envelope = run.env();
            let data = &envelope["data"];
            assert_eq!(data, &envelope["error"]["detail"]["diagnostic"]);
            assert_eq!(data["hook"], name);
            assert_eq!(data["request"]["event"], "webhook.test");
            assert!(data["request"]["signed_at"].is_null());
            assert!(data["request"]["signature"].is_null());
            assert_eq!(
                data["response"],
                json!({"ok":false,"http_status":null,"duration_ms":null})
            );
            for canary in [KEY, TOKEN, "cli-path-canary", "cli-header-canary"] {
                assert!(!run.stdout.contains(canary) && !run.stderr.contains(canary));
            }
            data["secret"].clone()
        };
        assert_eq!(
            probe("bot", "NoSuchPath", "webhook_secret_missing"),
            json!({"source":"file","path":key,"present":false,"mode":null,"owner_ok":null})
        );
        fs::write(&key, KEY).unwrap();
        fs::set_permissions(&key, Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            probe("bot", "InvalidInput", "webhook_secret_mode"),
            json!({"source":"file","path":key,"present":true,"mode":"0644","owner_ok":true})
        );
        assert_eq!(
            probe("unset", "InvalidInput", "webhook_secret_env_unset"),
            json!({"source":"env","name":UNSET,"present":false})
        );
        let unknown = live.run(&["webhook", "test", "unknown"]);
        assert_eq!(unknown.err_code(), "InvalidInput");
        assert_eq!(unknown.reason(), "webhook_hook");
        assert_eq!(unknown.env()["data"], json!({}));
    });
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

#[test]
fn stopped_event_text_is_masked_before_a_legacy_daemon_gets_the_request() {
    let home = Home::new();
    let daemon = FakeDaemon::start(&home.socket(), |q| {
        if q["method"] == "daemon_status" {
            return json!({"id":q["id"], "ok":true, "data":{"features":["webhook.emit"]}});
        }
        json!({"id":q["id"], "ok":true, "data":{"deliveries":[]}})
    });
    let verdict = json!({
        "schema_version":1, "kind":"review", "round":1, "scope":"code",
        "status":"changes_requested", "blocking":1, "summary":"--password verdict-canary\nfix it"
    });
    fs::write(home.path().join("verdict.json"), verdict.to_string()).unwrap();
    home.run(&[
        "webhook",
        "emit",
        "--event",
        "flow.parked",
        "--dry-run",
        "--summary",
        "TOKEN=summary-canary\nneeds review",
        "--reason",
        "ghp_reason_canary",
        "--verdict-file",
        "verdict.json",
    ])
    .ok();
    let requests = daemon.operations();
    assert_eq!(requests.len(), 1);
    let params = &requests[0]["params"];
    assert!(!params.to_string().contains("canary"), "{params}");
    assert_eq!(params["verdict"]["summary"], "[redacted]\nfix it");
    assert_eq!(params["summary"], "[redacted]\nneeds review");
    assert!(params.get("diagnostics").is_none());
}

#[test]
fn webhook_dry_run_projects_explicit_files_without_inferring_a_run() {
    let (live, listener) = fixture();
    let home = live.home.path();
    fs::write(home.join("summary"), "a".repeat(64 * 1024)).unwrap();
    let verdict = json!({
        "schema_version":1,"run_id":"r-k3q7xm2abc","kind":"review", "round":2,"scope":"code",
        "status":"blocked","blocking":3,"non_blocking":5,"summary":"  Three\n blockers  ",
        "findings":"private-findings.md", "created":"2026-12-18T20:52:19Z"
    });
    let file = home.join("verdict.json");
    fs::write(&file, format!("{:<2048}", verdict.to_string())).unwrap();
    live.serve_with_background(|_| {
        let args = [
            "webhook",
            "emit",
            "--event",
            "flow.failed",
            "--summary-file",
            "summary",
            "--verdict-file",
            "verdict.json",
            "--step",
            "02-review",
            "--resume",
            "do next",
            "--sync",
            "--dry-run",
        ];
        let preview = live.run(&args);
        let data = preview.ok();
        assert!(preview.stderr.is_empty());
        assert_eq!(data["deliveries"], json!([]));
        assert_eq!(data["clipped"], json!(["summary"]));
        let body = &data["body"];
        assert_eq!(body["summary"].as_str().unwrap().len(), 1024);
        assert_eq!(
            body["verdict"],
            json!({"kind":"review","round":2,"scope":"code","status":"blocked",
            "blocking":3,"summary":"Three blockers","path":"verdict.json"})
        );
        assert_eq!(body.get("run_id"), Some(&Value::Null));
        assert_eq!(body["step"], "02-review");
        assert_eq!(
            body["action_required"],
            json!({"gate":null,"command":null,"resume":"do next","see":null})
        );
        for field in ["flow", "session", "ticket", "handoff_manifest"] {
            assert_eq!(body.get(field), Some(&Value::Null));
        }
        // The v2 proof stays local. Webhook subscribers see the same fields.
        let mut bound = verdict.clone();
        bound["schema_version"] = json!(2);
        bound["findings"] = json!("findings.md");
        bound["version"] = json!({
            "plan_id": "plan-abcdefgh", "inputs": "d".repeat(64),
            "repos": {"tool": {"tree": "a".repeat(40), "base_tree": "b".repeat(40)}}
        });
        fs::write(&file, bound.to_string()).unwrap();
        assert_eq!(live.run(&args).ok()["body"]["verdict"], body["verdict"]);
        fs::write(
            &file,
            json!({"schema_version":1, "kind":"step", "status":"ok",
            "summary":"done", "artifacts":[{"name":"bundle","path":"private-artifact"}]})
            .to_string(),
        )
        .unwrap();
        let step = live
            .run(&[
                "webhook",
                "emit",
                "--event",
                "step.completed",
                "--session",
                "s-abcdefgh",
                "--verdict-file",
                "verdict.json",
                "--dry-run",
            ])
            .ok();
        assert_eq!(step["body"]["session"], "s-abcdefgh");
        assert_eq!(
            step["body"]["verdict"],
            json!({"kind":"step","status":"ok","round":null,"scope":null,
            "blocking":null,"summary":"done","path":"verdict.json"})
        );
        let skipped = live.run(&[
            "webhook",
            "emit",
            "--event",
            "step.completed",
            "--hook",
            "bot",
        ]);
        assert_eq!(skipped.ok()["deliveries"], json!([]));
        assert!(skipped.stderr.is_empty());
        assert!(!live.home.config_dir().join("webhook-outbox.jsonl").exists());
    });
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

#[test]
fn webhook_run_supplements_explicit_fields_and_projects_only_the_selected_verdict() {
    let (live, _listener) = fixture();
    live.serve(|_| {
        let session = live.new_session("T-123", "tool");
        let init = live
            .run(&[
                "handoff",
                "init",
                "--session",
                session.as_str(),
                "--flow",
                "release",
                "--ticket",
                "T-snapshot",
            ])
            .ok();
        let id = init["run_id"].as_str().unwrap();
        let dir = live.root.join("handoff").join(id);
        let manifest = dir.join("manifest.json");
        let step = live
            .run(&[
                "handoff",
                "verdict",
                "--run",
                id,
                "--step",
                "build",
                "--status",
                "ok",
                "--summary",
                "Built",
                "--artifact",
                "bundle=private-artifact",
            ])
            .ok();
        let review = live
            .run(&[
                "handoff",
                "verdict",
                "--run",
                id,
                "--review",
                "2:code",
                "--status",
                "blocked",
                "--blocking",
                "3",
                "--non-blocking",
                "5",
                "--summary",
                "Check tests",
            ])
            .ok();
        let before = fs::read(&manifest).unwrap();
        let inode = fs::metadata(&manifest).unwrap().ino();
        fs::remove_file(dir.join(".lock")).unwrap();
        let preview = |extra: &[&str]| {
            let mut args = vec![
                "webhook",
                "emit",
                "--event",
                "flow.failed",
                "--run",
                id,
                "--dry-run",
            ];
            args.extend_from_slice(extra);
            let run = live.run(&args);
            for canary in [
                KEY,
                TOKEN,
                "cli-path-canary",
                "cli-header-canary",
                "private-artifact",
            ] {
                assert!(!run.stdout.contains(canary) && !run.stderr.contains(canary));
            }
            let data = run.ok();
            let body = &data["body"];
            assert_eq!(body["run_id"], id);
            assert_eq!(body["handoff_manifest"], json!(manifest));
            body.clone()
        };
        let body = preview(&[]);
        assert_eq!(body["flow"], "release");
        assert_eq!(body["session"], session.as_str());
        assert_eq!(body["ticket"], "T-snapshot");
        assert_eq!(body.get("verdict"), Some(&Value::Null));

        let body = preview(&[
            "--verdict-file",
            step["path"].as_str().unwrap(),
            "--ticket",
            "T-explicit",
        ]);
        assert_eq!(body["flow"], "release");
        assert_eq!(body["session"], session.as_str());
        assert_eq!(body["ticket"], "T-explicit");
        assert_eq!(
            body["verdict"],
            json!({"kind":"step","status":"ok","round":null,
            "scope":null,"blocking":null,"summary":"Built","path":step["path"]})
        );

        let body = preview(&[
            "--verdict-file",
            review["path"].as_str().unwrap(),
            "--flow",
            "other",
            "--session",
            "s-abcdefgh",
            "--ticket",
            "T-456",
        ]);
        assert_eq!(body["flow"], "other");
        assert_eq!(body["session"], "s-abcdefgh");
        assert_eq!(body["ticket"], "T-456");
        assert_eq!(
            body["verdict"],
            json!({"kind":"review","status":"blocked","round":2,
            "scope":"code","blocking":3,"summary":"Check tests","path":review["path"]})
        );
        assert_eq!(fs::metadata(&manifest).unwrap().ino(), inode);
        assert_eq!(fs::read(&manifest).unwrap(), before);
        assert!(!dir.join(".lock").exists());
    });
}

#[test]
fn webhook_run_allows_unbound_verdict_but_rejects_a_different_run() {
    let live = Live::new(&["tool"], &[]);
    live.serve(|_| {
        let init = live.run(&["handoff", "init"]).ok();
        let other = live.run(&["handoff", "init"]).ok();
        let args = [
            "webhook",
            "emit",
            "--event",
            "step.completed",
            "--dry-run",
            "--run",
            init["run_id"].as_str().unwrap(),
            "--verdict-file",
            "verdict.json",
        ];
        let path = live.home.path().join("verdict.json");
        let mut verdict = json!({"schema_version":1,"kind":"step","status":"ok"});
        fs::write(&path, verdict.to_string()).unwrap();
        let preview = live.run(&args);
        let body = &preview.ok()["body"];
        assert_eq!(preview.stderr, "note: no webhooks configured\n");
        assert_eq!(body["handoff_manifest"], init["manifest"]);
        for field in ["flow", "session", "ticket"] {
            assert_eq!(body.get(field), Some(&Value::Null));
        }
        assert_eq!(body["verdict"]["path"], "verdict.json");

        verdict["run_id"] = other["run_id"].clone();
        fs::write(path, verdict.to_string()).unwrap();
        let error = live.run(&args);
        assert_eq!(error.err_code(), "InvalidInput");
        assert_eq!(error.reason(), "verdict_schema");
    });
}

#[test]
fn webhook_run_rejects_missing_invalid_or_linked_handoffs_before_emit() {
    let live = Live::new(&["tool"], &[]);
    live.serve(|_| {
        let reject = |id: &str, code: &str, reason: &str| {
            let run = live.run(&["webhook", "emit", "--event", "flow.failed", "--run", id]);
            assert!(!run.stdout.contains(KEY) && !run.stderr.contains(KEY));
            assert_eq!(run.err_code(), code);
            assert_eq!(run.reason(), reason);
        };
        let parent = live.root.join("handoff");
        reject("../bad", "InvalidInput", "webhook_run_id");
        reject("r-abcdefgh10", "InvalidInput", "webhook_run_id");
        reject("r-k3q7xm2abc", "NoSuchPath", "handoff_run");
        assert!(!parent.exists());
        let init = live.run(&["handoff", "init"]).ok();
        let id = init["run_id"].as_str().unwrap();
        let dir = parent.join(id);
        let path = dir.join("manifest.json");
        let original = live.sb.join("original.json");
        fs::rename(&path, &original).unwrap();
        fs::remove_file(dir.join(".lock")).unwrap();
        reject(id, "NoSuchPath", "handoff_io");
        symlink(&original, &path).unwrap();
        reject(id, "InvalidInput", "handoff_io");
        fs::remove_file(&path).unwrap();
        fs::write(&path, vec![b' '; 256 * 1024 + 1]).unwrap();
        reject(id, "TooLarge", "handoff_size");
        fs::write(&path, r#"{"schema_version":2}"#).unwrap();
        reject(id, "Unsupported", "handoff_schema");
        let valid: Value = serde_json::from_slice(&fs::read(&original).unwrap()).unwrap();
        for (field, value) in [
            ("unknown", KEY),
            ("run_id", "r-abcdefghij"),
            ("root", "/wrong"),
        ] {
            let mut bad = valid.clone();
            bad[field] = json!(value);
            fs::write(&path, bad.to_string()).unwrap();
            reject(id, "InvalidInput", "handoff_schema");
        }
        assert!(!dir.join(".lock").exists());
        fs::rename(&original, &path).unwrap();
        let moved = live.sb.join("moved");
        for target in [&dir, &parent] {
            fs::rename(target, &moved).unwrap();
            symlink(&moved, target).unwrap();
            reject(id, "InvalidInput", "handoff_run");
            fs::remove_file(target).unwrap();
            fs::rename(&moved, target).unwrap();
        }
        fs::write(
            live.home.config_dir().join("config.toml"),
            format!("bad = {KEY}"),
        )
        .unwrap();
        reject(id, "InvalidInput", "config_unreadable");
        assert!(
            !live
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|m| m == "webhook_emit")
        );
    });
}

#[test]
fn webhook_no_hooks_invalid_fields_and_file_errors() {
    let live = Live::new(&["tool"], &[]);
    live.serve(|_| {
        let run = live.run(&["webhook", "emit", "--event", "flow.failed"]);
        assert_eq!(run.ok()["deliveries"], json!([]));
        assert_eq!(run.stderr, "note: no webhooks configured\n");
        for (args, reason) in [
            (vec!["--event", "unknown"], "webhook_event"),
            (vec!["--event", "webhook.test"], "webhook_event"),
            (
                vec!["--event", "flow.failed", "--event-id", "short"],
                "webhook_event_id",
            ),
            (
                vec!["--event", "flow.failed", "--hook", "unknown"],
                "webhook_hook",
            ),
            (
                vec!["--event", "flow.failed", "--session", "ticket"],
                "webhook_session",
            ),
        ] {
            let mut cmd = vec!["webhook", "emit"];
            cmd.extend(args);
            let run = live.run(&cmd);
            assert_eq!(run.err_code(), "InvalidInput");
            assert_eq!(run.reason(), reason);
        }
        let input = live.home.path().join("input");
        let missing = live.run(&[
            "webhook",
            "emit",
            "--event",
            "flow.failed",
            "--summary-file",
            "input",
        ]);
        assert_eq!(missing.err_code(), "NoSuchPath");
        assert_eq!(missing.reason(), "webhook_summary_file");
        for (flag, bytes, code, reason) in [
            (
                "--summary-file",
                vec![b'a'; 65537],
                "TooLarge",
                "webhook_summary_size",
            ),
            (
                "--summary-file",
                vec![0xff],
                "InvalidInput",
                "webhook_summary_file",
            ),
            (
                "--verdict-file",
                vec![b' '; 2049],
                "TooLarge",
                "verdict_size",
            ),
            (
                "--verdict-file",
                b"{".to_vec(),
                "InvalidInput",
                "verdict_schema",
            ),
            (
                "--verdict-file",
                json!({"schema_version":1,"kind":"step","status":KEY})
                    .to_string()
                    .into_bytes(),
                "InvalidInput",
                "verdict_schema",
            ),
            (
                "--verdict-file",
                json!({"schema_version":1,"kind":"step","status":"ok","extra":KEY})
                    .to_string()
                    .into_bytes(),
                "InvalidInput",
                "verdict_schema",
            ),
            (
                "--verdict-file",
                json!({"schema_version":3}).to_string().into_bytes(),
                "Unsupported",
                "handoff_schema",
            ),
        ] {
            fs::write(&input, bytes).unwrap();
            let run = live.run(&["webhook", "emit", "--event", "flow.failed", flag, "input"]);
            assert_eq!(run.err_code(), code);
            assert_eq!(run.reason(), reason);
            assert!(!run.stdout.contains(KEY) && !run.stderr.contains(KEY));
        }
    });
}

#[test]
fn webhook_old_daemon_is_refused_before_files_or_writes() {
    let home = Home::new();
    let daemon = FakeDaemon::start(
        &home.socket(),
        |q| json!({"id":q["id"], "ok":true,"data":{"features":["session.mark"]}}),
    );
    for args in [
        vec![
            "webhook",
            "emit",
            "--event",
            "flow.failed",
            "--run",
            "r-k3q7xm2abc",
            "--summary-file",
            "absent",
        ],
        vec!["webhook", "test", "bot"],
    ] {
        let run = home.run(&args);
        assert_eq!(run.err_code(), "Unsupported");
        assert_eq!(run.reason(), "daemon_too_old");
        assert_eq!(run.env()["error"]["detail"]["feature"], "webhook.emit");
    }
    assert_eq!(daemon.requests().len(), 2);
    assert!(daemon.operations().is_empty());
}

#[test]
fn webhook_clap_has_no_bypass_and_only_one_summary_source() {
    for flag in ["--yes", "--force"] {
        assert!(Cli::try_parse_from(["git-strata", "webhook", "test", "bot", flag]).is_err());
        assert!(
            Cli::try_parse_from([
                "git-strata",
                "webhook",
                "emit",
                "--event",
                "flow.failed",
                flag
            ])
            .is_err()
        );
    }
    let conflict = Cli::try_parse_from([
        "git-strata",
        "webhook",
        "emit",
        "--event",
        "flow.failed",
        "--summary",
        "value",
        "--summary-file",
        "path",
    ])
    .unwrap_err();
    assert_eq!(conflict.kind(), clap::error::ErrorKind::ArgumentConflict);
}
