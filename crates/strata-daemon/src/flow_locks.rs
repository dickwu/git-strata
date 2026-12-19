//! Named flow locks (feature `flow.lock`): the lease table that flow runners
//! share through `flow_lock` and `flow_locks`.
//!
//! An `active` lease expires on the monotonic clock. `Instant` stops while
//! the machine sleeps, and so does the runner, so sleep does not count as a
//! missed heartbeat. A `suspended` lease has no heartbeat and expires on the
//! wall clock. Expired leases are dropped on the next call.
//!
//! The table lives in `<config dir>/flow-locks.json`. It is rewritten
//! atomically by `acquire`, `suspend` and `release`, and by a `renew` that
//! changes `ttl_s`. A plain renew stays in memory. On start an `active` lease
//! gets a full `ttl_s` from now, and a `suspended` lease keeps its wall-clock
//! expiry. A file that cannot be read or parsed is never overwritten: every
//! call refuses with `Corrupt flow_locks_unavailable` and reads the file
//! again, so repairing or removing it takes effect without a restart.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use strata_apfs::{IoSide, classify_io_error};
use strata_types::{Code, RunId, StrataError, serde_rfc3339};

use crate::Result;
use crate::rpc::FlowLockParams;
use crate::startup::Options;

pub(crate) const FILE_NAME: &str = "flow-locks.json";
/// The lease of an active lock, in seconds (the same values as the drain lease).
pub(crate) const DEFAULT_TTL_S: u32 = 120;
pub(crate) const MAX_TTL_S: u32 = 600;
/// How long a suspended lock is kept, in seconds (`lock_hold_secs`).
pub(crate) const DEFAULT_HOLD_S: u32 = 4 * 3600;
pub(crate) const MAX_HOLD_S: u32 = 24 * 3600;
/// At most this many locks are held at once.
pub(crate) const CAPACITY: usize = 64;
/// A larger file is treated as unreadable.
const MAX_FILE_BYTES: u64 = 1 << 20;
const VERSION: u32 = 1;

/// The two clocks of a lease.
pub(crate) trait Clock: Send + Sync {
    /// Stops while the machine sleeps (`Instant`, `CLOCK_UPTIME_RAW`).
    fn mono(&self) -> Instant;
    fn wall(&self) -> SystemTime;
}

struct RealClock;

