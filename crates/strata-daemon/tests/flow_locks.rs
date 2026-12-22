//! `flow_lock` / `flow_locks` (feature `flow.lock`) through an in-process
//! daemon on a fake clock: the wire shapes, drain admission and a restart.

mod support;

use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use strata_daemon::handlers::{Server, Trackers};
use strata_daemon::rpc::parse_request;
use strata_daemon::seams::FlowLockClock;
use strata_daemon::startup::{self, Core, Daemon};
use strata_types::serde_rfc3339;
use support::Dfx;

const A: &str = "r-k3q7xm2abc";
const B: &str = "r-abcdefghij";

/// `Dfx::prepare` with the fake clock: a restart right after `close()` can
/// briefly see `daemon_running`, so the whole start is retried for 3 s.
fn start(fx: &Dfx, clock: &FlowLockClock) -> Core {
    fx.seed_pins();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        let mut opts = fx.options();
        opts.flow_lock_clock = Some(clock.clone());
        let fixture = opts.fixture.clone().unwrap();
        let started = startup::prepare(opts, fx.confirmer(vec![]).0, &move |p| fixture.open_git(p));
        match started {
            Err(e)
                if support::reason(&e) == Some("daemon_running")
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(20))
            }
            r => return r.unwrap(),
        }
    }
}

fn serve<T>(core: &Core, test: impl FnOnce(&Server<'_, '_>) -> T) -> T {
    let daemon = Daemon::start(core).unwrap();
    let trackers = Trackers::new(core);
    test(&Server::new(&daemon, &trackers))
}

fn call(server: &Server<'_, '_>, method: &str, params: Value) -> Value {
    let line = json!({ "id": 7, "method": method, "params": params }).to_string();
    let reply = server.handle(parse_request(line.as_bytes()).unwrap()).0;
    assert_eq!(reply["id"], 7);
    reply
}

fn data(reply: Value) -> Value {
    assert_eq!(reply["ok"], true, "{reply}");
    reply["data"].clone()
}

fn refused(reply: &Value, code: &str, reason: &str) {
    assert_eq!(reply["ok"], false, "{reply}");
    assert_eq!(reply["error"]["code"], code, "{reply}");
    assert_eq!(reply["error"]["detail"]["reason"], reason, "{reply}");
}

fn expiry(v: &Value) -> SystemTime {
    serde_rfc3339::parse(v["expires_at"].as_str().unwrap()).unwrap()
}

fn clock() -> FlowLockClock {
    FlowLockClock::new(SystemTime::UNIX_EPOCH + Duration::from_secs(1_797_630_067))
}

