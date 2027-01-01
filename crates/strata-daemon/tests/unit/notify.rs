//! Drive a single iteration directly for exact clock boundaries. Also exercise
//! the real scoped thread via handlers::serve, and curl against loopback.

use crate::test_support as support;

use super::*;
use crate::handlers::{Server, Trackers};
use crate::seams::{RecordingTransport, WebhookClock, WebhookSeams};
use crate::startup::{self, Daemon};
use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use strata_confirm::seams::Verdict;
use strata_notify::PostResult::Http;
use support::Dfx;

#[path = "notify_lifecycle.rs"]
mod deps_lifecycle;
#[path = "notify_proposals.rs"]
mod deps_proposals;
#[path = "notify_status.rs"]
mod status;

const SECRET: &str = "synthetic-notify-secret";
const BEARER: &str = "synthetic-notify-bearer";
const ID: &str = "r-k3q7xm2abc.4";

struct Fixture {
    fx: Dfx,
    clock: WebhookClock,
    transport: Arc<RecordingTransport>,
}

fn name(hook: &str) -> WebhookName {
    WebhookName::try_from(hook.to_owned()).unwrap()
}

impl Fixture {
    fn new(hooks: &[&str], script: &[u16]) -> Self {
        // No commit, remote or fetch needed. Only the Core tests open Git.
        let mut fx = Dfx::with(&[]);
        for hook in hooks {
            fx.config.webhooks.insert(
                name(hook),
                serde_json::from_value(json!({
                    "url":"http://127.0.0.1:1/canary-path?canary-query",
                    "secret_env":"NOTIFY_TEST_KEY", "bearer_env":"NOTIFY_TEST_BEARER",
                    "headers":{"X-Synthetic":"canary-header"}
                }))
                .unwrap(),
            );
        }
        let clock = WebhookClock::new(SystemTime::UNIX_EPOCH + Duration::from_secs(1_797_630_067));
        let transport = Arc::new(RecordingTransport::new(
            clock.clone(),
            script.iter().copied().map(Http),
        ));
        Self {
            fx,
            clock,
            transport,
        }
    }

    fn options(&self) -> Options {
        let mut opts = Options::for_home(&self.fx.sb.home);
        opts.config_dir = self.fx.config_dir.clone();
        opts.webhook_transport = self.transport.clone();
        opts.webhook_seams = Some(WebhookSeams {
            clock: self.clock.clone(),
            jitter_permille: 1000,
            env: Arc::new(|key| match key {
                "NOTIFY_TEST_KEY" => Some(SECRET.into()),
                "NOTIFY_TEST_BEARER" => Some(BEARER.into()),
                _ => None,
            }),
        });
        opts
    }

    fn core(&mut self) -> Core {
        self.core_with(vec![])
    }

    fn core_with(&mut self, verdicts: Vec<Verdict>) -> Core {
        let repo = self.fx.sb.path("tool");
        fs::create_dir_all(&repo).unwrap();
        self.fx.sb.git(&repo, &["init", "-q"]);
        self.fx
            .config
            .repos
            .insert(support::repo_name("tool"), self.fx.sb.config(&repo));
        self.fx.write_config();
        self.fx.seed_pins();
        let alerts = self.fx.alerts.clone();
        let worker = crate::fixture::WorkerFixture::new(
            &self.fx.sb.root,
            &self.fx.sb.home,
            &self.fx.config_dir,
        )
        .unwrap();
        let opts = Options {
            webhook_seams: self.options().webhook_seams,
            webhook_transport: self.transport.clone(),
            background_main_sync: false,
            alert: Arc::new(move |line| alerts.lock().unwrap().push(line.to_owned())),
            install_path: self.fx.sb.install_path(),
            ..worker.options()
        };
        // A sibling test's child can briefly hold a copy of the lock that a
        // closed core has released, so retry the start as `Dfx::prepare` does.
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let (confirmer, worker) = (self.fx.confirmer(verdicts.clone()).0, worker.clone());
            match startup::prepare(opts.clone(), confirmer, &move |path| worker.open_git(path)) {
                Err(e)
                    if support::reason(&e) == Some("daemon_running")
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(20))
                }
                core => return core.unwrap(),
            }
        }
    }

    fn fields(&self, id: &str) -> EventFields {
        EventFields {
            event: "flow.waiting_human".into(),
            event_id: id.into(),
            timestamp: self.clock.now(),
            run_id: Some("r-k3q7xm2abc".into()),
            flow: Some("release".into()),
            step: Some("06-deps-gate".into()),
            reason: Some("private-reason".into()),
            summary: Some("private-summary \"\\ 北京".repeat(200)),
            session: None,
            ticket: None,
            status: None,
            action_required: Some(strata_notify::ActionRequired {
                command: Some("private-command".into()),
                ..Default::default()
            }),
            verdict: None,
            handoff_manifest: None,
            diagnostics: None,
            proposal: None,
        }
    }

    fn emit(&self, n: &Notifier, id: &str) -> Emission {
        n.emit(&self.fx.config, Source::Rpc, &self.fields(id), &[])
            .unwrap()
    }

    fn path(&self, file: &str) -> std::path::PathBuf {
        self.fx.config_dir.join(file)
    }

    fn lines(&self, file: &str) -> Vec<Value> {
        fs::read(self.path(file))
            .unwrap()
            .split(|b| *b == b'\n')
            .filter_map(|line| serde_json::from_slice(line).ok())
            .collect()
    }

    fn outcomes(&self) -> Vec<String> {
        self.lines(AUDIT)
            .into_iter()
            .map(|v| v["outcome"].as_str().unwrap().to_owned())
            .collect()
    }

    fn ended(&self, outcome: &str) {
        let lines = self.lines(outbox::FILE);
        let last = lines.last().unwrap();
        assert_eq!(last["op"], "end");
        assert_eq!(last["outcome"], outcome);
        assert_eq!(self.outcomes().last().unwrap(), outcome);
    }
}

