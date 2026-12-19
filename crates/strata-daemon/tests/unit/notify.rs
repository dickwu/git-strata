//! Drive a single iteration directly for exact clock boundaries. Also exercise
//! the real scoped thread via handlers::serve, and curl against loopback.

use crate::test_support as support;

use super::*;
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
use strata_notify::PostResult::Http;
use support::Dfx;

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
            ..worker.options()
        };
        startup::prepare(opts, self.fx.confirmer(vec![]).0, &move |path| {
            worker.open_git(path)
        })
        .unwrap()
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
fn receive(listener: &TcpListener, core: &Core, attempt: u32, expected: &str) -> String {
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
    assert!(body == expected.as_bytes());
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
fn real_curl_reloads_the_key_only_holds_drain_during_post_and_redacts_all_sinks() {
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
    let emission = f.emit(&core.notify, ID);
    let mut signatures = Vec::new();
    const ROTATED: &str = "synthetic-rotated-secret";
    for (attempt, value) in [(1, SECRET), (2, ROTATED)] {
        fs::write(&key, value).unwrap();
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
        let hex = std::thread::scope(|s| {
            let server = s.spawn(|| receive(&listener, &core, attempt, &emission.body.json));
            assert!(tick(&core));
            server.join().unwrap()
        });
        signatures.push(hex);
        assert!(!delivery_pass(&core));
        f.clock.advance(Duration::from_secs(2));
    }
    f.ended("delivered");
    assert!(signatures[0] != signatures[1]);
    let audit = fs::read_to_string(f.path(AUDIT)).unwrap();
    let outbox = fs::read_to_string(f.path(outbox::FILE)).unwrap();
    let alerts = f.fx.alerts().join("\n");
    let trace = trace.0.lock().unwrap();
    assert!(trace.contains("delivered"));
    assert!(f.lines(AUDIT).iter().all(|r| r["host"] == "127.0.0.1"));
    for sink in [&audit, &outbox, &alerts, &*trace] {
        for token in [
            SECRET,
            ROTATED,
            BEARER,
            "canary-path",
            "canary-query",
            "canary-header",
            "v1=",
            &signatures[0],
            &signatures[1],
        ] {
            assert!(!sink.contains(token), "sensitive value in webhook output");
        }
    }
    for sink in [&audit, &alerts, &*trace] {
        for text in ["private-summary", "private-reason", "private-command"] {
            assert!(!sink.contains(text), "unexpected payload text");
        }
    }
}
