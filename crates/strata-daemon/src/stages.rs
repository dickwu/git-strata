//! `daemon_status.stages` (feature `daemon_status.stages`): where requests
//! and the observed background passes spent their time, by [`Stage`].
//!
//! [`StageLog::begin`] installs fresh counters for one operation, beside its
//! activity tag (`crate::activity::enter_request`); when the operation ends
//! they are added to the totals since the daemon started, and one that took
//! [`SLOW`] or longer is kept as well. The last [`RING`] slow operations are
//! kept; a snapshot lists those younger than [`WINDOW`], slowest first.
//!
//! Everything here is in memory and of fixed size. The mutex is a leaf: held
//! only to add one operation or to copy, never across other work.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Map, Value, json};
use strata_types::stage::{self, Stage, StageScope, StageTime, StageTimes, Watch};
use strata_types::{ReleaseGroup, RepoName, SessionId};

use crate::handlers::{repo_of, session_of};
use crate::locks;
use crate::rpc::Params;

/// Slow operations kept.
pub const RING: usize = 50;
/// How far back a snapshot reaches.
pub const WINDOW: Duration = Duration::from_secs(600);
/// An operation at least this long is kept, not only counted.
pub const SLOW: Duration = Duration::from_millis(100);

/// What an operation was about.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Subject {
    pub session: Option<SessionId>,
    pub repo: Option<RepoName>,
}

impl Subject {
    /// What a request says it is about. [`session_of`] and [`repo_of`] serve
    /// the in-flight rows, so some reads are missing there.
    pub(crate) fn of(p: &Params) -> Subject {
        let (session, repo) = match p {
            Params::Publish(p) => return Subject::of_group(&p.group),
            Params::PublishPlan(p) => return Subject::of_group(&p.group),
            Params::PublishPrepare(p) => return Subject::of_group(&p.group),
            Params::Grep(p) => (p.session.clone(), None),
            // It compares two sessions.
            Params::Diff(p) => (None, Some(p.repo.clone())),
            Params::Files(p) => (Some(p.session.clone()), Some(p.repo.clone())),
            Params::DepsList(p) => (None, p.repo.clone()),
            p => (session_of(p), repo_of(p)),
        };
        Subject { session, repo }
    }

    /// A publish names its sessions in the batches of its group, which may be
    /// of several.
    fn of_group(group: &ReleaseGroup) -> Subject {
        fn same<'a, T: PartialEq>(mut all: impl Iterator<Item = &'a T>) -> Option<&'a T> {
            let first = all.next()?;
            all.all(|v| v == first).then_some(first)
        }
        Subject {
            session: same(group.batches.iter().map(|b| &b.session)).cloned(),
            repo: same(group.batches.iter().map(|b| &b.repo)).cloned(),
        }
    }

    pub(crate) fn or(self, other: Subject) -> Subject {
        Subject {
            session: self.session.or(other.session),
            repo: self.repo.or(other.repo),
        }
    }
}

struct Slow {
    /// For the window (the wall clock may move).
    seen: Instant,
    at: SystemTime,
    method: String,
    background: bool,
    subject: Subject,
    took: Duration,
    stages: [StageTime; Stage::ALL.len()],
}

#[derive(Default)]
struct Log {
    operations: u64,
    totals: [StageTime; Stage::ALL.len()],
    slow: VecDeque<Slow>,
    /// When the youngest operation the ring pushed out was seen.
    evicted: Option<Instant>,
}

/// The stage times since the daemon started.
#[derive(Default)]
pub struct StageLog {
    log: Mutex<Log>,
}

/// One operation being timed; it ends when this is dropped, also during
/// unwinding.
pub(crate) struct Operation<'l> {
    log: &'l StageLog,
    method: String,
    /// What the request named; `None` for a background pass.
    named: Option<Subject>,
    times: Arc<StageTimes>,
    from: Instant,
    _installed: StageScope,
}