impl Clock for RealClock {
    fn mono(&self) -> Instant {
        Instant::now()
    }
    fn wall(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// Test clock. Neither clock moves on its own: `advance` is time the machine
/// is awake (both move), `sleep` is time it sleeps (only the wall moves).
#[cfg(feature = "test-seams")]
#[derive(Clone)]
pub struct FlowLockClock(Arc<Mutex<FakeTime>>);

#[cfg(feature = "test-seams")]
struct FakeTime {
    base: Instant,
    awake: Duration,
    wall: SystemTime,
}

#[cfg(feature = "test-seams")]
impl FlowLockClock {
    pub fn new(wall: SystemTime) -> Self {
        Self(Arc::new(Mutex::new(FakeTime {
            base: Instant::now(),
            awake: Duration::ZERO,
            wall,
        })))
    }

    fn time(&self) -> MutexGuard<'_, FakeTime> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn advance(&self, d: Duration) {
        let mut t = self.time();
        t.awake += d;
        t.wall += d;
    }

    pub fn sleep(&self, d: Duration) {
        self.time().wall += d;
    }

    pub fn now(&self) -> SystemTime {
        self.time().wall
    }
}

#[cfg(feature = "test-seams")]
impl Clock for FlowLockClock {
    fn mono(&self) -> Instant {
        let t = self.time();
        t.base + t.awake
    }
    fn wall(&self) -> SystemTime {
        self.time().wall
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Active,
    Suspended,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Holder {
    pid: Option<u32>,
}

/// One lock as written to the file and reported by `flow_locks`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    name: String,
    run_id: RunId,
    lease_id: String,
    flow: Option<String>,
    step: Option<String>,
    state: State,
    ttl_s: u32,
    #[serde(with = "serde_rfc3339")]
    acquired_at: SystemTime,
    #[serde(with = "serde_rfc3339")]
    expires_at: SystemTime,
    holder: Holder,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileBody {
    v: u32,
    locks: Vec<Record>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expiry {
    Active(Instant),
    Suspended(SystemTime),
}

#[derive(Clone, Debug)]
struct Lease {
    name: String,
    run_id: RunId,
    lease_id: String,
    flow: Option<String>,
    step: Option<String>,
    pid: Option<u32>,
    ttl_s: u32,
    acquired_at: SystemTime,
    expiry: Expiry,
}

impl Lease {
    fn expired(&self, mono: Instant, wall: SystemTime) -> bool {
        match self.expiry {
            Expiry::Active(deadline) => mono >= deadline,
            Expiry::Suspended(at) => wall >= at,
        }
    }

    fn state(&self) -> State {
        match self.expiry {
            Expiry::Active(_) => State::Active,
            Expiry::Suspended(_) => State::Suspended,
        }
    }

    /// For an active lease the wall time is an estimate: the deadline is
    /// monotonic.
    fn expires_at(&self, mono: Instant, wall: SystemTime) -> SystemTime {
        match self.expiry {
            Expiry::Active(deadline) => wall + deadline.saturating_duration_since(mono),
            Expiry::Suspended(at) => at,
        }
    }

    fn held_ms(&self, wall: SystemTime) -> u64 {
        wall.duration_since(self.acquired_at)
            .map_or(0, |d| d.as_millis() as u64)
    }

    fn record(&self, mono: Instant, wall: SystemTime) -> Record {
        Record {
            name: self.name.clone(),
            run_id: self.run_id.clone(),
            lease_id: self.lease_id.clone(),
            flow: self.flow.clone(),
            step: self.step.clone(),
            state: self.state(),
            ttl_s: self.ttl_s,
            acquired_at: self.acquired_at,
            expires_at: self.expires_at(mono, wall),
            holder: Holder { pid: self.pid },
        }
    }

    fn view(&self, mono: Instant, wall: SystemTime) -> Value {
        let mut v = serde_json::to_value(self.record(mono, wall)).unwrap_or(Value::Null);
        v["held_ms"] = json!(self.held_ms(wall));
        v
    }
}

#[derive(Default)]
struct Table {
    leases: BTreeMap<String, Lease>,
    /// Why the file could not be read; nothing is granted or written meanwhile.
    unavailable: Option<String>,
}

impl Table {
    fn prune(&mut self, mono: Instant, wall: SystemTime) {
        self.leases.retain(|_, l| !l.expired(mono, wall));
    }
}

/// `Core.flow_locks`.
pub(crate) struct FlowLocks {
    path: PathBuf,
    clock: Arc<dyn Clock>,
    table: Mutex<Table>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Acquire,
    Renew,
    Suspend,
    Release,
}

/// `FlowLockParams` after validation.
struct Request {
    op: Op,
    name: String,
    run_id: RunId,
    lease_id: Option<String>,
    ttl_s: Option<u32>,
    flow: Option<String>,
    step: Option<String>,
    pid: Option<u32>,
}

impl FlowLocks {
    pub(crate) fn open(opts: &Options) -> Self {
        let clock: Arc<dyn Clock> = Arc::new(RealClock);
        #[cfg(feature = "test-seams")]
        let clock: Arc<dyn Clock> = match &opts.flow_lock_clock {
            Some(fake) => Arc::new(fake.clone()),
            None => clock,
        };
        Self::with_clock(&opts.config_dir, clock)
    }

    pub(crate) fn with_clock(dir: &Path, clock: Arc<dyn Clock>) -> Self {
        let locks = Self {
            path: dir.join(FILE_NAME),
            clock,
            table: Mutex::default(),
        };
        locks.load(&mut locks.lock());
        locks
    }

    fn lock(&self) -> MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn now(&self) -> (Instant, SystemTime) {
        (self.clock.mono(), self.clock.wall())
    }

    /// Replaces the table with the file's contents, or marks it unavailable.
    fn load(&self, table: &mut Table) {
        let (mono, wall) = self.now();
        match read_file(&self.path).and_then(|records| restore(records, mono, wall)) {
            Ok(leases) => {
                table.leases = leases;
                table.unavailable = None;
            }
            Err(why) => {
                if table.unavailable.as_deref() != Some(why.as_str()) {
                    eprintln!(
                        "git-stratad: {} is unavailable ({why}); flow locks are refused until it is repaired or removed",
                        self.path.display()
                    );
                }
                table.leases.clear();
                table.unavailable = Some(why);
            }
        }
    }

    fn available(&self, table: &mut Table) -> Result<()> {
        if table.unavailable.is_some() {
            self.load(table);
        }
        match &table.unavailable {
            None => Ok(()),
            Some(why) => Err(StrataError::new(
                Code::Corrupt,
                format!(
                    "{} cannot be read ({why}); repair or remove it",
                    self.path.display()
                ),
            )
            .with_detail(json!({
                "reason": "flow_locks_unavailable",
                "path": self.path,
                "error": why,
            }))),
        }
    }

    /// `flow_locks`: every live lock, by name.
    pub(crate) fn list(&self) -> Result<Value> {
        let mut table = self.lock();
        self.available(&mut table)?;
        let (mono, wall) = self.now();
        table.prune(mono, wall);
        let locks: Vec<Value> = table.leases.values().map(|l| l.view(mono, wall)).collect();
        Ok(json!({ "locks": locks }))
    }

    /// `flow_lock`: one `acquire`, `renew`, `suspend` or `release`.
    pub(crate) fn command(&self, p: &FlowLockParams) -> Result<Value> {
        let req = validate(p)?;
        let mut table = self.lock();
        self.available(&mut table)?;
        let (mono, wall) = self.now();
        table.prune(mono, wall);
        let before = table.leases.clone();
        let (reply, persist) = match req.op {
            Op::Acquire => acquire(&mut table, req, mono, wall)?,
            Op::Renew => renew(&mut table, req, mono, wall)?,
            Op::Suspend => suspend(&mut table, req, mono, wall)?,
            Op::Release => release(&mut table, req)?,
        };
        if persist && let Err(e) = self.persist(&table, mono, wall) {
            // Not durable, so not granted: the table is as it was.
            table.leases = before;
            return Err(e);
        }
        Ok(reply)
    }

    /// tmp (0600) → fsync → rename → fsync of the directory.
    fn persist(&self, table: &Table, mono: Instant, wall: SystemTime) -> Result<()> {
        let body = FileBody {
            v: VERSION,
            locks: table
                .leases
                .values()
                .map(|l| l.record(mono, wall))
                .collect(),
        };
        let mut bytes = serde_json::to_vec_pretty(&body)
            .map_err(|e| StrataError::new(Code::Unknown, e.to_string()))?;
        bytes.push(b'\n');
        let dir = self.path.parent().unwrap_or(Path::new("."));
        let tmp = dir.join(format!(".{FILE_NAME}.{}.tmp", std::process::id()));
        let io = |e: std::io::Error, p: &Path| classify_io_error(&e, IoSide::Write, p);
        let written = (|| {
            let mut f = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
                .open(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_all()
        })();
        if let Err(e) = written {
            let _ = fs::remove_file(&tmp);
            return Err(io(e, &tmp));
        }
        if let Err(e) = fs::rename(&tmp, &self.path) {
            let _ = fs::remove_file(&tmp);
            return Err(io(e, &self.path));
        }
        if let Ok(d) = File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    }
}

fn acquire(
    table: &mut Table,
    req: Request,
    mono: Instant,
    wall: SystemTime,
) -> Result<(Value, bool)> {
    let ttl_s = req.ttl_s.unwrap_or(DEFAULT_TTL_S);
    let deadline = Expiry::Active(mono + Duration::from_secs(ttl_s.into()));
    if let Some(lease) = table.leases.get_mut(&req.name) {
        if lease.run_id != req.run_id {
            return Err(held(lease, mono, wall));
        }
        // The same run takes its lock back, suspended or not: same lease.
        lease.flow = req.flow;
        lease.step = req.step;
        lease.pid = req.pid;
        lease.ttl_s = ttl_s;
        lease.expiry = deadline;
        let mut v = lease.view(mono, wall);
        v["reacquired"] = json!(true);
        return Ok((v, true));
    }
    if table.leases.len() >= CAPACITY {
        return Err(StrataError::new(
            Code::Busy,
            format!("{CAPACITY} flow locks are already held"),
        )
        .with_detail(json!({
            "reason": "flow_locks_full",
            "capacity": CAPACITY,
            "retry_safe": true,
        })));
    }
    let lease = Lease {
        name: req.name.clone(),
        run_id: req.run_id,
        lease_id: crate::drain::random_id(),
        flow: req.flow,
        step: req.step,
        pid: req.pid,
        ttl_s,
        acquired_at: wall,
        expiry: deadline,
    };
    let mut v = lease.view(mono, wall);
    v["reacquired"] = json!(false);
    table.leases.insert(req.name, lease);
    Ok((v, true))
}

/// The lease this request names, if it still holds the lock and is in `want`.
fn owned<'t>(table: &'t mut Table, req: &Request, want: &[State]) -> Result<&'t mut Lease> {
    let Some(lease) = table.leases.get_mut(&req.name) else {
        return Err(lost(&req.name, None));
    };
    if lease.run_id != req.run_id || Some(&lease.lease_id) != req.lease_id.as_ref() {
        return Err(lost(&req.name, Some(lease.state())));
    }
    if !want.contains(&lease.state()) {
        return Err(lost(&req.name, Some(lease.state())));
    }
    Ok(lease)
}

fn renew(
    table: &mut Table,
    req: Request,
    mono: Instant,
    wall: SystemTime,
) -> Result<(Value, bool)> {
    // A heartbeat that races a suspend must not turn it back into a lease
    // that expires once the runner has exited: only acquire reactivates.
    let lease = owned(table, &req, &[State::Active])?;
    let ttl_s = req.ttl_s.unwrap_or(lease.ttl_s);
    // A changed ttl_s is written: the restart grace is the stored ttl_s.
    let persist = ttl_s != lease.ttl_s;
    lease.ttl_s = ttl_s;
    lease.expiry = Expiry::Active(mono + Duration::from_secs(ttl_s.into()));
    Ok((lease.view(mono, wall), persist))
}

fn suspend(
    table: &mut Table,
    req: Request,
    mono: Instant,
    wall: SystemTime,
) -> Result<(Value, bool)> {
    let lease = owned(table, &req, &[State::Active, State::Suspended])?;
    let hold = req.ttl_s.unwrap_or(DEFAULT_HOLD_S);
    lease.expiry = Expiry::Suspended(wall + Duration::from_secs(hold.into()));
    Ok((lease.view(mono, wall), true))
}

fn release(table: &mut Table, req: Request) -> Result<(Value, bool)> {
    if !table.leases.contains_key(&req.name) {
        return Ok((json!({ "name": req.name, "released": false }), false));
    }
    owned(table, &req, &[State::Active, State::Suspended])?;
    table.leases.remove(&req.name);
    Ok((json!({ "name": req.name, "released": true }), true))
}

fn held(lease: &Lease, mono: Instant, wall: SystemTime) -> StrataError {
    let expires_at = serde_rfc3339::format(&lease.expires_at(mono, wall)).ok();
    StrataError::new(
        Code::Busy,
        format!("flow lock {} is held by run {}", lease.name, lease.run_id),
    )
    .with_detail(json!({
        "reason": "flow_lock_held",
        "name": lease.name,
        "holder_run": lease.run_id,
        "holder_flow": lease.flow,
        "holder_step": lease.step,
        "state": lease.state(),
        "held_ms": lease.held_ms(wall),
        "expires_at": expires_at,
        "retry_safe": true,
    }))
}

fn lost(name: &str, state: Option<State>) -> StrataError {
    StrataError::new(
        Code::Busy,
        format!("this run no longer holds the flow lock {name}"),
    )
    .with_detail(json!({ "reason": "flow_lock_lost", "name": name, "state": state }))
}

fn invalid(reason: &str, message: impl Into<String>) -> StrataError {
    StrataError::new(Code::InvalidInput, message).with_detail(json!({ "reason": reason }))
}

/// `^[a-z0-9][a-z0-9<extra>]{0,max-1}$`.
fn slug(s: &str, max: usize, extra: &[u8]) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= max
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || extra.contains(c))
}

/// A lock name: `[a-z0-9][a-z0-9._-]{0,63}`.
fn valid_name(s: &str) -> bool {
    slug(s, 64, b"._-")
}

/// A flow or step name: `[a-z0-9][a-z0-9_-]{0,47}`.
fn valid_label(s: &str) -> bool {
    slug(s, 48, b"_-")
}

fn valid_lease_id(s: &str) -> bool {
    s.len() == 32
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn valid_pid(pid: u32) -> bool {
    pid != 0 && i32::try_from(pid).is_ok()
}

fn validate(p: &FlowLockParams) -> Result<Request> {
    let op = match p.op.as_str() {
        "acquire" => Op::Acquire,
        "renew" => Op::Renew,
        "suspend" => Op::Suspend,
        "release" => Op::Release,
        _ => {
            return Err(invalid(
                "flow_lock_op",
                "op must be acquire, renew, suspend or release",
            ));
        }
    };
    if !valid_name(&p.name) {
        return Err(invalid(
            "flow_lock_name",
            "a lock name must match [a-z0-9][a-z0-9._-]{0,63}",
        ));
    }
    let run_id =
        RunId::try_from(p.run_id.clone()).map_err(|e| invalid("flow_lock_run_id", e.message))?;
    let unexpected = |field: &str| {
        StrataError::new(
            Code::InvalidInput,
            format!("{} does not take {field}", p.op),
        )
        .with_detail(json!({ "reason": "flow_lock_params", "field": field }))
    };
    let given = [
        ("lease_id", p.lease_id.is_some()),
        ("ttl_s", p.ttl_s.is_some()),
        ("flow", p.flow.is_some()),
        ("step", p.step.is_some()),
        ("pid", p.pid.is_some()),
    ];
    let allowed: &[&str] = match op {
        Op::Acquire => &["ttl_s", "flow", "step", "pid"],
        Op::Renew | Op::Suspend => &["lease_id", "ttl_s"],
        Op::Release => &["lease_id"],
    };
    if let Some((field, _)) = given
        .iter()
        .find(|(field, set)| *set && !allowed.contains(field))
    {
        return Err(unexpected(field));
    }
    if op != Op::Acquire {
        match &p.lease_id {
            None => {
                return Err(invalid(
                    "flow_lock_lease_id",
                    format!("{} needs the lease_id acquire returned", p.op),
                ));
            }
            Some(id) if !valid_lease_id(id) => {
                return Err(invalid(
                    "flow_lock_lease_id",
                    "a lease_id is 32 lowercase hex digits",
                ));
            }
            Some(_) => {}
        }
    }
    let max = if op == Op::Suspend {
        MAX_HOLD_S
    } else {
        MAX_TTL_S
    };
    if let Some(ttl) = p.ttl_s
        && !(1..=max).contains(&ttl)
    {
        return Err(StrataError::new(
            Code::InvalidInput,
            format!("ttl_s for {} must be 1 to {max}", p.op),
        )
        .with_detail(json!({ "reason": "flow_lock_ttl", "max": max })));
    }
    if p.flow.as_deref().is_some_and(|f| !valid_label(f)) {
        return Err(invalid(
            "flow_lock_flow",
            "a flow name must match [a-z0-9][a-z0-9_-]{0,47}",
        ));
    }
    if p.step.as_deref().is_some_and(|s| !valid_label(s)) {
        return Err(invalid(
            "flow_lock_step",
            "a step name must match [a-z0-9][a-z0-9_-]{0,47}",
        ));
    }
    if p.pid.is_some_and(|pid| !valid_pid(pid)) {
        return Err(invalid("flow_lock_pid", "pid must be a process id"));
    }
    Ok(Request {
        op,
        name: p.name.clone(),
        run_id,
        lease_id: p.lease_id.clone(),
        ttl_s: p.ttl_s,
        flow: p.flow.clone(),
        step: p.step.clone(),
        pid: p.pid,
    })
}

/// The file's records, or why it cannot be used. A missing file is empty.
fn read_file(path: &Path) -> std::result::Result<Vec<Record>, String> {
    let f = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(path)
    {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.to_string()),
        Ok(f) => f,
    };
    let meta = f.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("not a regular file".into());
    }
    let mut bytes = Vec::new();
    f.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(format!("larger than {MAX_FILE_BYTES} bytes"));
    }
    let body: FileBody = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if body.v != VERSION {
        return Err(format!("unknown version {}", body.v));
    }
    Ok(body.locks)
}

