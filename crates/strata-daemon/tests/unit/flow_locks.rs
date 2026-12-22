//! The lease table on a fake clock and a temp config dir: grants, refusals,
//! the two expiry clocks, persistence, restart and an unreadable file.

use super::*;
use crate::seams::FlowLockClock;
use std::os::unix::fs::PermissionsExt;

const A: &str = "r-k3q7xm2abc";
const B: &str = "r-abcdefghij";

struct Fx {
    dir: tempfile::TempDir,
    clock: FlowLockClock,
}

impl Fx {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            clock: FlowLockClock::new(SystemTime::UNIX_EPOCH + Duration::from_secs(1_797_630_067)),
        }
    }

    /// A daemon start: the table read back from the directory.
    fn open(&self) -> FlowLocks {
        FlowLocks::with_clock(self.dir.path(), Arc::new(self.clock.clone()))
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join(FILE_NAME)
    }

    fn file(&self) -> Value {
        serde_json::from_slice(&fs::read(self.path()).unwrap()).unwrap()
    }
}

fn call(locks: &FlowLocks, v: Value) -> Result<Value> {
    locks.command(&serde_json::from_value(v).unwrap())
}

fn acquire(locks: &FlowLocks, name: &str, run: &str) -> Result<Value> {
    call(
        locks,
        json!({"op":"acquire","name":name,"run_id":run,"flow":"release","pid":4242}),
    )
}

fn op(locks: &FlowLocks, op: &str, name: &str, run: &str, lease: &Value) -> Result<Value> {
    call(
        locks,
        json!({"op":op,"name":name,"run_id":run,"lease_id":lease}),
    )
}

fn refused(r: Result<Value>, code: Code, reason: &str) -> Value {
    let e = r.expect_err("must be refused");
    assert_eq!(e.code, code, "{e:?}");
    let detail = e.detail.unwrap();
    assert_eq!(detail["reason"], reason, "{detail}");
    detail
}

fn expiry(v: &Value) -> SystemTime {
    serde_rfc3339::parse(v["expires_at"].as_str().unwrap()).unwrap()
}