#[test]
fn flow_lock_round_trip_on_the_wire() {
    let fx = Dfx::new();
    let clock = clock();
    let core = start(&fx, &clock);
    serve(&core, |server| {
        let features = data(call(server, "daemon_status", json!({})))["features"].clone();
        assert!(features.as_array().unwrap().contains(&json!("flow.lock")));
        assert!(features.as_array().unwrap().contains(&json!("flow.queue")));
        assert_eq!(
            data(call(server, "flow_locks", json!({}))),
            json!({"locks": [], "queues": []})
        );

        let got = data(call(
            server,
            "flow_lock",
            json!({"op":"acquire","name":"gwd-release","run_id":A,"flow":"release","pid":4242}),
        ));
        let lease = got["lease_id"].clone();
        assert_eq!(lease.as_str().unwrap().len(), 32);
        assert_eq!(got["state"], "active");
        assert_eq!(got["reacquired"], false);
        assert_eq!(got["step"], Value::Null);

        clock.advance(Duration::from_secs(10));
        let held = call(
            server,
            "flow_lock",
            json!({"op":"acquire","name":"gwd-release","run_id":B,"flow":"hotfix"}),
        );
        refused(&held, "Busy", "flow_lock_held");
        let detail = &held["error"]["detail"];
        assert_eq!(detail["holder_run"], A);
        assert_eq!(detail["holder_flow"], "release");
        assert_eq!(detail["state"], "active");
        assert_eq!(detail["held_ms"], 10_000);
        assert_eq!(detail["retry_safe"], true);
        assert!(detail["expires_at"].is_string());

        let table = data(call(server, "flow_locks", json!({})));
        let row = &table["locks"][0];
        for key in [
            "name",
            "run_id",
            "lease_id",
            "flow",
            "step",
            "state",
            "ttl_s",
            "acquired_at",
            "expires_at",
            "holder",
            "held_ms",
        ] {
            assert!(row.get(key).is_some(), "{key} in {row}");
        }
        assert_eq!(row["holder"], json!({"pid": 4242}));

        let renewed = data(call(
            server,
            "flow_lock",
            json!({"op":"renew","name":"gwd-release","run_id":A,"lease_id":lease}),
        ));
        assert_eq!(expiry(&renewed), clock.now() + Duration::from_secs(120));
        refused(
            &call(
                server,
                "flow_lock",
                json!({"op":"renew","name":"gwd-release","run_id":B,"lease_id":lease}),
            ),
            "Busy",
            "flow_lock_lost",
        );
        let suspended = data(call(
            server,
            "flow_lock",
            json!({"op":"suspend","name":"gwd-release","run_id":A,"lease_id":lease,"ttl_s":3600}),
        ));
        assert_eq!(suspended["state"], "suspended");
        assert_eq!(expiry(&suspended), clock.now() + Duration::from_secs(3600));
        refused(
            &call(
                server,
                "flow_lock",
                json!({"op":"bogus","name":"x","run_id":A}),
            ),
            "InvalidInput",
            "flow_lock_op",
        );
        let released = data(call(
            server,
            "flow_lock",
            json!({"op":"release","name":"gwd-release","run_id":A,"lease_id":lease}),
        ));
        assert_eq!(released, json!({"name":"gwd-release","released":true}));
        assert_eq!(
            data(call(server, "flow_locks", json!({})))["locks"],
            json!([])
        );
    });
}

#[test]
fn a_drain_lets_a_running_step_renew_and_refuses_every_other_lock_change() {
    let fx = Dfx::new();
    let clock = clock();
    let core = start(&fx, &clock);
    serve(&core, |server| {
        let lease = data(call(
            server,
            "flow_lock",
            json!({"op":"acquire","name":"x","run_id":A}),
        ))["lease_id"]
            .clone();
        let drain = data(call(server, "drain", json!({"on": true})))["lease_id"].clone();
        // A heartbeat only moves a deadline in memory: refusing it for the
        // length of a drain would let another run take the lock.
        for _ in 0..3 {
            clock.advance(Duration::from_secs(100));
            let renewed = data(call(
                server,
                "flow_lock",
                json!({"op":"renew","name":"x","run_id":A,"lease_id":lease}),
            ));
            assert_eq!(expiry(&renewed), clock.now() + Duration::from_secs(120));
        }
        // A renew that changes ttl_s is written to the file.
        for refused_op in [
            json!({"op":"renew","name":"x","run_id":A,"lease_id":lease,"ttl_s":300}),
            json!({"op":"acquire","name":"y","run_id":B}),
            json!({"op":"suspend","name":"x","run_id":A,"lease_id":lease}),
            json!({"op":"release","name":"x","run_id":A,"lease_id":lease}),
            json!({"op":"enqueue","name":"x","run_id":B}),
            json!({"op":"dequeue","name":"x","run_id":B}),
        ] {
            refused(&call(server, "flow_lock", refused_op), "Busy", "draining");
        }
        assert_eq!(
            data(call(server, "flow_locks", json!({})))["locks"][0]["name"],
            "x"
        );
        data(call(
            server,
            "drain",
            json!({"on": false, "lease_id": drain}),
        ));
        data(call(
            server,
            "flow_lock",
            json!({"op":"release","name":"x","run_id":A,"lease_id":lease}),
        ));
    });
}