/// The leases of a restarted daemon. Every record must be valid: a lock
/// skipped here could be granted to another run.
fn restore(
    records: Vec<Record>,
    mono: Instant,
    wall: SystemTime,
) -> std::result::Result<BTreeMap<String, Lease>, String> {
    if records.len() > CAPACITY {
        return Err(format!("more than {CAPACITY} locks"));
    }
    let mut leases = BTreeMap::new();
    for r in records {
        let valid = valid_name(&r.name)
            && valid_lease_id(&r.lease_id)
            && (1..=MAX_TTL_S).contains(&r.ttl_s)
            && r.flow.as_deref().is_none_or(valid_label)
            && r.step.as_deref().is_none_or(valid_label)
            && r.holder.pid.is_none_or(valid_pid);
        if !valid {
            return Err(format!("invalid entry for lock {:?}", r.name));
        }
        let expiry = match r.state {
            // A full lease from now, so a live runner can renew it.
            State::Active => Expiry::Active(mono + Duration::from_secs(r.ttl_s.into())),
            // Its wall-clock expiry, but never longer than a full hold from now.
            State::Suspended => Expiry::Suspended(
                r.expires_at
                    .min(wall + Duration::from_secs(MAX_HOLD_S.into())),
            ),
        };
        let lease = Lease {
            name: r.name.clone(),
            run_id: r.run_id,
            lease_id: r.lease_id,
            flow: r.flow,
            step: r.step,
            pid: r.holder.pid,
            ttl_s: r.ttl_s,
            acquired_at: r.acquired_at,
            expiry,
        };
        if leases.insert(r.name.clone(), lease).is_some() {
            return Err(format!("lock {:?} appears twice", r.name));
        }
    }
    let mut table = Table {
        leases,
        unavailable: None,
    };
    table.prune(mono, wall);
    Ok(table.leases)
}

#[cfg(test)]
#[path = "../tests/unit/flow_locks.rs"]
mod tests;