fn names(locks: &FlowLocks) -> Vec<String> {
    locks.list().unwrap()["locks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["name"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn acquire_grants_once_and_refuses_another_run_with_the_holder() {
    let fx = Fx::new();
    let locks = fx.open();
    let got = acquire(&locks, "gwd-release", A).unwrap();
    assert_eq!(got["state"], "active");
    assert_eq!(got["ttl_s"], DEFAULT_TTL_S);
    assert_eq!(got["reacquired"], false);
    assert_eq!(got["holder"], json!({"pid": 4242}));
    assert!(valid_lease_id(got["lease_id"].as_str().unwrap()));
    assert_eq!(expiry(&got), fx.clock.now() + Duration::from_secs(120));

    fx.clock.advance(Duration::from_secs(30));
    let detail = refused(
        acquire(&locks, "gwd-release", B),
        Code::Busy,
        "flow_lock_held",
    );
    assert_eq!(detail["holder_run"], A);
    assert_eq!(detail["holder_flow"], "release");
    assert_eq!(detail["state"], "active");
    assert_eq!(detail["held_ms"], 30_000);
    assert_eq!(detail["retry_safe"], true);
    assert_eq!(
        serde_rfc3339::parse(detail["expires_at"].as_str().unwrap()).unwrap(),
        fx.clock.now() + Duration::from_secs(90)
    );
    // Another name is independent.
    acquire(&locks, "other", B).unwrap();
    assert_eq!(names(&locks), ["gwd-release", "other"]);
    let listed = locks.list().unwrap();
    assert_eq!(listed["locks"][0]["held_ms"], 30_000);
    assert_eq!(listed["locks"][0]["lease_id"], got["lease_id"]);
}

#[test]
fn the_same_run_takes_its_lock_back_with_the_same_lease() {
    let fx = Fx::new();
    let locks = fx.open();
    let got = acquire(&locks, "x", A).unwrap();
    let lease = got["lease_id"].clone();
    op(&locks, "suspend", "x", A, &lease).unwrap();
    fx.clock.advance(Duration::from_secs(600));
    let again = call(
        &locks,
        json!({"op":"acquire","name":"x","run_id":A,"flow":"release","step":"s2","ttl_s":300}),
    )
    .unwrap();
    assert_eq!(again["lease_id"], lease);
    assert_eq!(again["reacquired"], true);
    assert_eq!(again["state"], "active");
    assert_eq!(again["ttl_s"], 300);
    assert_eq!(again["step"], "s2");
    assert_eq!(again["holder"]["pid"], Value::Null);
    assert_eq!(again["acquired_at"], got["acquired_at"]);
    assert_eq!(expiry(&again), fx.clock.now() + Duration::from_secs(300));
}

#[test]
fn an_active_lease_expires_on_the_monotonic_clock_only() {
    let fx = Fx::new();
    let locks = fx.open();
    acquire(&locks, "x", A).unwrap();
    // The machine sleeps for a day: the runner slept too.
    fx.clock.sleep(Duration::from_secs(86_400));
    refused(acquire(&locks, "x", B), Code::Busy, "flow_lock_held");
    fx.clock.advance(Duration::from_secs(119));
    refused(acquire(&locks, "x", B), Code::Busy, "flow_lock_held");
    fx.clock.advance(Duration::from_secs(1));
    assert!(names(&locks).is_empty());
    let next = acquire(&locks, "x", B).unwrap();
    assert_eq!(next["run_id"], B);
    assert_eq!(next["reacquired"], false);
}

#[test]
fn renew_keeps_the_lock_and_anything_but_the_live_lease_is_lost() {
    let fx = Fx::new();
    let locks = fx.open();
    let lease = acquire(&locks, "x", A).unwrap()["lease_id"].clone();
    for _ in 0..5 {
        fx.clock.advance(Duration::from_secs(100));
        let renewed = op(&locks, "renew", "x", A, &lease).unwrap();
        assert_eq!(expiry(&renewed), fx.clock.now() + Duration::from_secs(120));
        refused(acquire(&locks, "x", B), Code::Busy, "flow_lock_held");
    }
    let other = json!("0123456789abcdef0123456789abcdef");
    let detail = refused(
        op(&locks, "renew", "x", A, &other),
        Code::Busy,
        "flow_lock_lost",
    );
    assert_eq!(detail["state"], "active");
    refused(
        op(&locks, "renew", "x", B, &lease),
        Code::Busy,
        "flow_lock_lost",
    );
    let detail = refused(
        op(&locks, "renew", "y", A, &lease),
        Code::Busy,
        "flow_lock_lost",
    );
    assert_eq!(detail["state"], Value::Null);

    // A late heartbeat does not turn a suspended lock back into a lease.
    op(&locks, "suspend", "x", A, &lease).unwrap();
    let detail = refused(
        op(&locks, "renew", "x", A, &lease),
        Code::Busy,
        "flow_lock_lost",
    );
    assert_eq!(detail["state"], "suspended");
    assert_eq!(locks.list().unwrap()["locks"][0]["state"], "suspended");

    // An expired lease is lost even if nobody took the lock.
    let lease = acquire(&locks, "z", A).unwrap()["lease_id"].clone();
    fx.clock.advance(Duration::from_secs(120));
    refused(
        op(&locks, "renew", "z", A, &lease),
        Code::Busy,
        "flow_lock_lost",
    );
}

#[test]
fn a_suspended_lock_expires_on_the_wall_clock_only() {
    let fx = Fx::new();
    let locks = fx.open();
    let lease = acquire(&locks, "x", A).unwrap()["lease_id"].clone();
    let held = op(&locks, "suspend", "x", A, &lease).unwrap();
    assert_eq!(held["state"], "suspended");
    assert_eq!(
        expiry(&held),
        fx.clock.now() + Duration::from_secs(DEFAULT_HOLD_S.into())
    );
    // No heartbeat while waiting for a human: the lease's ttl does not apply.
    fx.clock.advance(Duration::from_secs(3600));
    let detail = refused(acquire(&locks, "x", B), Code::Busy, "flow_lock_held");
    assert_eq!(detail["state"], "suspended");
    // Sleep counts towards the hold.
    fx.clock.sleep(Duration::from_secs(3 * 3600 - 1));
    refused(acquire(&locks, "x", B), Code::Busy, "flow_lock_held");
    fx.clock.sleep(Duration::from_secs(1));
    acquire(&locks, "x", B).unwrap();

    let lease = acquire(&locks, "y", A).unwrap()["lease_id"].clone();
    let held = call(
        &locks,
        json!({"op":"suspend","name":"y","run_id":A,"lease_id":lease,"ttl_s":MAX_HOLD_S}),
    )
    .unwrap();
    assert_eq!(
        expiry(&held),
        fx.clock.now() + Duration::from_secs(MAX_HOLD_S.into())
    );
    // Suspending again sets a new hold.
    let held = call(
        &locks,
        json!({"op":"suspend","name":"y","run_id":A,"lease_id":lease,"ttl_s":60}),
    )
    .unwrap();
    assert_eq!(expiry(&held), fx.clock.now() + Duration::from_secs(60));
}

#[test]
fn release_removes_the_lock_and_a_missing_one_is_success() {
    let fx = Fx::new();
    let locks = fx.open();
    let lease = acquire(&locks, "x", A).unwrap()["lease_id"].clone();
    let other = json!("0123456789abcdef0123456789abcdef");
    refused(
        op(&locks, "release", "x", A, &other),
        Code::Busy,
        "flow_lock_lost",
    );
    refused(
        op(&locks, "release", "x", B, &lease),
        Code::Busy,
        "flow_lock_lost",
    );
    assert_eq!(
        op(&locks, "release", "x", A, &lease).unwrap(),
        json!({"name":"x","released":true})
    );
    assert_eq!(
        op(&locks, "release", "x", A, &lease).unwrap(),
        json!({"name":"x","released":false})
    );
    // A suspended lock is released the same way.
    let lease = acquire(&locks, "x", A).unwrap()["lease_id"].clone();
    op(&locks, "suspend", "x", A, &lease).unwrap();
    assert_eq!(
        op(&locks, "release", "x", A, &lease).unwrap()["released"],
        true
    );
    acquire(&locks, "x", B).unwrap();
}

#[test]
fn the_file_is_written_on_acquire_suspend_and_release_but_not_on_a_plain_renew() {
    let fx = Fx::new();
    let locks = fx.open();
    assert!(!fx.path().exists(), "no file before the first lock");
    let lease = acquire(&locks, "x", A).unwrap()["lease_id"].clone();
    let mode = fs::metadata(fx.path()).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let file = fx.file();
    assert_eq!(file["v"], 1);
    assert_eq!(file["locks"][0]["name"], "x");
    assert_eq!(file["locks"][0]["lease_id"], lease);
    assert_eq!(file["locks"][0]["state"], "active");
    assert_eq!(file["locks"][0]["holder"], json!({"pid": 4242}));
    assert!(file["locks"][0].get("held_ms").is_none());

    let bytes = fs::read(fx.path()).unwrap();
    fx.clock.advance(Duration::from_secs(60));
    op(&locks, "renew", "x", A, &lease).unwrap();
    assert_eq!(
        fs::read(fx.path()).unwrap(),
        bytes,
        "a renew stays in memory"
    );
    call(
        &locks,
        json!({"op":"renew","name":"x","run_id":A,"lease_id":lease,"ttl_s":600}),
    )
    .unwrap();
    assert_eq!(
        fx.file()["locks"][0]["ttl_s"],
        600,
        "a new ttl_s is written"
    );

    op(&locks, "suspend", "x", A, &lease).unwrap();
    assert_eq!(fx.file()["locks"][0]["state"], "suspended");
    op(&locks, "release", "x", A, &lease).unwrap();
    assert_eq!(fx.file()["locks"], json!([]));
    let leftovers: Vec<_> = fs::read_dir(fx.dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .filter(|n| n != FILE_NAME)
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn a_restart_gives_active_leases_a_full_ttl_and_keeps_suspended_expiry() {
    let fx = Fx::new();
    let locks = fx.open();
    let active = acquire(&locks, "build", A).unwrap()["lease_id"].clone();
    let lease = acquire(&locks, "release", A).unwrap()["lease_id"].clone();
    let held = call(
        &locks,
        json!({"op":"suspend","name":"release","run_id":A,"lease_id":lease,"ttl_s":7200}),
    )
    .unwrap();
    let hold_until = expiry(&held);
    drop(locks);

    // Down for an hour: far past the active lease, within the hold.
    fx.clock.advance(Duration::from_secs(3600));
    let locks = fx.open();
    let listed = locks.list().unwrap()["locks"].clone();
    assert_eq!(listed[0]["name"], "build");
    assert_eq!(
        expiry(&listed[0]),
        fx.clock.now() + Duration::from_secs(120)
    );
    assert_eq!(listed[1]["name"], "release");
    assert_eq!(expiry(&listed[1]), hold_until);
    // The live runner renews with the lease it had.
    fx.clock.advance(Duration::from_secs(100));
    op(&locks, "renew", "build", A, &active).unwrap();
    refused(acquire(&locks, "build", B), Code::Busy, "flow_lock_held");
    refused(acquire(&locks, "release", B), Code::Busy, "flow_lock_held");
    // The resumed run takes its suspended lock back.
    assert_eq!(acquire(&locks, "release", A).unwrap()["lease_id"], lease);
    drop(locks);

    // A runner that died gets no more than the grace.
    let locks = fx.open();
    fx.clock.advance(Duration::from_secs(120));
    assert!(names(&locks).is_empty());
    drop(locks);

    // A hold that ran out while the daemon was down is gone at start.
    let fx = Fx::new();
    let locks = fx.open();
    let lease = acquire(&locks, "x", A).unwrap()["lease_id"].clone();
    call(
        &locks,
        json!({"op":"suspend","name":"x","run_id":A,"lease_id":lease,"ttl_s":60}),
    )
    .unwrap();
    drop(locks);
    fx.clock.sleep(Duration::from_secs(60));
    let locks = fx.open();
    assert_eq!(names(&locks), Vec::<String>::new());
    acquire(&locks, "x", B).unwrap();
}

#[test]
fn an_unreadable_file_refuses_every_call_and_is_never_overwritten() {
    let fx = Fx::new();
    let good = {
        let locks = fx.open();
        acquire(&locks, "x", A).unwrap();
        fs::read(fx.path()).unwrap()
    };
    let text = String::from_utf8(good.clone()).unwrap();
    let damaged: Vec<Vec<u8>> = vec![
        b"{\"v\":1,\"locks\":[".to_vec(),
        text.replace("\"v\": 1", "\"v\": 2").into_bytes(),
        text.replace("\"state\": \"active\"", "\"state\": \"held\"")
            .into_bytes(),
        text.replace("\"ttl_s\": 120", "\"ttl_s\": 0").into_bytes(),
        text.replace("\"name\": \"x\"", "\"name\": \"X\"")
            .into_bytes(),
        // The same lock twice.
        {
            let mut v: Value = serde_json::from_slice(&good).unwrap();
            let entry = v["locks"][0].clone();
            v["locks"].as_array_mut().unwrap().push(entry);
            serde_json::to_vec(&v).unwrap()
        },
    ];
    for bytes in damaged {
        assert_ne!(bytes, good);
        fs::write(fx.path(), &bytes).unwrap();
        let locks = fx.open();
        let detail = refused(
            acquire(&locks, "y", B),
            Code::Corrupt,
            "flow_locks_unavailable",
        );
        assert!(detail["path"].as_str().unwrap().ends_with(FILE_NAME));
        refused(locks.list(), Code::Corrupt, "flow_locks_unavailable");
        let lease = json!("0123456789abcdef0123456789abcdef");
        refused(
            op(&locks, "release", "x", A, &lease),
            Code::Corrupt,
            "flow_locks_unavailable",
        );
        assert_eq!(fs::read(fx.path()).unwrap(), bytes, "never overwritten");
    }

    // Repairing the file takes effect on the next call, without a restart.
    let locks = fx.open();
    refused(locks.list(), Code::Corrupt, "flow_locks_unavailable");
    fs::write(fx.path(), &good).unwrap();
    assert_eq!(names(&locks), ["x"]);
    refused(acquire(&locks, "x", B), Code::Busy, "flow_lock_held");
    fs::write(fx.path(), b"not json").unwrap();
    let locks = fx.open();
    fs::remove_file(fx.path()).unwrap();
    acquire(&locks, "x", B).unwrap();

    // Not a regular file.
    fs::remove_file(fx.path()).unwrap();
    std::os::unix::fs::symlink(fx.dir.path().join("elsewhere"), fx.path()).unwrap();
    refused(fx.open().list(), Code::Corrupt, "flow_locks_unavailable");
}

#[test]
fn a_lock_that_cannot_be_written_is_not_granted() {
    let fx = Fx::new();
    let locks = fx.open();
    let lease = acquire(&locks, "x", A).unwrap()["lease_id"].clone();
    let before = fs::read(fx.path()).unwrap();
    let dir = fx.dir.path();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o500)).unwrap();
    let results = [
        acquire(&locks, "y", A),
        op(&locks, "suspend", "x", A, &lease),
        op(&locks, "release", "x", A, &lease),
    ];
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    for r in results {
        assert!(r.is_err(), "{r:?}");
    }
    assert_eq!(fs::read(fx.path()).unwrap(), before);
    let listed = locks.list().unwrap()["locks"].clone();
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["state"], "active");
    // A plain renew writes nothing, so it still works.
    fs::set_permissions(dir, fs::Permissions::from_mode(0o500)).unwrap();
    let renewed = op(&locks, "renew", "x", A, &lease);
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    renewed.unwrap();
    acquire(&locks, "y", A).unwrap();
}

