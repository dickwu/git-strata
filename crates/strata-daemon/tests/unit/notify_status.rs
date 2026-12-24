//! `daemon_status.webhooks`: what a window may show of the hooks and of how
//! their last deliveries went.

use super::*;

fn hooks(server: &Server<'_, '_>) -> Value {
    let status = wire(server, "daemon_status", json!({ "webhooks": true }));
    assert_eq!(status["ok"], true, "{status}");
    status["data"]["webhooks"].clone()
}

#[test]
fn the_status_lists_every_hook_without_its_secrets() {
    let mut f = Fixture::new(&["bot", "off", "ops"], &[]);
    f.fx.config.webhooks.get_mut(&name("off")).unwrap().enabled = false;
    let ops = f.fx.config.webhooks.get_mut(&name("ops")).unwrap();
    ops.events = vec!["step.completed".into()];
    ops.url = "https://hooks.example.com/canary-path?canary-query".into();
    let core = f.core();
    with_server(&core, |server| {
        let plain = wire(server, "daemon_status", json!({}));
        assert!(plain["data"].get("webhooks").is_none(), "only when asked");
        let features = plain["data"]["features"].as_array().unwrap();
        assert!(features.contains(&json!("daemon_status.webhooks")));

        let v = hooks(server);
        assert_eq!(v["unavailable"], false);
        let events = strata_types::DEFAULT_WEBHOOK_EVENTS;
        let local = json!({"scheme":"http", "host":"127.0.0.1", "port":1, "path":"<redacted>"});
        assert_eq!(
            v["hooks"],
            json!([
                {"name":"bot", "enabled":true, "url":local, "events":events, "queued":0, "last":null},
                {"name":"off", "enabled":false, "url":local, "events":events, "queued":0, "last":null},
                {"name":"ops", "enabled":true,
                 "url":{"scheme":"https", "host":"hooks.example.com", "port":443, "path":"<redacted>"},
                 "events":["step.completed"], "queued":0, "last":null}
            ])
        );
        let text = v.to_string();
        for secret in ["canary", SECRET, BEARER, "NOTIFY_TEST", "X-Synthetic"] {
            assert!(!text.contains(secret), "{secret}: {text}");
        }
    });
}

#[test]
fn the_status_tells_how_each_hooks_last_delivery_went() {
    let mut f = Fixture::new(&["bot", "ops"], &[200, 404]);
    let core = f.core();
    with_server(&core, |server| {
        let emit = |params| assert_eq!(wire(server, "webhook_emit", params)["ok"], true);
        let hook = |i: usize| hooks(server)["hooks"][i].clone();
        emit(json!({"event":"flow.completed", "hooks":["bot"], "session":"s-abcdefgh"}));
        assert_eq!(
            (&hook(0)["queued"], &hook(0)["last"]),
            (&json!(1), &Value::Null)
        );
        assert!(tick(&core));
        let at = serde_rfc3339::format(&f.clock.now()).unwrap();
        assert_eq!(hook(0)["queued"], 0);
        assert_eq!(
            hook(0)["last"],
            json!({"at":at, "event":"flow.completed", "session":"s-abcdefgh",
                "outcome":"delivered", "http_status":200, "error":null})
        );
        assert_eq!(hook(1)["last"], Value::Null, "the other hook got nothing");

        f.clock.advance(Duration::from_secs(60));
        emit(json!({"event":"flow.failed", "hooks":["bot"]}));
        assert!(tick(&core));
        let last = hook(0)["last"].clone();
        assert_eq!(
            (
                &last["event"],
                &last["outcome"],
                &last["http_status"],
                &last["error"]
            ),
            (
                &json!("flow.failed"),
                &json!("rejected"),
                &json!(404),
                &json!("http_status")
            )
        );
        assert_eq!(last["session"], Value::Null);
        assert_ne!(last["at"], json!(at));
    });
}

#[test]
fn a_hook_without_its_key_says_so_and_a_skipped_event_is_no_delivery() {
    let mut f = Fixture::new(&["bot", "ops"], &[]);
    let bot = f.fx.config.webhooks.get_mut(&name("bot")).unwrap();
    bot.secret_env = Some("NOTIFY_TEST_ABSENT".into());
    let core = f.core();
    f.emit(&core.notify, ID);
    // `ops` is turned off while its event waits.
    let mut catalog = core.catalog.current().clone();
    catalog
        .config
        .webhooks
        .get_mut(&name("ops"))
        .unwrap()
        .enabled = false;
    core.catalog.publish(catalog);
    assert!(tick(&core));
    assert!(tick(&core));
    assert_eq!(f.outcomes()[2..], ["rejected", "skipped"]);
    with_server(&core, |server| {
        let v = hooks(server);
        let last = &v["hooks"][0]["last"];
        assert_eq!(
            (&last["outcome"], &last["error"]),
            (&json!("rejected"), &json!("credentials"))
        );
        assert_eq!(last["http_status"], Value::Null);
        assert_eq!(v["hooks"][1]["last"], Value::Null);
        assert!(!v.to_string().contains("NOTIFY_TEST_ABSENT"));
    });
}

#[test]
fn the_last_delivery_outlives_a_restart_and_an_older_journal_still_counts() {
    let mut f = Fixture::new(&["bot"], &[]);
    let mut core = f.core();
    f.emit(&core.notify, ID);
    assert!(tick(&core));
    let last = |core: &Core| {
        let mut last = Value::Null;
        with_server(core, |server| {
            last = hooks(server)["hooks"][0]["last"].clone()
        });
        last
    };
    let before = last(&core);
    assert_eq!(before["http_status"], 200);
    core.notify = Notifier::open(&core.opts);
    assert_eq!(last(&core), before);

    // What 0.3.18 wrote: no event, no status.
    let end = json!({
        "v": 1, "op": "end", "at": serde_rfc3339::format(&f.clock.now()).unwrap(),
        "event_id": "old-event", "hook": "bot", "outcome": "gave_up",
    });
    fs::write(f.path(outbox::FILE), format!("{end}\n")).unwrap();
    core.notify = Notifier::open(&core.opts);
    let old = last(&core);
    assert_eq!(old["outcome"], "gave_up");
    for unknown in ["event", "session", "http_status", "error"] {
        assert_eq!(old[unknown], Value::Null, "{unknown}");
    }
    // After a day nobody knows any more.
    f.clock.advance(TTL);
    assert_eq!(last(&core), Value::Null);
}

#[test]
fn an_unreadable_queue_is_reported() {
    let mut f = Fixture::new(&["bot"], &[]);
    let mut core = f.core();
    symlink("elsewhere", f.path(outbox::FILE)).unwrap();
    core.notify = Notifier::open(&core.opts);
    with_server(&core, |server| {
        let v = hooks(server);
        assert_eq!(v["unavailable"], true);
        assert_eq!(v["hooks"][0]["name"], "bot");
    });
}