#[test]
fn a_daemon_restart_keeps_the_locks() {
    let fx = Dfx::new();
    let clock = clock();
    let core = start(&fx, &clock);
    let (active, suspended) = serve(&core, |server| {
        let active = data(call(
            server,
            "flow_lock",
            json!({"op":"acquire","name":"build","run_id":A,"step":"build"}),
        ))["lease_id"]
            .clone();
        let lease = data(call(
            server,
            "flow_lock",
            json!({"op":"acquire","name":"release","run_id":A,"flow":"release"}),
        ))["lease_id"]
            .clone();
        let held = data(call(
            server,
            "flow_lock",
            json!({"op":"suspend","name":"release","run_id":A,"lease_id":lease}),
        ));
        (active, held)
    });
    core.close().unwrap();
    let file = fx.config_dir.join("flow-locks.json");
    let mode =
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&file).unwrap().permissions());
    assert_eq!(mode & 0o777, 0o600);

    // A two-hour build: the daemon was gone well past the 120 s lease.
    clock.advance(Duration::from_secs(7200));
    let core = start(&fx, &clock);
    serve(&core, |server| {
        let table = data(call(server, "flow_locks", json!({})))["locks"].clone();
        assert_eq!(table[0]["name"], "build");
        assert_eq!(expiry(&table[0]), clock.now() + Duration::from_secs(120));
        assert_eq!(table[1]["name"], "release");
        assert_eq!(table[1]["state"], "suspended");
        assert_eq!(expiry(&table[1]), expiry(&suspended));
        data(call(
            server,
            "flow_lock",
            json!({"op":"renew","name":"build","run_id":A,"lease_id":active}),
        ));
        refused(
            &call(
                server,
                "flow_lock",
                json!({"op":"acquire","name":"release","run_id":B}),
            ),
            "Busy",
            "flow_lock_held",
        );
        // The 4 h hold runs out on the wall clock, asleep or not.
        clock.sleep(Duration::from_secs(4 * 3600 - 7200));
        data(call(
            server,
            "flow_lock",
            json!({"op":"acquire","name":"release","run_id":B}),
        ));
    });
    core.close().unwrap();
}

#[test]
fn flow_queue_round_trip_and_feature_advertisement() {
    assert!(strata_daemon::FEATURES.contains(&"flow.queue"));
    let fx = Dfx::new();
    let clock = clock();
    let core = start(&fx, &clock);
    serve(&core, |server| {
        let lease_a = data(call(
            server,
            "flow_lock",
            json!({"op":"acquire","name":"build","run_id":A}),
        ))["lease_id"]
            .clone();
        let q = data(call(
            server,
            "flow_lock",
            json!({"op":"enqueue","name":"build","run_id":B,"settle_secs":2,"flow":"nightly"}),
        ));
        assert_eq!(q["queued"], true);
        assert_eq!(q["position"], 1);
        assert_eq!(q["promoted"], false);

        let table = data(call(server, "flow_locks", json!({})));
        assert_eq!(table["queues"][0]["name"], "build");
        assert_eq!(table["queues"][0]["waiters"][0]["run_id"], B);

        data(call(
            server,
            "flow_lock",
            json!({"op":"release","name":"build","run_id":A,"lease_id":lease_a}),
        ));
        refused(
            &call(
                server,
                "flow_lock",
                json!({"op":"acquire","name":"build","run_id":B}),
            ),
            "Busy",
            "flow_lock_settling",
        );
        clock.advance(Duration::from_secs(2));
        let claimed = data(call(
            server,
            "flow_lock",
            json!({"op":"acquire","name":"build","run_id":B}),
        ));
        assert_eq!(claimed["run_id"], B);
    });
    core.close().unwrap();
}