#[test]
fn at_most_64_locks_are_held() {
    let fx = Fx::new();
    let locks = fx.open();
    let mut first = Value::Null;
    for i in 0..CAPACITY {
        let got = acquire(&locks, &format!("lock-{i}"), A).unwrap();
        if i == 0 {
            first = got["lease_id"].clone();
        }
    }
    let detail = refused(
        acquire(&locks, "one-more", B),
        Code::Busy,
        "flow_locks_full",
    );
    assert_eq!(detail["capacity"], CAPACITY);
    assert_eq!(detail["retry_safe"], true);
    // The same run can still take back one it holds.
    acquire(&locks, "lock-1", A).unwrap();
    op(&locks, "release", "lock-0", A, &first).unwrap();
    acquire(&locks, "one-more", B).unwrap();
}

#[test]
fn params_are_checked_before_the_table() {
    let fx = Fx::new();
    let locks = fx.open();
    let lease = "0123456789abcdef0123456789abcdef";
    let cases = [
        (json!({"op":"steal","name":"x","run_id":A}), "flow_lock_op"),
        (
            json!({"op":"acquire","name":"","run_id":A}),
            "flow_lock_name",
        ),
        (
            json!({"op":"acquire","name":"-x","run_id":A}),
            "flow_lock_name",
        ),
        (
            json!({"op":"acquire","name":"X","run_id":A}),
            "flow_lock_name",
        ),
        (
            json!({"op":"acquire","name":"a/b","run_id":A}),
            "flow_lock_name",
        ),
        (
            json!({"op":"acquire","name":"a".repeat(65),"run_id":A}),
            "flow_lock_name",
        ),
        (
            json!({"op":"acquire","name":"x","run_id":"r-short"}),
            "flow_lock_run_id",
        ),
        (
            json!({"op":"acquire","name":"x","run_id":"k3q7xm2abc"}),
            "flow_lock_run_id",
        ),
        (
            json!({"op":"acquire","name":"x","run_id":A,"lease_id":lease}),
            "flow_lock_params",
        ),
        (
            json!({"op":"acquire","name":"x","run_id":A,"ttl_s":0}),
            "flow_lock_ttl",
        ),
        (
            json!({"op":"acquire","name":"x","run_id":A,"ttl_s":601}),
            "flow_lock_ttl",
        ),
        (
            json!({"op":"acquire","name":"x","run_id":A,"flow":"Release"}),
            "flow_lock_flow",
        ),
        (
            json!({"op":"acquire","name":"x","run_id":A,"flow":"a".repeat(49)}),
            "flow_lock_flow",
        ),
        (
            json!({"op":"acquire","name":"x","run_id":A,"step":"a.b"}),
            "flow_lock_step",
        ),
        (
            json!({"op":"acquire","name":"x","run_id":A,"pid":0}),
            "flow_lock_pid",
        ),
        (
            json!({"op":"acquire","name":"x","run_id":A,"pid":u32::MAX}),
            "flow_lock_pid",
        ),
        (
            json!({"op":"renew","name":"x","run_id":A}),
            "flow_lock_lease_id",
        ),
        (
            json!({"op":"renew","name":"x","run_id":A,"lease_id":"ABCDEF0123456789ABCDEF0123456789"}),
            "flow_lock_lease_id",
        ),
        (
            json!({"op":"renew","name":"x","run_id":A,"lease_id":"abc"}),
            "flow_lock_lease_id",
        ),
        (
            json!({"op":"renew","name":"x","run_id":A,"lease_id":lease,"pid":1}),
            "flow_lock_params",
        ),
        (
            json!({"op":"renew","name":"x","run_id":A,"lease_id":lease,"ttl_s":601}),
            "flow_lock_ttl",
        ),
        (
            json!({"op":"suspend","name":"x","run_id":A,"lease_id":lease,"ttl_s":0}),
            "flow_lock_ttl",
        ),
        (
            json!({"op":"suspend","name":"x","run_id":A,"lease_id":lease,"ttl_s":MAX_HOLD_S + 1}),
            "flow_lock_ttl",
        ),
        (
            json!({"op":"suspend","name":"x","run_id":A,"lease_id":lease,"flow":"f"}),
            "flow_lock_params",
        ),
        (
            json!({"op":"release","name":"x","run_id":A}),
            "flow_lock_lease_id",
        ),
        (
            json!({"op":"release","name":"x","run_id":A,"lease_id":lease,"ttl_s":5}),
            "flow_lock_params",
        ),
        (
            json!({"op":"release","name":"x","run_id":A,"lease_id":lease,"step":"s"}),
            "flow_lock_params",
        ),
    ];
    for (params, reason) in cases {
        let e = call(&locks, params.clone()).expect_err(&params.to_string());
        assert_eq!(e.code, Code::InvalidInput, "{params}");
        assert_eq!(e.detail.unwrap()["reason"], reason, "{params}");
    }
    assert!(!fx.path().exists(), "a refused call writes nothing");
    // The edges that are valid.
    for name in ["a", "0", "a.b_c-d", &"a".repeat(64)] {
        acquire(&locks, name, A).unwrap();
    }
    call(
        &locks,
        json!({"op":"acquire","name":"t","run_id":A,"ttl_s":MAX_TTL_S,"flow":"a".repeat(48),"step":"s_1-2","pid":i32::MAX}),
    )
    .unwrap();
    call(
        &locks,
        json!({"op":"acquire","name":"u","run_id":A,"ttl_s":1}),
    )
    .unwrap();
}