impl StageLog {
    fn lock(&self) -> MutexGuard<'_, Log> {
        self.log.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Time `method` on this thread and the helpers that inherit its
    /// counters. `named` is what the request says it is about; what it finds
    /// out on the way is asked for when it ends. `None` marks a background
    /// pass. `watch` is told of each stage as it runs.
    pub(crate) fn begin(
        &self,
        method: &str,
        named: Option<Subject>,
        watch: Option<Arc<dyn Watch>>,
    ) -> Operation<'_> {
        let times = Arc::new(StageTimes::watched(watch));
        Operation {
            log: self,
            method: method.to_owned(),
            named,
            _installed: stage::enter(Some(times.clone())),
            times,
            from: Instant::now(),
        }
    }

    fn record(&self, op: Slow) {
        let mut log = self.lock();
        log.operations += 1;
        for (total, one) in log.totals.iter_mut().zip(&op.stages) {
            total.count += one.count;
            total.total += one.total;
            total.max = total.max.max(one.max);
        }
        if op.took < SLOW {
            return;
        }
        if log.slow.len() >= RING
            && let Some(old) = log.slow.pop_front()
        {
            log.evicted = Some(old.seen);
        }
        log.slow.push_back(op);
    }

    /// `{operations, totals, slow, slow_ms, window_s, truncated}`; daemon.md
    /// "Stage timing" describes each. `truncated` says the ring pushed out an
    /// operation that is still inside the window.
    pub fn json(&self) -> Value {
        self.json_at(Instant::now())
    }

    fn json_at(&self, now: Instant) -> Value {
        let mut log = self.lock();
        let young = |t: Instant| now.saturating_duration_since(t) < WINDOW;
        while log.slow.front().is_some_and(|o| !young(o.seen)) {
            log.slow.pop_front();
        }
        let mut slow: Vec<&Slow> = log.slow.iter().collect();
        slow.sort_by_key(|o| std::cmp::Reverse(o.took));
        json!({
            "operations": log.operations,
            "totals": stages_json(&log.totals, true),
            "slow": slow.into_iter().map(Slow::json).collect::<Vec<_>>(),
            "slow_ms": millis(SLOW),
            "window_s": WINDOW.as_secs(),
            "truncated": log.evicted.is_some_and(young),
        })
    }
}

impl Drop for Operation<'_> {
    fn drop(&mut self) {
        let named = self.named.take();
        self.log.record(Slow {
            seen: Instant::now(),
            at: SystemTime::now(),
            method: std::mem::take(&mut self.method),
            background: named.is_none(),
            subject: named
                .map(|named| locks::request_subject().or(named))
                .unwrap_or_default(),
            took: self.from.elapsed(),
            stages: Stage::ALL.map(|s| self.times.get(s)),
        });
    }
}

impl Slow {
    fn json(&self) -> Value {
        json!({
            "at": strata_types::serde_rfc3339::format(&self.at).ok(),
            "method": self.method,
            "origin": if self.background { "background" } else { "request" },
            "session": self.subject.session,
            "repo": self.subject.repo,
            "elapsed_ms": millis(self.took),
            "stages": stages_json(&self.stages, false),
        })
    }
}

/// Every stage by name; without `all`, only those that ran.
fn stages_json(times: &[StageTime], all: bool) -> Map<String, Value> {
    Stage::ALL
        .into_iter()
        .zip(times)
        .filter(|(_, t)| all || t.count > 0)
        .map(|(stage, t)| {
            let v =
                json!({ "count": t.count, "total_ms": millis(t.total), "max_ms": millis(t.max) });
            (stage.name().to_owned(), v)
        })
        .collect()
}