fn tick(core: &Core) -> bool {
    step(core, &|| false).unwrap()
}

fn with_server(core: &Core, test: impl FnOnce(&Server<'_, '_>)) {
    let daemon = Daemon::start(core).unwrap();
    let trackers = Trackers::new(core);
    test(&Server::new(&daemon, &trackers));
}

fn wire(server: &Server<'_, '_>, method: &str, params: Value) -> Value {
    let line = json!({"id":"probe", "method":method, "params":params}).to_string();
    let req = crate::rpc::parse_request(line.as_bytes()).unwrap();
    assert!(crate::handlers::session_of(&req.params).is_none());
    assert!(crate::handlers::repo_of(&req.params).is_none());
    let reply: Value = serde_json::from_slice(&server.handle(req).to_line()).unwrap();
    assert_eq!(reply["id"], "probe");
    reply
}

fn error(reply: &Value, code: &str, reason: &str) {
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["error"]["code"], code);
    assert_eq!(reply["error"]["detail"]["reason"], reason);
}

fn generated(id: &Value) {
    let suffix = id.as_str().unwrap().strip_prefix("evt-").unwrap();
    assert_eq!(suffix.len(), 26);
    assert!(
        suffix
            .bytes()
            .all(|b| b.is_ascii_lowercase() || matches!(b, b'2'..=b'7'))
    );
}

#[test]
fn webhook_emit_previews_the_clipped_body_and_queues_only_matching_hooks() {
    let mut f = Fixture::new(&["bot", "off", "ops"], &[]);
    f.fx.config.webhooks.get_mut(&name("off")).unwrap().enabled = false;
    f.fx.config
        .webhooks
        .get_mut(&name("ops"))
        .unwrap()
        .events
        .clear();
    let core = f.core();
    with_server(&core, |server| {
        let emit = |params| wire(server, "webhook_emit", params);
        let quiet = emit(json!({"event":"step.completed"}));
        assert_eq!(quiet["ok"], true);
        assert_eq!(quiet["data"]["deliveries"], json!([]));
        generated(&quiet["data"]["event_id"]);
        let manifest = core
            .config
            .paths
            .root
            .join("handoff/r-k3q7xm2abc/manifest.json");
        let mut params = json!({
            "event":"flow.waiting_human", "event_id":ID,
            "run_id":"r-k3q7xm2abc", "flow":"release", "session":"s-abcdefgh", "ticket":"123",
            "step":"06-gate", "status":"waiting_human", "reason":"  first\nsecond  ",
            "action_required":{"gate":"review", "command":"check"},
            "verdict":{"kind":"review", "status":"blocked", "path":"verdict.json"},
            "handoff_manifest":manifest, "summary":"北京".repeat(500), "dry_run":true, "sync":true,
        });
        let preview = emit(params.clone());
        let data = &preview["data"];
        let body = &data["body"];
        assert_eq!(body["event_id"], ID);
        assert_eq!(body["session"], "s-abcdefgh");
        assert_eq!(body["reason"], "first second");
        assert_eq!(body["handoff_manifest"], json!(manifest));
        assert_eq!(body["action_required"]["command"], "check");
        assert_eq!(body["verdict"]["kind"], "review");
        assert_eq!(body["truncated"], json!(["summary"]));
        assert_eq!(data["clipped"], body["truncated"]);
        assert_eq!(data["deliveries"], json!([]));
        assert!(!f.path(outbox::FILE).exists());
        assert!(core.notify.lock().pending.is_empty());

        params["sync"] = json!(false);
        params["dry_run"] = json!(false);
        let queued = emit(params.clone());
        let sent = &queued["data"];
        assert!(sent.get("body").is_none());
        assert_eq!(sent["event_id"], ID);
        assert_eq!(sent["bytes"], data["bytes"]);
        assert_eq!(sent["clipped"], data["clipped"]);
        assert_eq!(
            sent["deliveries"],
            json!([
                {"hook":"bot","state":"queued"},
                {"hook":"off","state":"skipped","why":"disabled"},
                {"hook":"ops","state":"skipped","why":"not_subscribed"}
            ])
        );
        params["hooks"] = json!(["bot"]);
        params["sync"] = json!(true);
        let repeated = emit(params);
        assert_eq!(
            repeated["data"]["deliveries"],
            json!([{"hook":"bot","state":"deduped"}])
        );
        assert!(f.transport.requests().is_empty());
        let lines = f.lines(outbox::FILE);
        assert_eq!(lines.len(), 1);
        let raw = lines[0]["body"].as_str().unwrap();
        assert_eq!(raw.len(), data["bytes"].as_u64().unwrap() as usize);
        assert_eq!(serde_json::from_str::<Value>(raw).unwrap(), *body);
        assert!(tick(&core));
        assert_eq!(f.transport.requests().len(), 1);
        let auto = emit(json!({"event":"flow.failed", "hooks":["bot"]}));
        generated(&auto["data"]["event_id"]);
        assert_ne!(auto["data"]["event_id"], quiet["data"]["event_id"]);
        assert_eq!(
            core.notify.lock().pending[0].event_id,
            auto["data"]["event_id"]
        );
    });
}