const C: &str = "r-cccccccccc";
const D: &str = "r-dddddddddd";

#[test]
fn fifo_queue_ordering_blocks_jumpers_and_promotes_on_release() {
    let fx = Fx::new();
    let locks = fx.open();

    let lease_a = acquire(&locks, "build", A).unwrap();
    let q_b = call(
        &locks,
        json!({"op":"enqueue","name":"build","run_id":B,"flow":"nightly","pid":101}),
    )
    .unwrap();
    assert_eq!(q_b["queued"], true);
    assert_eq!(q_b["position"], 1);
    assert_eq!(q_b["promoted"], false);
    assert_eq!(q_b["can_claim"], false);
    assert_eq!(q_b["holder"]["run_id"], A);

    let q_c = call(
        &locks,
        json!({"op":"enqueue","name":"build","run_id":C,"flow":"nightly","pid":102}),
    )
    .unwrap();
    assert_eq!(q_c["position"], 2);
    assert_eq!(q_c["queue_len"], 2);

    // list() exposes both the active lease and the ordered queue.
    let listed = locks.list().unwrap();
    assert_eq!(listed["queues"][0]["name"], "build");
    assert_eq!(listed["queues"][0]["waiters"][0]["run_id"], B);
    assert_eq!(listed["queues"][0]["waiters"][0]["position"], 1);
    assert_eq!(listed["queues"][0]["waiters"][1]["run_id"], C);
    assert_eq!(listed["queues"][0]["waiters"][1]["position"], 2);

    // Release A -> B is promoted immediately; C and unqueued D cannot jump ahead.
    op(&locks, "release", "build", A, &lease_a["lease_id"]).unwrap();
    let d_err = refused(acquire(&locks, "build", D), Code::Busy, "flow_lock_queued");
    assert_eq!(d_err["head_run"], B);
    let c_err = refused(acquire(&locks, "build", C), Code::Busy, "flow_lock_queued");
    assert_eq!(c_err["head_run"], B);

    // B polls enqueue -> promoted and ready to claim.
    let q_b2 = call(&locks, json!({"op":"enqueue","name":"build","run_id":B})).unwrap();
    assert_eq!(q_b2["promoted"], true);
    assert_eq!(q_b2["can_claim"], true);
    assert_eq!(q_b2["ready_in_ms"], 0);

    // B claims via acquire -> C advances to position 1 (waiting behind B).
    let lease_b = acquire(&locks, "build", B).unwrap();
    let q_c2 = call(&locks, json!({"op":"enqueue","name":"build","run_id":C})).unwrap();
    assert_eq!(q_c2["position"], 1);
    assert_eq!(q_c2["promoted"], false);
    assert_eq!(q_c2["holder"]["run_id"], B);

    // Release B -> C is promoted and claims.
    op(&locks, "release", "build", B, &lease_b["lease_id"]).unwrap();
    let lease_c = acquire(&locks, "build", C).unwrap();
    assert_eq!(lease_c["run_id"], C);
    assert_eq!(locks.list().unwrap()["queues"].as_array().unwrap().len(), 0);
}

