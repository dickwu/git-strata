//! Helpers of the snapshot tests (daemon.md, "Snapshots").

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{Sender, channel};
use std::thread::Scope;
use std::time::{Instant, SystemTime};

use serde_json::{Value, json};
use strata_daemon::handlers::{self, Server, Trackers};
use strata_daemon::rpc::{Method, Params, Request};
use strata_daemon::startup::{self, Daemon};
use strata_session::{SessionSeam, SnapshotAsk, SnapshotTrackers};

use super::*;

/// One request, straight to its handler.
pub fn call(server: &Server<'_, '_>, name: &str, params: Value) -> Value {
    let method = Method::from_name(name).unwrap();
    let params = Params::parse(method, params).unwrap();
    let id = json!(1);
    server.handle(Request { id, method, params }).0
}

/// One request over the daemon's socket, which must succeed.
pub fn over_socket(socket: &Path, method: &str, params: Value) -> Value {
    let mut s = UnixStream::connect(socket).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let request = json!({ "id": 7, "method": method, "params": params });
    writeln!(s, "{request}").unwrap();
    let mut out = String::new();
    BufReader::new(s).read_line(&mut out).unwrap();
    ok(serde_json::from_str(&out).unwrap())
}

pub fn ok(reply: Value) -> Value {
    assert_eq!(reply["ok"], true, "{reply:#}");
    reply["data"].clone()
}

/// Serve `d` on its socket while `f` runs.
pub fn serving<T>(d: &Daemon<'_>, f: impl FnOnce() -> T) -> T {
    let listener = startup::bind(&d.core.opts.socket).unwrap();
    let external = AtomicBool::new(false);
    std::thread::scope(|s| {
        let served = s.spawn(|| handlers::serve(d, &listener, &external));
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        d.request_stop();
        served.join().unwrap().unwrap();
        done.unwrap_or_else(|p| std::panic::resume_unwind(p))
    })
}

/// `code` and `detail.reason` of a refusal.
pub fn refused(reply: &Value) -> (&str, &str) {
    assert_eq!(reply["ok"], false, "{reply:#}");
    let e = &reply["error"];
    let reason = e["detail"]["reason"].as_str().unwrap_or_default();
    (e["code"].as_str().unwrap(), reason)
}

pub fn with_server(core: &Core, f: impl FnOnce(&Daemon<'_>, &Trackers<'_>, &Server<'_, '_>)) {
    let d = Daemon::start(core).unwrap();
    let trackers = Trackers::new(core);
    f(&d, &trackers, &Server::new(&d, &trackers));
    trackers.clear();
}

fn new(server: &Server<'_, '_>, ask: Value) -> SessionId {
    let made = ok(call(server, "new", ask));
    serde_json::from_value(made["session"]["manifest"]["id"].clone()).unwrap()
}

/// A session that tracks `tool`; every other repo is an untracked sibling.
pub fn session(server: &Server<'_, '_>) -> SessionId {
    new(server, json!({ "ticket": null, "repos": ["tool"] }))
}

/// A session of `tool` alone, at the local commit `base`.
pub fn session_at(server: &Server<'_, '_>, base: &str) -> SessionId {
    let ask = json!({ "ticket": null, "repos": ["tool"], "only": true, "base": { "tool": base } });
    new(server, ask)
}

/// The `snapshot` of a new, ordinary snapshot of `id`.
pub fn create(server: &Server<'_, '_>, id: &SessionId) -> Value {
    ok(call(server, "snapshot_create", json!({ "session": id })))["snapshot"].clone()
}

/// The parameters that name `snap`.
pub fn one(snap: &Value) -> Value {
    json!({ "snapshot": snap["id"] })
}

/// Take a snapshot that has expired by the time this returns. Its id.
pub fn expired(core: &Core, d: &Daemon<'_>, session: SessionId) -> Value {
    let ask = SnapshotAsk {
        session,
        strict: false,
        note: None,
        keep: Duration::from_millis(1),
    };
    let _catalog = core.admit();
    let taken = d.sessions.take_snapshot(&ask, SnapshotTrackers::new());
    std::thread::sleep(Duration::from_millis(2));
    json!(taken.unwrap().request.id)
}

pub fn list(server: &Server<'_, '_>, params: Value) -> Vec<Value> {
    let found = ok(call(server, "snapshot_list", params));
    found["snapshots"].as_array().unwrap().clone()
}

/// `<ref> <commit>` of every snapshot ref in one main checkout.
pub fn snapshot_refs(fx: &Dfx, repo: &str) -> Vec<String> {
    let args = [
        "for-each-ref",
        "--format=%(refname) %(objectname)",
        "refs/strata/snapshots/",
    ];
    let out = fx.sb.git(&fx.main(repo), &args);
    out.lines().map(str::to_owned).collect()
}

/// Write the file that every repo of the fixture has.
pub fn write(core: &Core, id: &SessionId, repo: &str, text: &str) {
    fs::write(ws(core, id, repo).join("src/index.ts"), text).unwrap();
}

/// What a sweep answers when nothing was due.
pub fn quiet() -> Value {
    json!({ "released": [], "skipped": [], "failed": [] })
}

/// A clock at which every snapshot of the default lifetime has expired.
pub fn after_expiry() -> SystemTime {
    SystemTime::now() + strata_daemon::SNAPSHOT_KEEP + Duration::from_secs(1)
}

/// Longer than anything a test waits for takes on a busy machine.
pub const LONG: Duration = Duration::from_secs(60);

pub fn until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + LONG;
    while !done() {
        assert!(Instant::now() < end, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Something else holds what `take` takes, from now until what this returns is
/// dropped. `take` runs what it is given while it has it.
pub fn holding<'s>(
    s: &'s Scope<'s, '_>,
    take: impl FnOnce(&dyn Fn() -> strata_daemon::Result<()>) -> strata_daemon::Result<()> + Send + 's,
) -> Sender<()> {
    let (held, is_held) = channel();
    let (done, is_done) = channel::<()>();
    s.spawn(move || {
        let hold = || {
            held.send(()).unwrap();
            let _ = is_done.recv();
            Ok(())
        };
        take(&hold).unwrap();
    });
    is_held.recv().unwrap();
    done
}

/// Whatever happens to the test, a request waiting at a seam goes on.
pub struct Unpause<'d, 'c>(pub &'d Daemon<'c>);

impl Drop for Unpause<'_, '_> {
    fn drop(&mut self) {
        self.0.sessions.arm(SessionSeam::PauseAt {
            phase: "none".into(),
        });
        self.0.sessions.release();
    }
}