#[test]
fn webhook_emit_invalid_input_and_drain_lease_refuse_before_delivery() {
    let mut f = Fixture::new(&["bot"], &[]);
    let core = f.core();
    with_server(&core, |server| {
        let emit = |params| wire(server, "webhook_emit", params);
        for event in ["webhook.test", "unknown"] {
            error(
                &emit(json!({"event":event})),
                "InvalidInput",
                "webhook_event",
            );
        }
        for id in ["", "seven77", "bad id 8", "bad/id-8", &"a".repeat(65)] {
            error(
                &emit(json!({"event":"flow.failed", "event_id":id})),
                "InvalidInput",
                "webhook_event_id",
            );
        }
        let root = &core.config.paths.root;
        for path in [
            "relative".into(),
            root.join("elsewhere"),
            root.join("handoff"),
            root.join("handoff/../outside"),
        ] {
            error(
                &emit(json!({"event":"flow.failed", "handoff_manifest":path, "dry_run":true})),
                "InvalidInput",
                "webhook_manifest_path",
            );
        }
        error(
            &emit(json!({"event":"flow.failed", "hooks":["bot", "unknown"]})),
            "InvalidInput",
            "webhook_hook",
        );
        error(
            &emit(json!({"event":"flow.failed", "session":"other"})),
            "InvalidInput",
            "webhook_session",
        );
        error(
            &wire(server, "webhook_test", json!({"name":"unknown"})),
            "InvalidInput",
            "webhook_hook",
        );
        let features = wire(server, "daemon_status", json!({}));
        assert!(
            features["data"]["features"]
                .as_array()
                .unwrap()
                .contains(&json!("webhook.emit"))
        );
        for reason in ["draining", "upgrading"] {
            if reason == "upgrading" {
                assert_eq!(wire(server, "drain", json!({"prepare":true}))["ok"], true);
            }
            let lease = wire(server, "drain", json!({"on":true}));
            assert_eq!(lease["ok"], true);
            for dry in [false, true] {
                error(
                    &emit(json!({"event":"flow.failed", "dry_run":dry})),
                    "Busy",
                    reason,
                );
            }
            error(
                &wire(server, "webhook_test", json!({"name":"bot"})),
                "Busy",
                reason,
            );
            assert_eq!(
                wire(
                    server,
                    "drain",
                    json!({"on":false, "lease_id":lease["data"]["lease_id"]})
                )["ok"],
                true
            );
        }
        assert!(f.transport.requests().is_empty());
        assert!(!f.path(outbox::FILE).exists());
    });
}

#[test]
fn webhook_emit_rate_limit_and_retry_safe_full_queue() {
    let mut f = Fixture::new(&["a", "b", "c", "d", "e"], &[]);
    let core = f.core();
    with_server(&core, |server| {
        let emit = |hooks| {
            wire(
                server,
                "webhook_emit",
                json!({"event":"flow.completed", "hooks":hooks}),
            )
        };
        let probe = || wire(server, "webhook_test", json!({"name":"a"}));
        assert_eq!(probe()["ok"], true);
        assert!(!f.path(outbox::FILE).exists());
        for _ in 0..59 {
            assert_eq!(emit(json!(["a", "b", "c", "d"]))["ok"], true);
        }
        assert_eq!(emit(json!(["b", "c", "d"]))["ok"], true);
        let limited = probe();
        error(&limited, "Busy", "webhook_delivery_failed");
        assert_eq!(limited["error"]["detail"]["rate_limited"], true);
        assert_eq!(f.outcomes().last().unwrap(), "rate_limited");
        assert_eq!(f.transport.requests().len(), 1);
        assert_eq!(
            emit(json!(["a"]))["data"]["deliveries"],
            json!([{"hook":"a", "state":"rate_limited"}])
        );
        for _ in 0..17 {
            assert_eq!(emit(json!(["e"]))["ok"], true);
        }
        let full = emit(json!(["e"]));
        error(&full, "Busy", "webhook_queue_full");
        assert_eq!(full["error"]["detail"]["retry_safe"], true);
        assert_eq!(f.lines(outbox::FILE).len(), CAPACITY);
        f.clock.advance(Duration::from_secs(3600));
        assert_eq!(probe()["ok"], true);
        assert_eq!(f.transport.requests().len(), 2);
        assert_eq!(f.lines(outbox::FILE).len(), CAPACITY);
    });
}

#[test]
fn webhook_emit_sync_waits_only_for_first_attempts_and_yields_to_drain() {
    let mut f = Fixture::new(&["a", "b", "c"], &[200, 503, 401, 200]);
    let core = f.core();
    with_server(&core, |server| {
        let done = AtomicBool::new(false);
        let deadline = Instant::now() + Duration::from_secs(5);
        let reply = std::thread::scope(|s| {
            s.spawn(|| {
                run(&core, &|| {
                    done.load(Ordering::SeqCst) || Instant::now() >= deadline
                })
            });
            let r = wire(
                server,
                "webhook_emit",
                json!({"event":"flow.completed", "sync":true}),
            );
            done.store(true, Ordering::SeqCst);
            r
        });
        assert_eq!(
            reply["data"]["deliveries"],
            json!([
                {"hook":"a", "state":"delivered"},
                {"hook":"b", "state":"retrying"},
                {"hook":"c", "state":"rejected"}
            ])
        );
        assert_eq!(f.transport.requests().len(), 3);
        f.clock.advance(Duration::from_secs(2));
        assert!(tick(&core));
        assert_eq!(f.transport.requests()[3].attempt, 2);
        // A soft drain allows writes, but the worker cannot start a pass.
        assert_eq!(wire(server, "drain", json!({"prepare":true}))["ok"], true);
        error(
            &wire(server, "webhook_test", json!({"name":"a"})),
            "Busy",
            "draining",
        );
        assert_eq!(f.transport.requests().len(), 4);
        let reply = wire(
            server,
            "webhook_emit",
            json!({"event":"flow.failed", "hooks":["a"], "sync":true}),
        );
        assert_eq!(
            reply["data"]["deliveries"],
            json!([{"hook":"a", "state":"queued"}])
        );
        assert_eq!(wire(server, "drain", json!({"prepare":false}))["ok"], true);
        assert!(tick(&core));
        assert_eq!(f.transport.requests().len(), 5);
    });
}