#[test]
fn promotion_on_holder_expiry_and_settle_secs_delay() {
    let fx = Fx::new();
    let locks = fx.open();

    call(
        &locks,
        json!({"op":"acquire","name":"build","run_id":A,"ttl_s":10}),
    )
    .unwrap();
    let q_b = call(
        &locks,
        json!({"op":"enqueue","name":"build","run_id":B,"settle_secs":5}),
    )
    .unwrap();
    assert_eq!(q_b["promoted"], false);

    // Holder A expires on monotonic clock.
    fx.clock.advance(Duration::from_secs(10));
    let q_b_settle = call(&locks, json!({"op":"enqueue","name":"build","run_id":B})).unwrap();
    assert_eq!(q_b_settle["promoted"], true);
    assert_eq!(q_b_settle["can_claim"], false);
    assert_eq!(q_b_settle["ready_in_ms"], 5000);

    // Acquire before settle_secs elapses is refused with flow_lock_settling.
    let err = refused(
        acquire(&locks, "build", B),
        Code::Busy,
        "flow_lock_settling",
    );
    assert_eq!(err["ready_in_ms"], 5000);

    // After 5s settle delay, B can claim.
    fx.clock.advance(Duration::from_secs(5));
    let q_b_ready = call(&locks, json!({"op":"enqueue","name":"build","run_id":B})).unwrap();
    assert_eq!(q_b_ready["can_claim"], true);
    assert_eq!(q_b_ready["ready_in_ms"], 0);
    let lease_b = acquire(&locks, "build", B).unwrap();
    assert_eq!(lease_b["run_id"], B);
}