fn millis(d: Duration) -> u64 {
    d.as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::Method;

    fn op(seen: Instant, method: &str, took: Duration) -> Slow {
        let times = StageTimes::default();
        times.add(Stage::Scan, took);
        Slow {
            seen,
            at: SystemTime::now(),
            method: method.into(),
            background: false,
            subject: Subject::default(),
            took,
            stages: Stage::ALL.map(|s| times.get(s)),
        }
    }

    #[test]
    fn an_operation_is_counted_with_its_stages_and_its_subject() {
        let about = Subject {
            session: Some(SessionId::try_from("s-aaaaaaaa".to_owned()).unwrap()),
            repo: None,
        };
        let log = StageLog::default();
        {
            let _op = log.begin("sync", Some(about), None);
            drop(stage::start(Stage::GitOp));
            drop(stage::start(Stage::GitOp));
            std::thread::sleep(SLOW);
        }
        assert!(stage::current().is_none(), "the counters left with it");
        let v = log.json();
        assert_eq!(v["operations"], 1);
        let names: Vec<_> = v["totals"].as_object().unwrap().keys().cloned().collect();
        assert_eq!(names.len(), Stage::ALL.len(), "every stage: {names:?}");
        assert_eq!(v["totals"]["git_op"]["count"], 2);
        assert_eq!(v["totals"]["scan"]["count"], 0);
        let slow = &v["slow"][0];
        assert_eq!(
            (slow["method"].as_str(), slow["origin"].as_str()),
            (Some("sync"), Some("request"))
        );
        assert_eq!(slow["session"], "s-aaaaaaaa");
        assert_eq!(slow["repo"], Value::Null);
        assert!(slow["elapsed_ms"].as_u64().unwrap() >= 100, "{slow}");
        // An operation lists only the stages it ran.
        assert_eq!(slow["stages"].as_object().unwrap().len(), 1, "{slow}");
        assert_eq!(slow["stages"]["git_op"]["count"], 2);
    }

    #[test]
    fn a_request_is_about_the_session_and_repo_it_names() {
        let (a, b) = ("s-aaaaaaaa", "s-bbbbbbbb");
        let about = |method: &str, params: Value| {
            let method = Method::from_name(method).unwrap();
            let subject = Subject::of(&Params::parse(method, params).unwrap());
            let names = (subject.session, subject.repo);
            (
                names.0.map(|s| s.to_string()),
                names.1.map(|r| r.to_string()),
            )
        };
        let is = |session: Option<&str>, repo: Option<&str>| {
            (session.map(str::to_owned), repo.map(str::to_owned))
        };
        let grep = json!({ "pattern": "x", "session": a, "all": false, "ignore_case": false });
        assert_eq!(about("grep", grep), is(Some(a), None));
        let files = json!({ "session": a, "repo": "tool", "glob": "*" });
        assert_eq!(about("files", files), is(Some(a), Some("tool")));
        let diff = json!({ "a": a, "b": b, "repo": "tool" });
        assert_eq!(
            about("diff", diff),
            is(None, Some("tool")),
            "of two sessions"
        );
        assert_eq!(
            about("push", json!({ "repo": "tool" })),
            is(None, Some("tool"))
        );

        let batch = |session: &str, repo: &str| json!({ "session": session, "repo": repo, "checkpoint": 1, "paths": ["a.txt"] });
        let group = |batches: &[Value]| json!({ "group": { "id": 0, "batches": batches } });
        for method in ["publish", "publish_plan", "publish_prepare"] {
            let one = about(method, group(&[batch(a, "tool"), batch(a, "tool")]));
            assert_eq!(one, is(Some(a), Some("tool")), "{method}");
            let repos = about(method, group(&[batch(a, "tool"), batch(a, "web")]));
            assert_eq!(repos, is(Some(a), None), "{method}");
            let sessions = about(method, group(&[batch(a, "tool"), batch(b, "tool")]));
            assert_eq!(sessions, is(None, Some("tool")), "{method}");
        }
    }

    #[test]
    fn a_panicking_background_pass_is_still_counted() {
        let log = StageLog::default();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _op = log.begin("catch_up", None, None);
            let _t = stage::start(Stage::StoreTx);
            std::thread::sleep(SLOW);
            panic!("unwind");
        }));
        assert!(r.is_err());
        let v = log.json();
        assert_eq!(v["totals"]["store_tx"]["count"], 1);
        assert_eq!(v["slow"][0]["origin"], "background");
        assert_eq!(v["slow"][0]["method"], "catch_up");
    }

    #[test]
    fn a_fast_operation_is_counted_but_not_kept() {
        let log = StageLog::default();
        log.record(op(
            Instant::now(),
            "checkpoint",
            SLOW - Duration::from_millis(1),
        ));
        let v = log.json();
        assert_eq!(v["operations"], 1);
        assert_eq!(v["totals"]["scan"]["total_ms"], 99);
        assert_eq!(v["slow"], json!([]));
        assert_eq!(v["truncated"], false);
    }

    #[test]
    fn the_ring_and_the_window_bound_what_is_kept() {
        let log = StageLog::default();
        let t0 = Instant::now();
        for i in 0..RING as u64 + 3 {
            log.record(op(t0, "sync", SLOW + Duration::from_millis(i)));
        }
        let v = log.json_at(t0);
        let slow = v["slow"].as_array().unwrap();
        assert_eq!(slow.len(), RING);
        assert_eq!(v["truncated"], true, "pushed out inside the window");
        let took: Vec<u64> = slow
            .iter()
            .map(|o| o["elapsed_ms"].as_u64().unwrap())
            .collect();
        assert!(took.is_sorted_by(|a, b| a >= b), "slowest first: {took:?}");
        // The totals still know every operation.
        assert_eq!(v["totals"]["scan"]["count"], RING + 3);

        let later = t0 + WINDOW + Duration::from_secs(1);
        log.record(op(later, "publish", Duration::from_secs(2)));
        let v = log.json_at(later);
        assert_eq!(v["slow"].as_array().unwrap().len(), 1, "{v}");
        assert_eq!(v["slow"][0]["method"], "publish");
        assert_eq!(v["truncated"], false);
        assert_eq!(v["operations"], RING + 4);
        assert_eq!(v["totals"]["scan"]["max_ms"], 2000);
    }
}