#[test]
fn webhook_sync_timeout_keeps_known_results_and_does_not_cancel_pending_work() {
    let mut f = Fixture::new(&["a", "b"], &[503, 200]);
    let core = f.core();
    let (tx, rx) = mpsc::channel();
    let mut emission = core
        .notify
        .enqueue(&f.fx.config, Source::Rpc, &f.fields(ID), &[], Some(&tx))
        .unwrap();
    drop(tx);
    assert!(tick(&core));
    rpc::wait_first(&mut emission.deliveries, rx, Instant::now(), || false);
    assert_eq!(emission.deliveries[0].state, "retrying");
    assert_eq!(emission.deliveries[1].state, "queued");
    assert!(tick(&core));
    assert_eq!(f.transport.requests().len(), 2);
    assert_eq!(core.notify.lock().pending.len(), 1);
    assert!(core.notify.lock().pending[0].first.is_none());
}

#[test]
fn webhook_test_diagnoses_file_credentials_and_never_queues() {
    let mut f = Fixture::new(&["bot"], &[200]);
    let key = f.path("key");
    let token = f.path("token");
    let hook = f.fx.config.webhooks.get_mut(&name("bot")).unwrap();
    hook.url = "https://bot.example.com?canary-query".into();
    hook.secret_env = None;
    hook.secret_file = Some(key.clone());
    hook.bearer_env = None;
    hook.bearer_file = Some(token.clone());
    hook.events.clear();
    let core = f.core();
    with_server(&core, |server| {
        let probe = || wire(server, "webhook_test", json!({"name":"bot"}));
        let missing = probe();
        error(&missing, "NoSuchPath", "webhook_secret_missing");
        assert_eq!(missing["error"]["detail"]["path"], json!(key));
        assert_eq!(
            missing["data"]["secret"],
            json!({
                "source":"file", "path":key, "present":false, "mode":null, "owner_ok":null
            })
        );
        fs::write(&key, SECRET).unwrap();
        fs::set_permissions(&key, fs::Permissions::from_mode(0o644)).unwrap();
        let mode = probe();
        error(&mode, "InvalidInput", "webhook_secret_mode");
        assert_eq!(mode["error"]["detail"]["mode"], "0644");
        assert_eq!(
            mode["error"]["detail"]["fix"],
            format!("chmod 600 {}", key.display())
        );
        assert_eq!(
            mode["data"]["secret"],
            json!({
                "source":"file", "path":key, "present":true, "mode":"0644", "owner_ok":true
            })
        );
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
        let no_token = probe();
        error(&no_token, "NoSuchPath", "webhook_secret_missing");
        assert_eq!(no_token["error"]["detail"]["path"], json!(token));
        assert_eq!(no_token["data"]["bearer"]["present"], false);
        for reply in [missing, mode, no_token] {
            let data = &reply["data"];
            assert_eq!(data, &reply["error"]["detail"]["diagnostic"]);
            assert_eq!(data["request"]["event"], WEBHOOK_EVENT_TEST);
            assert!(data["request"]["signed_at"].is_null());
            assert!(data["request"]["signature"].is_null());
            assert_eq!(
                data["response"],
                json!({"ok":false,"http_status":null,"duration_ms":null})
            );
            assert!(!reply.to_string().contains(SECRET));
        }
        assert!(f.transport.requests().is_empty());
        fs::write(&token, BEARER).unwrap();
        fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
        let success = probe();
        assert_eq!(success["ok"], true);
        let requests = f.transport.requests();
        assert_eq!(requests.len(), 1);
        let req = &requests[0];
        assert!(req.has_bearer);
        assert_eq!(req.attempt, 1);
        assert_eq!(req.event, WEBHOOK_EVENT_TEST);
        let body: Value = serde_json::from_str(&req.body).unwrap();
        assert_eq!(body["event"], WEBHOOK_EVENT_TEST);
        assert_eq!(body["event_id"], req.event_id);
        generated(&body["event_id"]);
        assert_eq!(
            success["data"],
            json!({
                "hook":"bot", "url":{"scheme":"https", "host":"bot.example.com", "port":443, "path":"<redacted>"},
                "secret":{"source":"file", "path":key, "present":true, "mode":"0600", "owner_ok":true},
                "bearer":{"source":"file", "path":token, "present":true, "mode":"0600", "owner_ok":true},
                "signature_header":"X-Strata-Signature", "headers":["X-Synthetic"], "events":[],
                "request":{"event":"webhook.test", "event_id":req.event_id, "bytes":req.body.len(),
                    "signed_at":1797630067, "signature":"t=1797630067,v1=<redacted>"},
                "response":{"http_status":200, "ok":true, "duration_ms":1}, "audit_error":null
            })
        );
        assert_eq!(
            f.outcomes(),
            ["test_failed", "test_failed", "test_failed", "test_ok"]
        );
        assert!(!f.path(outbox::FILE).exists());
        assert!(!tick(&core));
    });
}