#[test]
fn dead_waiter_claim_ttl_expiry_promotes_next_waiter() {
    let fx = Fx::new();
    let locks = fx.open();

    let lease_a = acquire(&locks, "build", A).unwrap();
    call(&locks, json!({"op":"enqueue","name":"build","run_id":B})).unwrap();
    call(&locks, json!({"op":"enqueue","name":"build","run_id":C})).unwrap();
    op(&locks, "release", "build", A, &lease_a["lease_id"]).unwrap();

    // B is promoted, but never claims (e.g., dead runner).
    fx.clock
        .advance(Duration::from_secs(CLAIM_TTL_S as u64 - 1));
    refused(acquire(&locks, "build", C), Code::Busy, "flow_lock_queued");

    // At CLAIM_TTL_S, B's claim expires and C is promoted automatically.
    fx.clock.advance(Duration::from_secs(1));
    let q_c = call(&locks, json!({"op":"enqueue","name":"build","run_id":C})).unwrap();
    assert_eq!(q_c["position"], 1);
    assert_eq!(q_c["promoted"], true);
    assert_eq!(q_c["can_claim"], true);
    let lease_c = acquire(&locks, "build", C).unwrap();
    assert_eq!(lease_c["run_id"], C);
}

#[test]
fn dequeue_removes_waiter_and_promotes_next_if_head() {
    let fx = Fx::new();
    let locks = fx.open();

    let lease_a = acquire(&locks, "build", A).unwrap();
    call(&locks, json!({"op":"enqueue","name":"build","run_id":B})).unwrap();
    call(&locks, json!({"op":"enqueue","name":"build","run_id":C})).unwrap();
    op(&locks, "release", "build", A, &lease_a["lease_id"]).unwrap();

    // Dequeue promoted head B -> C is immediately promoted.
    let deq = call(&locks, json!({"op":"dequeue","name":"build","run_id":B})).unwrap();
    assert_eq!(deq["dequeued"], true);
    // Idempotent second dequeue.
    let deq2 = call(&locks, json!({"op":"dequeue","name":"build","run_id":B})).unwrap();
    assert_eq!(deq2["dequeued"], false);

    let lease_c = acquire(&locks, "build", C).unwrap();
    assert_eq!(lease_c["run_id"], C);
}

#[test]
fn enqueue_and_dequeue_validate_params() {
    let fx = Fx::new();
    let locks = fx.open();

    let e = call(
        &locks,
        json!({"op":"enqueue","name":"x","run_id":A,"settle_secs":MAX_SETTLE_S + 1}),
    )
    .unwrap_err();
    assert_eq!(e.code, Code::InvalidInput);
    assert_eq!(e.detail.unwrap()["reason"], "flow_lock_settle_secs");

    let e = call(
        &locks,
        json!({"op":"dequeue","name":"x","run_id":A,"settle_secs":1}),
    )
    .unwrap_err();
    assert_eq!(e.code, Code::InvalidInput);
    assert_eq!(e.detail.unwrap()["reason"], "flow_lock_params");
}

fn enqueue(locks: &FlowLocks, run: &str) -> Value {
    call(locks, json!({"op":"enqueue","name":"build","run_id":run})).unwrap()
}