#[test]
fn webhook_test_env_diagnostics_and_permanent_vs_transient_failures() {
    let mut f = Fixture::new(&["bot", "off", "unset"], &[]);
    f.fx.config.webhooks.get_mut(&name("off")).unwrap().enabled = false;
    let unset = f.fx.config.webhooks.get_mut(&name("unset")).unwrap();
    unset.secret_env = Some("UNSET".into());
    unset.bearer_env = None;
    let mut core = f.core();
    let transport = Arc::new(RecordingTransport::new(
        f.clock.clone(),
        [
            Http(401),
            PostResult::CurlExit(60),
            Http(503),
            PostResult::Timeout,
            Http(204),
        ],
    ));
    core.opts.webhook_transport = transport.clone();
    with_server(&core, |server| {
        let probe = |hook| wire(server, "webhook_test", json!({"name":hook}));
        error(&probe("off"), "InvalidInput", "webhook_hook");
        let unset = probe("unset");
        error(&unset, "InvalidInput", "webhook_secret_env_unset");
        assert_eq!(unset["error"]["detail"]["name"], "UNSET");
        assert_eq!(
            unset["data"]["secret"],
            json!({"source":"env", "name":"UNSET", "present":false})
        );
        assert!(unset["data"]["bearer"].is_null());
        assert!(transport.requests().is_empty());
        for (code, reason, status) in [
            ("InvalidInput", "webhook_rejected", Some(401)),
            ("InvalidInput", "webhook_rejected", None),
            ("Busy", "webhook_delivery_failed", Some(503)),
            ("Busy", "webhook_delivery_failed", None),
        ] {
            let reply = probe("bot");
            error(&reply, code, reason);
            let detail = &reply["error"]["detail"];
            assert_eq!(detail["retry_safe"] == true, code == "Busy");
            let data = &reply["data"];
            assert_eq!(&detail["diagnostic"], data);
            assert_eq!(
                data["response"],
                json!({"ok":false,"http_status":status,"duration_ms":1})
            );
            assert_eq!(
                data["secret"],
                json!({"source":"env","name":"NOTIFY_TEST_KEY","present":true})
            );
            assert_eq!(
                data["bearer"],
                json!({"source":"env","name":"NOTIFY_TEST_BEARER","present":true})
            );
            assert_eq!(data["request"]["signature"], "t=1797630067,v1=<redacted>");
            assert_eq!(data["url"]["port"], 1);
        }
        f.clock.advance(Duration::from_secs(60));
        assert!(!tick(&core));
        assert_eq!(transport.requests().len(), 4);
        assert_eq!(f.outcomes(), ["test_failed"; 5]);
        assert!(f.lines(AUDIT).iter().all(|r| r["next_retry_ms"].is_null()));
        fs::remove_file(f.path(AUDIT)).unwrap();
        fs::create_dir(f.path(AUDIT)).unwrap();
        let result = probe("bot");
        assert_eq!(result["ok"], true);
        assert!(result["data"]["audit_error"].is_string());
        assert!(!f.path(outbox::FILE).exists());
    });
}

#[test]
fn retry_uses_the_same_clipped_body_and_fresh_attempts_even_across_restart() {
    let mut f = Fixture::new(&["bot"], &[503, 503, 200]);
    let mut core = f.core();
    let emission = f.emit(&core.notify, ID);
    assert!(emission.body.clipped.contains(&"summary"));
    assert!(emission.body.json.len() <= 4095);
    assert!(f.transport.requests().is_empty());
    assert!(tick(&core));
    assert!(!tick(&core));
    core.notify = Notifier::open(&core.opts);
    for seconds in [2, 8] {
        f.clock.advance(Duration::from_millis(seconds * 1000 - 1));
        assert!(!tick(&core));
        f.clock.advance(Duration::from_millis(1));
        assert!(tick(&core));
    }
    assert!(!tick(&core));
    let requests = f.transport.requests();
    assert_eq!(requests.len(), 3);
    for (i, req) in requests.iter().enumerate() {
        assert_eq!(req.hook, "bot");
        assert_eq!(req.event, "flow.waiting_human");
        assert_eq!(req.event_id, ID);
        assert!(req.has_bearer);
        assert_eq!(req.attempt, i as u32 + 1);
        assert_eq!(req.signed_at, 1_797_630_067 + [0, 2, 10][i]);
        assert_eq!(req.body, emission.body.json);
    }
    assert_eq!(f.lines(outbox::FILE)[0]["body"], emission.body.json);
    assert_eq!(f.outcomes(), ["queued", "retry", "retry", "delivered"]);
    let audit = f.lines(AUDIT);
    assert_eq!(audit[1]["next_retry_ms"], 2000);
    assert_eq!(audit[2]["next_retry_ms"], 8000);
    assert_eq!(audit[1]["error"], "http_status");
    assert_eq!(audit[3]["http_status"], 200);
    assert_eq!(audit[3]["attempt"], 3);
    assert_eq!(audit[3]["bytes"], emission.body.json.len());
    f.ended("delivered");
}

#[test]
fn gives_up_after_four_and_rejects_404_without_retry() {
    let mut f = Fixture::new(&["bot"], &[500, 500, 500, 500, 404]);
    let core = f.core();
    f.emit(&core.notify, ID);
    for seconds in [0, 2, 8, 32] {
        f.clock.advance(Duration::from_secs(seconds));
        assert!(tick(&core));
        assert!(!tick(&core));
    }
    f.ended("gave_up");
    assert_eq!(f.transport.requests().len(), 4);
    assert_eq!(f.lines(AUDIT)[3]["next_retry_ms"], 32000);
    f.emit(&core.notify, "second-id");
    assert!(tick(&core));
    f.clock.advance(Duration::from_secs(3600));
    assert!(!tick(&core));
    f.ended("rejected");
    assert_eq!(f.transport.requests().len(), 5);
}

#[test]
fn dedup_is_per_hook_pending_and_done_and_survives_restart() {
    let mut f = Fixture::new(&["bot", "ops"], &[]);
    let mut core = f.core();
    let emit = core
        .notify
        .emit(&f.fx.config, Source::Rpc, &f.fields(ID), &["ops".into()])
        .unwrap();
    assert_eq!(emit.deliveries.len(), 1);
    let both = f.emit(&core.notify, ID);
    assert_eq!(both.deliveries[0].state, "queued");
    assert_eq!(both.deliveries[1].state, "deduped");
    assert!(tick(&core));
    assert!(tick(&core));
    core.notify = Notifier::open(&core.opts);
    assert!(
        f.emit(&core.notify, ID)
            .deliveries
            .iter()
            .all(|d| d.state == "deduped")
    );
    assert!(!tick(&core));
    assert_eq!(
        f.transport
            .requests()
            .iter()
            .map(|r| r.hook.as_str())
            .collect::<Vec<_>>(),
        ["ops", "bot"]
    );
    assert_eq!(f.outcomes().last().unwrap(), "deduped");
    f.clock.advance(TTL);
    assert!(
        f.emit(&core.notify, ID)
            .deliveries
            .iter()
            .all(|d| d.state == "queued")
    );
}

#[test]
fn restart_resumes_once_through_serve_despite_a_torn_tail() {
    let mut f = Fixture::new(&["bot"], &[]);
    let n = Notifier::open(&f.options());
    let emitted = f.emit(&n, ID);
    drop(n);
    let mut tail = OpenOptions::new()
        .append(true)
        .open(f.path(outbox::FILE))
        .unwrap();
    for invalid in ["1960-01-01T00:00:00Z", "2026-01-00T00:00:00Z"] {
        writeln!(
            tail,
            "{}",
            json!({
                "v": 1, "op": "end", "at": invalid, "event_id": ID,
                "hook": "bot", "outcome": "delivered"
            })
        )
        .unwrap();
    }
    tail.write_all(b"\xff\n{\"v\":1,").unwrap();
    drop(tail);
    let core = f.core();
    let daemon = Daemon::start(&core).unwrap();
    let listener = startup::bind(&core.opts.socket).unwrap();
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        let worker = s.spawn(|| crate::handlers::serve(&daemon, &listener, &stop));
        let deadline = Instant::now() + Duration::from_secs(5);
        while f.transport.requests().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        stop.store(true, Ordering::SeqCst);
        worker.join().unwrap().unwrap();
    });
    drop(daemon);
    core.close().unwrap();
    f.ended("delivered");
    let requests = f.transport.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body, emitted.body.json);
    let n = Notifier::open(&f.options());
    assert_eq!(f.emit(&n, ID).deliveries[0].state, "deduped");
    assert!(n.lock().pending.is_empty());
}

#[test]
fn rate_window_counts_admissions_not_retries_and_survives_restart() {
    let mut f = Fixture::new(&["bot"], &[503, 200]);
    let mut core = f.core();
    f.emit(&core.notify, ID);
    assert!(tick(&core));
    f.clock.advance(Duration::from_secs(2));
    assert!(tick(&core));
    for i in 1..60 {
        assert_eq!(
            f.emit(&core.notify, &format!("event-{i:03}")).deliveries[0].state,
            "queued"
        );
    }
    core.notify = Notifier::open(&core.opts);
    assert_eq!(
        f.emit(&core.notify, "event-060").deliveries[0].state,
        "rate_limited"
    );
    assert_eq!(f.outcomes().last().unwrap(), "rate_limited");
    f.clock.advance(Duration::from_secs(3598));
    assert_eq!(
        f.emit(&core.notify, "event-060").deliveries[0].state,
        "queued"
    );
}

#[test]
fn capacity_preflights_fan_out_and_audits_daemon_drops() {
    let f = Fixture::new(&["a", "b", "c", "d", "e"], &[]);
    let n = Notifier::open(&f.options());
    for i in 0..51 {
        f.emit(&n, &format!("event-{i:03}"));
    }
    assert_eq!(n.lock().pending.len(), 255);
    let refuse = || {
        let e = n
            .emit(&f.fx.config, Source::Rpc, &f.fields(ID), &[])
            .err()
            .unwrap();
        assert_eq!(e.code, Code::Busy);
        assert_eq!(
            e.detail.unwrap(),
            json!({"reason":"webhook_queue_full","retry_safe":true})
        );
    };
    refuse();
    assert_eq!(n.lock().pending.len(), 255);
    n.emit(
        &f.fx.config,
        Source::Rpc,
        &f.fields("final-id"),
        &["a".into()],
    )
    .unwrap();
    refuse();
    let emit = n
        .emit(&f.fx.config, Source::Daemon, &f.fields(ID), &[])
        .unwrap();
    assert!(emit.deliveries.iter().all(|d| d.state == "dropped"));
    assert_eq!(n.lock().pending.len(), 256);
    assert_eq!(f.outcomes().last().unwrap(), "dropped");
    assert_eq!(f.lines(outbox::FILE).len(), 256);
}

#[test]
fn expiry_drain_and_shutdown_leave_no_spurious_posts() {
    let mut f = Fixture::new(&["bot"], &[]);
    let mut core = f.core();
    f.emit(&core.notify, ID);
    assert!(!step(&core, &|| true).unwrap());
    let prepare = |prepare| {
        core.drain
            .command(
                &crate::rpc::DrainParams::Prepare {
                    prepare,
                    ttl_s: None,
                },
                Vec::new,
                |_| true,
            )
            .unwrap()
    };
    prepare(true);
    assert!(!tick(&core));
    assert_eq!(core.notify.lock().pending.len(), 1);
    assert_eq!(f.lines(outbox::FILE).len(), 1);
    prepare(false);
    f.clock.advance(TTL);
    core.notify = Notifier::open(&core.opts);
    assert!(tick(&core));
    assert!(f.transport.requests().is_empty());
    assert!(core.notify.lock().pending.is_empty());
    f.ended("expired");
}

#[test]
fn closed_event_list_filters_and_current_config_are_enforced() {
    let mut f = Fixture::new(&["bot", "opt_out"], &[503]);
    f.fx.config
        .webhooks
        .get_mut(&name("opt_out"))
        .unwrap()
        .events
        .clear();
    let core = f.core();
    let emit = |fields: &EventFields| core.notify.emit(&f.fx.config, Source::Rpc, fields, &[]);
    let mut fields = f.fields(ID);
    for event in ["checkpoint", WEBHOOK_EVENT_TEST] {
        fields.event = event.into();
        let e = emit(&fields).err().unwrap();
        assert_eq!(e.code, Code::InvalidInput);
        assert_eq!(e.detail.unwrap()["reason"], "webhook_event");
    }
    assert!(subscribed(
        &f.fx.config.webhooks[&name("opt_out")],
        WEBHOOK_EVENT_TEST
    ));
    fields.event = "step.completed".into();
    assert!(emit(&fields).unwrap().deliveries.is_empty());
    assert!(!f.path(outbox::FILE).exists());
    let deliveries = f.emit(&core.notify, ID).deliveries;
    assert_eq!(deliveries[1].state, "skipped");
    assert!(tick(&core));
    let mut catalog = core.catalog.current().clone();
    catalog
        .config
        .webhooks
        .get_mut(&name("bot"))
        .unwrap()
        .enabled = false;
    core.catalog.publish(catalog);
    f.clock.advance(Duration::from_secs(2));
    assert!(tick(&core));
    f.ended("skipped");
    let mut catalog = core.catalog.current().clone();
    catalog.config.webhooks.clear();
    core.catalog.publish(catalog);
    f.emit(&core.notify, "other-id");
    assert!(tick(&core));
    f.ended("skipped");
    assert_eq!(f.transport.requests().len(), 1);
}