#[test]
fn a_dead_head_does_not_block_the_queue_for_its_whole_settle_time() {
    let fx = Fx::new();
    let locks = fx.open();
    let lease_a = acquire(&locks, "build", A).unwrap()["lease_id"].clone();
    call(
        &locks,
        json!({"op":"enqueue","name":"build","run_id":B,"settle_secs":600}),
    )
    .unwrap();
    enqueue(&locks, C);
    op(&locks, "release", "build", A, &lease_a).unwrap();
    assert_eq!(enqueue(&locks, B)["ready_in_ms"], 600_000);

    // B's runner is killed here; C polls on.
    for _ in 0..5 {
        fx.clock.advance(Duration::from_secs(10));
        assert_eq!(enqueue(&locks, C)["position"], 2);
    }
    fx.clock.advance(Duration::from_secs(10));
    let c = enqueue(&locks, C);
    assert_eq!((&c["position"], &c["can_claim"]), (&json!(1), &json!(true)));
    acquire(&locks, "build", C).unwrap();
}

#[test]
fn a_settling_head_that_polls_keeps_its_place() {
    let fx = Fx::new();
    let locks = fx.open();
    let lease_a = acquire(&locks, "build", A).unwrap()["lease_id"].clone();
    call(
        &locks,
        json!({"op":"enqueue","name":"build","run_id":B,"settle_secs":600}),
    )
    .unwrap();
    enqueue(&locks, C);
    op(&locks, "release", "build", A, &lease_a).unwrap();
    for _ in 0..19 {
        fx.clock.advance(Duration::from_secs(30));
        assert_eq!(enqueue(&locks, B)["can_claim"], false);
        assert_eq!(enqueue(&locks, C)["position"], 2);
    }
    fx.clock.advance(Duration::from_secs(30));
    assert_eq!(enqueue(&locks, B)["can_claim"], true);
    acquire(&locks, "build", B).unwrap();
}

#[test]
fn a_full_lock_table_does_not_cost_the_head_its_place() {
    let fx = Fx::new();
    let locks = fx.open();
    let lease_a = acquire(&locks, "build", A).unwrap()["lease_id"].clone();
    enqueue(&locks, B);
    enqueue(&locks, C);
    let mut other = Value::Null;
    for i in 1..CAPACITY {
        other = acquire(&locks, &format!("lock-{i}"), D).unwrap()["lease_id"].clone();
    }
    op(&locks, "release", "build", A, &lease_a).unwrap();
    acquire(&locks, "one-more", D).unwrap();

    refused(acquire(&locks, "build", B), Code::Busy, "flow_locks_full");
    let b = enqueue(&locks, B);
    assert_eq!((&b["position"], &b["can_claim"]), (&json!(1), &json!(true)));
    assert_eq!(enqueue(&locks, C)["position"], 2);
    // A lock of another run is released: B, not C, takes the free slot.
    op(
        &locks,
        "release",
        &format!("lock-{}", CAPACITY - 1),
        D,
        &other,
    )
    .unwrap();
    acquire(&locks, "build", B).unwrap();
}

/// `enqueue` as the CLI sends it, `ago` seconds after the run began to wait.
fn enqueue_since(fx: &Fx, locks: &FlowLocks, run: &str, ago: u64) -> Value {
    let since = fx.clock.now() - Duration::from_secs(ago);
    let ms = since
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    call(
        locks,
        json!({"op":"enqueue","name":"build","run_id":run,"queued_at_ms":ms}),
    )
    .unwrap()
}