#[test]
fn unsafe_outbox_is_refused_and_audit_failure_is_nonfatal() {
    let mut f = Fixture::new(&["bot"], &[]);
    let target = f.path("unrelated");
    fs::write(&target, "unchanged").unwrap();
    symlink(&target, f.path(outbox::FILE)).unwrap();
    let n = Notifier::open(&f.options());
    assert!(
        n.emit(&f.fx.config, Source::Rpc, &f.fields(ID), &[])
            .is_err()
    );
    assert_eq!(fs::read_to_string(&target).unwrap(), "unchanged");
    fs::remove_file(f.path(outbox::FILE)).unwrap();
    let core = f.core();
    let audit = f.path(AUDIT);
    fs::remove_file(&audit).unwrap();
    fs::create_dir(&audit).unwrap();
    f.emit(&core.notify, ID);
    assert!(tick(&core));
    assert_eq!(f.transport.requests().len(), 1);
    assert!(core.notify.audit.last_error().is_some());
    fs::remove_dir(&audit).unwrap();
    fs::write(&audit, vec![b' '; ROTATE_BYTES as usize]).unwrap();
    f.emit(&core.notify, ID);
    assert!(core.notify.audit.last_error().is_none());
    assert!(f.path("webhook-audit.jsonl.1").is_file());
    for path in [audit, f.path(outbox::FILE)] {
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn compaction_preserves_cursor_latest_put_and_bounded_history() {
    let f = Fixture::new(&["bot"], &[]);
    let n = Notifier::open(&f.options());
    f.emit(&n, ID);
    drop(n);
    let file = f.path(outbox::FILE);
    let mut append = OpenOptions::new().append(true).open(&file).unwrap();
    let at = serde_rfc3339::format(&f.clock.now()).unwrap();
    let mut data = String::new();
    for i in 0..4096 {
        data += &format!(
            "{}\n",
            json!({"v":1,"op":"end","at":at,"hook":"bot","event_id":format!("event-{i:04}"),"outcome":"delivered"})
        );
    }
    for i in 0..=2 * 4097 + 1024 - 4098 {
        data += &format!(
            "{}\n",
            json!({"v":1,"op":"cursor","at":at,"key":"deps:hub","value":i})
        );
    }
    append.write_all(data.as_bytes()).unwrap();
    let before = fs::metadata(&file).unwrap().len();
    let n = Notifier::open(&f.options());
    assert_eq!(
        fs::metadata(&file).unwrap().len(),
        before,
        "exact threshold"
    );
    drop(n);
    writeln!(
        append,
        "{}",
        json!({"v":1,"op":"cursor","at":at,"key":"deps:hub","value":612})
    )
    .unwrap();
    let n = Notifier::open(&f.options());
    let lines = f.lines(outbox::FILE);
    assert_eq!(lines.len(), 4097);
    assert_eq!(lines.last().unwrap()["value"], 612);
    let q = n.lock();
    assert_eq!(q.pending.len(), 1);
    assert_eq!(q.pending[0].event_id, ID);
    assert!(!q.seen(&name("bot"), "event-0000", f.clock.now()));
    assert!(q.seen(&name("bot"), "event-0001", f.clock.now()));
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn a_panicking_transport_releases_its_pass_and_backoff_does_not_block_other_jobs() {
    struct Panic;
    impl strata_notify::Transport for Panic {
        fn post(&self, _: &Request<'_>) -> Outcome {
            panic!("scripted transport failure")
        }
    }
    let mut f = Fixture::new(&["bot"], &[]);
    let mut core = f.core();
    f.emit(&core.notify, ID);
    f.emit(&core.notify, "second-id");
    core.opts.webhook_transport = Arc::new(Panic);
    assert!(tick(&core));
    assert!(!delivery_pass(&core));
    assert_eq!(f.outcomes().last().unwrap(), "retry");
    core.opts.webhook_transport = f.transport.clone();
    assert!(tick(&core));
    assert!(!tick(&core));
    assert_eq!(f.transport.requests()[0].event_id, "second-id");
    f.clock.advance(Duration::from_secs(2));
    assert!(tick(&core));
    assert_eq!(f.transport.requests()[1].event_id, ID);
    assert_eq!(f.transport.requests()[1].attempt, 2);
    f.ended("delivered");
}

#[test]
fn a_missing_bearer_never_falls_back_to_unauthenticated_delivery() {
    let mut f = Fixture::new(&["bot"], &[]);
    f.fx.config
        .webhooks
        .get_mut(&name("bot"))
        .unwrap()
        .bearer_env = Some("UNSET".into());
    let core = f.core();
    f.emit(&core.notify, ID);
    assert!(tick(&core));
    assert!(!tick(&core));
    f.ended("rejected");
    let audit = f.lines(AUDIT);
    assert_eq!(audit[1]["error"], "other");
    assert!(audit[1]["http_status"].is_null());
    assert!(f.transport.requests().is_empty());
}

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

fn delivery_pass(core: &Core) -> bool {
    core.drain
        .seal_check(Vec::new, |_| true)
        .blockers
        .iter()
        .any(|b| {
            matches!(
                b,
                crate::drain::Blocker::BackgroundPass {
                    name: "webhook_delivery",
                    ..
                }
            )
        })
}

// Keep the proof that the actual signature was absent from every sink
// in memory. No request/header dumps, including on assertion failures.
fn receive(listener: &TcpListener, core: &Core, attempt: u32, expected: Option<&str>) -> String {
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5))
            }
            _ => panic!("missing loopback POST"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut reader = BufReader::new(&stream);
    let mut headers = String::new();
    while !headers.ends_with("\r\n\r\n") {
        assert!(reader.read_line(&mut headers).unwrap() > 0);
    }
    let header = |name: &str| {
        headers
            .lines()
            .filter_map(|line| line.split_once(": "))
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .unwrap()
            .1
    };
    assert!(header("Authorization") == format!("Bearer {BEARER}"));
    assert!(header("X-Strata-Delivery-Attempt") == attempt.to_string());
    let mut body = vec![0; header("Content-Length").parse().unwrap()];
    reader.read_exact(&mut body).unwrap();
    if let Some(expected) = expected {
        assert!(body == expected.as_bytes());
    } else {
        assert!(header("X-Strata-Event") == WEBHOOK_EVENT_TEST);
        let payload: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["event"], WEBHOOK_EVENT_TEST);
        assert!(payload["event_id"] == header("X-Strata-Event-Id"));
    }
    let signature = header("X-Strata-Signature");
    let (t, hex) = signature
        .strip_prefix("t=")
        .unwrap()
        .split_once(",v1=")
        .unwrap();
    let hook = name("bot");
    let src = SecretSource::from_config(&hook, &core.config.webhooks[&hook]);
    let secret = load_secret(&src, &|_| None).unwrap();
    assert!(signature == strata_notify::sign(&secret, t.parse().unwrap(), &body));
    assert!(delivery_pass(core));
    let status = if attempt == 1 { 503 } else { 200 };
    write!(
        stream,
        "HTTP/1.1 {status} Response\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    hex.to_owned()
}

#[test]
fn webhook_rpc_real_curl_reloads_the_key_only_holds_drain_during_post_and_redacts_all_sinks() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut f = Fixture::new(&["bot"], &[]);
    let key = f.path("signing-key");
    let hook = f.fx.config.webhooks.get_mut(&name("bot")).unwrap();
    hook.url = format!(
        "http://{}/canary-path?canary-query",
        listener.local_addr().unwrap()
    );
    hook.secret_env = None;
    hook.secret_file = Some(key.clone());
    let mut core = f.core();
    core.opts.webhook_transport = Arc::new(strata_notify::CurlTransport::default());
    let trace = Trace::default();
    // Keep two dispatches alive so tracing consults this thread's subscriber
    // even for sites already visited on other threads with no subscriber.
    let _other = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _guard = tracing::subscriber::set_default(trace.clone());
    let daemon = Daemon::start(&core).unwrap();
    let trackers = Trackers::new(&core);
    let server = Server::new(&daemon, &trackers);
    let fields = f.fields(ID);
    let expected = build(&fields).unwrap();
    let emitted = wire(
        &server,
        "webhook_emit",
        json!({
            "event":fields.event,"event_id":fields.event_id,"run_id":fields.run_id,"flow":fields.flow,
            "step":fields.step,"reason":fields.reason,"summary":fields.summary,"action_required":fields.action_required
        }),
    );
    assert_eq!(emitted["data"]["deliveries"][0]["state"], "queued");
    let mut signatures = Vec::new();
    const ROTATED: &str = "synthetic-rotated-secret";
    for (attempt, value) in [(1, SECRET), (2, ROTATED)] {
        fs::write(&key, value).unwrap();
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
        let hex = std::thread::scope(|s| {
            let server = s.spawn(|| receive(&listener, &core, attempt, Some(&expected.json)));
            assert!(tick(&core));
            server.join().unwrap()
        });
        signatures.push(hex);
        assert!(!delivery_pass(&core));
        f.clock.advance(Duration::from_secs(2));
    }
    f.ended("delivered");
    assert!(signatures[0] != signatures[1]);
    let before = f.lines(outbox::FILE);
    let tested = std::thread::scope(|s| {
        let receiver = s.spawn(|| receive(&listener, &core, 1, None));
        let reply = wire(&server, "webhook_test", json!({"name":"bot"}));
        signatures.push(receiver.join().unwrap());
        reply
    });
    error(&tested, "Busy", "webhook_delivery_failed");
    assert!(!delivery_pass(&core));
    assert_eq!(before, f.lines(outbox::FILE));
    assert_eq!(f.outcomes().last().unwrap(), "test_failed");
    let replies = json!([emitted, tested]).to_string();
    let audit = fs::read_to_string(f.path(AUDIT)).unwrap();
    let outbox = fs::read_to_string(f.path(outbox::FILE)).unwrap();
    let alerts = f.fx.alerts().join("\n");
    let trace = trace.0.lock().unwrap();
    assert!(trace.contains("delivered"));
    assert!(f.lines(AUDIT).iter().all(|r| r["host"] == "127.0.0.1"));
    assert!(trace.contains("test_failed"));
    for sink in [&audit, &outbox, &alerts, &*trace] {
        assert!(!sink.contains("v1="));
    }
    for sink in [&audit, &outbox, &alerts, &*trace, &replies] {
        for token in [
            SECRET,
            ROTATED,
            BEARER,
            "canary-path",
            "canary-query",
            "canary-header",
            &signatures[0],
            &signatures[1],
            &signatures[2],
        ] {
            assert!(!sink.contains(token), "sensitive value in webhook output");
        }
    }
    for sink in [&audit, &alerts, &*trace, &replies] {
        for text in ["private-summary", "private-reason", "private-command"] {
            assert!(!sink.contains(text), "unexpected payload text");
        }
    }
}