fn queue(locks: &FlowLocks) -> Vec<String> {
    let queues = locks.list().unwrap()["queues"].clone();
    let waiters = queues[0]["waiters"].as_array().cloned();
    waiters
        .unwrap_or_default()
        .iter()
        .map(|w| w["run_id"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn waiters_are_ordered_by_when_they_began_to_wait() {
    let fx = Fx::new();
    let locks = fx.open();
    let lease_a = acquire(&locks, "build", A).unwrap()["lease_id"].clone();
    // C was launched first, but its runner was slower to start.
    assert_eq!(enqueue_since(&fx, &locks, D, 3)["position"], 1);
    let c = enqueue_since(&fx, &locks, C, 5);
    assert_eq!(c["position"], 1);
    assert_eq!(
        serde_rfc3339::parse(c["enqueued_at"].as_str().unwrap()).unwrap(),
        fx.clock.now() - Duration::from_secs(5)
    );
    // The same time: first come, first served. No time: it began just now.
    assert_eq!(enqueue_since(&fx, &locks, B, 3)["position"], 3);
    assert_eq!(enqueue(&locks, "r-eeeeeeeeee")["position"], 4);
    assert_eq!(queue(&locks), [C, D, B, "r-eeeeeeeeee"]);

    // A poll with the same time keeps the place, also when it is late.
    fx.clock.advance(Duration::from_secs(30));
    assert_eq!(enqueue_since(&fx, &locks, C, 35)["position"], 1);
    // A run that was stopped and resumed waits again from the end.
    assert_eq!(enqueue_since(&fx, &locks, C, 0)["position"], 4);
    assert_eq!(queue(&locks), [D, B, "r-eeeeeeeeee", C]);

    // A run that comes before a promoted head takes its turn.
    op(&locks, "release", "build", A, &lease_a).unwrap();
    assert_eq!(enqueue_since(&fx, &locks, D, 33)["can_claim"], true);
    assert_eq!(enqueue_since(&fx, &locks, A, 60)["can_claim"], true);
    let d = enqueue_since(&fx, &locks, D, 33);
    assert_eq!((&d["position"], &d["promoted"]), (&json!(2), &json!(false)));
    refused(acquire(&locks, "build", D), Code::Busy, "flow_lock_queued");
    acquire(&locks, "build", A).unwrap();
}

#[test]
fn waiters_keep_their_order_and_settle_time_across_a_daemon_restart() {
    let fx = Fx::new();
    let locks = fx.open();
    let lease_a = acquire(&locks, "build", A).unwrap()["lease_id"].clone();
    enqueue_since(&fx, &locks, B, 20);
    enqueue_since(&fx, &locks, C, 10);
    op(&locks, "release", "build", A, &lease_a).unwrap();
    drop(locks);

    // The daemon is back 30 s later, and C happens to poll first.
    fx.clock.advance(Duration::from_secs(30));
    let locks = fx.open();
    fx.clock.advance(Duration::from_secs(60));
    let c = enqueue_since(&fx, &locks, C, 100);
    assert_eq!(
        (&c["position"], &c["can_claim"]),
        (&json!(1), &json!(false))
    );
    refused(
        acquire(&locks, "build", C),
        Code::Busy,
        "flow_lock_settling",
    );
    fx.clock.advance(Duration::from_secs(5));
    let b = enqueue_since(&fx, &locks, B, 115);
    assert_eq!(
        (&b["position"], &b["can_claim"]),
        (&json!(1), &json!(false))
    );
    fx.clock.advance(Duration::from_secs(5));
    assert_eq!(enqueue_since(&fx, &locks, C, 110)["position"], 2);
    assert_eq!(enqueue_since(&fx, &locks, B, 120)["can_claim"], true);
    let lease_b = acquire(&locks, "build", B).unwrap()["lease_id"].clone();
    // Only the first promotions after the start are held back.
    op(&locks, "release", "build", B, &lease_b).unwrap();
    assert_eq!(enqueue_since(&fx, &locks, C, 110)["can_claim"], true);
    drop(locks);

    // When the lock was released is not known any more: it settles from the
    // start of the daemon.
    let locks = fx.open();
    let settle = json!({"op":"enqueue","name":"build","run_id":B,"settle_secs":60});
    assert_eq!(call(&locks, settle.clone()).unwrap()["ready_in_ms"], 60_000);
    fx.clock.advance(Duration::from_secs(59));
    assert_eq!(call(&locks, settle.clone()).unwrap()["ready_in_ms"], 1000);
    fx.clock.advance(Duration::from_secs(1));
    assert_eq!(call(&locks, settle).unwrap()["can_claim"], true);
}

#[test]
fn a_daemon_that_never_granted_a_lock_has_no_waiters_to_wait_for() {
    let fx = Fx::new();
    let locks = fx.open();
    assert_eq!(enqueue(&locks, B)["can_claim"], true);
}

#[test]
fn a_lease_that_ran_out_names_its_run_to_the_waiters() {
    let fx = Fx::new();
    let locks = fx.open();
    let lease_a = acquire(&locks, "build", A).unwrap()["lease_id"].clone();
    assert_eq!(enqueue(&locks, B)["lapsed_run"], Value::Null);
    op(&locks, "release", "build", A, &lease_a).unwrap();
    assert_eq!(enqueue(&locks, B)["lapsed_run"], Value::Null, "released");
    acquire(&locks, "build", B).unwrap();
    // B's runner dies: nobody renews its lease.
    for _ in 0..4 {
        fx.clock.advance(Duration::from_secs(30));
        enqueue(&locks, C);
    }
    let c = enqueue(&locks, C);
    assert_eq!(
        (&c["can_claim"], &c["lapsed_run"]),
        (&json!(true), &json!(B))
    );
    // C looks at B's step and does not claim yet. Its polls keep its turn.
    enqueue(&locks, D);
    for _ in 0..6 {
        fx.clock.advance(Duration::from_secs(10));
        let c = enqueue(&locks, C);
        assert_eq!(
            (&c["can_claim"], &c["lapsed_run"]),
            (&json!(true), &json!(B))
        );
        assert_eq!(enqueue(&locks, D)["position"], 2);
    }
    let lease_c = acquire(&locks, "build", C).unwrap()["lease_id"].clone();
    op(&locks, "release", "build", C, &lease_c).unwrap();
    assert_eq!(
        enqueue(&locks, D)["lapsed_run"],
        Value::Null,
        "C released it"
    );
    drop(locks);

    // A hold that ends while the daemon is down is a lease that ran out, too.
    let locks = fx.open();
    let lease = acquire(&locks, "build", A).unwrap()["lease_id"].clone();
    op(&locks, "suspend", "build", A, &lease).unwrap();
    drop(locks);
    fx.clock.advance(Duration::from_secs(DEFAULT_HOLD_S.into()));
    let locks = fx.open();
    assert_eq!(enqueue(&locks, B)["lapsed_run"], A);
}

#[test]
fn only_enqueue_takes_a_queue_time() {
    let fx = Fx::new();
    let locks = fx.open();
    for op in ["acquire", "dequeue"] {
        let params = json!({"op":op,"name":"x","run_id":A,"queued_at_ms":1});
        refused(call(&locks, params), Code::InvalidInput, "flow_lock_params");
    }
}
