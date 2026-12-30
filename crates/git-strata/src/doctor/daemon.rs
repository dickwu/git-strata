//! The daemon, asked only for `daemon_status`: whether it runs and answers,
//! and whether it still does the work the store says is under way.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use strata_types::{RepoName, SessionId, serde_rfc3339};

use super::probe::Clock;
use super::report::{Check, check_id, first_line, reason_of};
use super::status::{self, VERSION};
use super::step::{Next, Step, Target};
use super::timing::Timing;
use crate::Result;
use crate::ctx::Ctx;
use crate::rpc::{CallError, Kind};

pub(super) const OBJECT: &str = "daemon";
const RUNNING: &str = "running";
/// The most one status call may take: it never waits for other work.
const CALL_MAX: Duration = Duration::from_secs(5);

/// What the daemon said.
enum Answer {
    Status(Box<Value>),
    /// No process holds the daemon's lock.
    Down,
    /// It runs, or may, but did not say what it does: the check that says why.
    Silent(Box<Check>),
}

/// The daemon as this run knows it.
pub(super) struct Daemon {
    ctx: Ctx,
    clock: Clock,
    /// Whether it gave its status when it was first asked.
    answered: bool,
    last: Mutex<Arc<Answer>>,
}

/// Work the store says is under way.
pub(super) struct Work<'a> {
    /// Its `activity` kinds and request methods.
    pub kinds: &'a [&'a str],
    pub session: Option<&'a SessionId>,
    /// Any of these repos; empty = any repo.
    pub repos: &'a [&'a RepoName],
}

/// What became of such work.
enum Fate {
    Running,
    /// Nobody works on it any more.
    Interrupted,
    /// The daemon does not say; [`Daemon::blocker`] names the check why.
    Unknown,
}

pub(super) struct Inspected {
    pub checks: Vec<Check>,
    pub daemon: Daemon,
    pub timing: Timing,
}

pub(super) fn inspect(ctx: &Ctx, clock: &Clock) -> Inspected {
    let mut answer = ask(ctx, clock);
    let mut checks = Vec::new();
    if let Answer::Status(status) = &answer {
        checks.push(Check::pass(OBJECT, RUNNING).with(json!({
            "pid": status["pid"], "started": status["started"], "fds": status["fds"],
        })));
        checks.extend(status::checks(ctx, status));
        // Reading the local config can take time. The timing request needs
        // its own proof that connecting will not wake a stopped daemon.
        if let Some(now) = unavailable(ctx) {
            answer = now;
        }
    }
    let (checks, timing) = match &answer {
        Answer::Status(status) => (checks, Timing::ask(ctx, clock, status)),
        Answer::Down => stopped(down()),
        Answer::Silent(check) => stopped(check.as_ref().clone()),
    };
    Inspected {
        checks,
        timing,
        daemon: Daemon {
            ctx: ctx.clone(),
            clock: *clock,
            answered: matches!(answer, Answer::Status(_)),
            last: Mutex::new(Arc::new(answer)),
        },
    }
}

/// The checks and the timing when `check` is in the way of the status.
fn stopped(check: Check) -> (Vec<Check>, Timing) {
    let (by, own) = (check.id(), check.name);
    // A daemon too old or too new for this CLI does run.
    let running = (own != RUNNING).then(|| Check::pass(OBJECT, RUNNING));
    let blocked = status::CHECKS
        .into_iter()
        .filter(|name| *name != own)
        .map(|name| Check::blocked(OBJECT, name, &by));
    let checks = running.into_iter().chain([check]).chain(blocked).collect();
    (checks, Timing::blocked(&by))
}

/// Ask for status only while a daemon holds its lock. Connecting can
/// start one: with the launchd `Sockets` entry launchd owns the socket and
/// runs git-stratad for the first client.
fn unavailable(ctx: &Ctx) -> Option<Answer> {
    let lock = strata_daemon::lock_path(&ctx.paths.config_dir);
    match strata_daemon::startup::instance_running(&lock) {
        Ok(true) => None,
        Ok(false) => Some(Answer::Down),
        Err(e) => {
            let next = Step::DaemonStatus.next(&Target::default());
            let check = Check::fail(OBJECT, RUNNING, "lock_unreadable", next);
            Some(Answer::Silent(Box::new(
                check.with(json!({ "error": e.to_string() })),
            )))
        }
    }
}

fn ask(ctx: &Ctx, clock: &Clock) -> Answer {
    if let Some(answer) = unavailable(ctx) {
        return answer;
    }
    match call_status(ctx, clock, json!({ "verify": false })) {
        Ok(status) => Answer::Status(Box::new(status)),
        Err(e) => Answer::Silent(Box::new(silent(e))),
    }
}

/// One `daemon_status` call, for at most [`CALL_MAX`].
pub(super) fn call_status(
    ctx: &Ctx,
    clock: &Clock,
    params: Value,
) -> std::result::Result<Value, CallError> {
    let limit = clock.limit().map_or(CALL_MAX, |l| l.min(CALL_MAX));
    ctx.call_within("daemon_status", params, Kind::Read, limit)
}

fn down() -> Check {
    let next = Step::StartDaemon.next(&Target::default());
    Check::fail(OBJECT, RUNNING, "daemon_down", next)
}

/// Why a daemon that holds its lock gave no status.
fn silent(e: CallError) -> Check {
    let next = |step: Step| step.next(&Target::default());
    let e = match e {
        CallError::Timeout { waited, .. } => {
            return Check::timed_out(OBJECT, RUNNING, waited, next(Step::DaemonStatus));
        }
        other => other.into_error(),
    };
    let detail = e.detail.clone().unwrap_or(Value::Null);
    match reason_of(&e).as_str() {
        // It has the lock, so it does run: it took no connection, or hung up.
        "daemon_down" => Check::fail(OBJECT, RUNNING, "not_answering", next(Step::Unresponsive)),
        "daemon_too_old" => {
            Check::fail(OBJECT, VERSION, "daemon_too_old", next(Step::RestartDaemon)).with(json!({
                "cli": env!("CARGO_PKG_VERSION"),
                "daemon": detail["daemon"], "min_daemon": detail["min_daemon"],
            }))
        }
        // It refuses every request of this CLI.
        "client_too_old" => Check::fail(OBJECT, VERSION, "client_too_old", next(Step::UpdateCli))
            .with(json!({
                "cli": env!("CARGO_PKG_VERSION"), "min_client": detail["min_client"],
            })),
        // It ends by itself.
        reason @ ("starting" | "upgrading") => {
            let progress = &detail["startup_progress"];
            Check::warn(OBJECT, RUNNING, reason, next(Step::DaemonStatus)).with(json!({
                "stage": progress["stage"], "percent": progress["percent"],
                "elapsed_ms": progress["elapsed_ms"],
            }))
        }
        "store_unavailable" => {
            let error = detail["last_error"]["message"].as_str().map(first_line);
            Check::fail(OBJECT, RUNNING, "store_unavailable", next(Step::MountStore))
                .with(json!({ "attempts": detail["attempts"], "error": error }))
        }
        _ => Check::error(OBJECT, RUNNING, &e, next(Step::DaemonStatus)),
    }
}

impl Answer {
    /// Whether the daemon lists `work`; `None` when it did not say.
    fn lists(&self, work: &Work<'_>) -> Option<bool> {
        let status = match self {
            Answer::Status(status) => status,
            Answer::Down => return Some(false),
            Answer::Silent(_) => return None,
        };
        let matches = |row: &Value, kind: &str| {
            // A row that names no session or repo may be about any.
            let session = row["session"].as_str();
            let repo = row["repo"].as_str();
            // An install for no proposal is only for the request that waits for
            // it, and nothing in the store stands for it.
            let for_a_request = row[kind] == "deps_install" && row["proposal"].is_null();
            !for_a_request
                && work.kinds.iter().any(|k| row[kind] == **k)
                && session.is_none_or(|s| work.session.is_none_or(|w| w.as_str() == s))
                && repo.is_none_or(|r| {
                    work.repos.is_empty() || work.repos.iter().any(|w| w.as_str() == r)
                })
        };
        let listed = [("activity", "kind"), ("inflight", "method")]
            .iter()
            .any(|(list, kind)| {
                status[*list]
                    .as_array()
                    .is_some_and(|rows| rows.iter().any(|row| matches(row, kind)))
            });
        Some(listed)
    }
}

impl Daemon {
    fn last(&self) -> Arc<Answer> {
        self.last
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Whether the daemon listed `work` when it was last asked; `None` when
    /// it did not say.
    pub(super) fn lists(&self, work: &Work<'_>) -> Option<bool> {
        self.last().lists(work)
    }

    /// What became of `work`, whose row was read as open. `still` reads it
    /// again.
    ///
    /// The work may have begun after the last answer, so that is no proof.
    /// The daemon lists work for as long as its row is open: a row that is
    /// open before and after an answer that does not list it was left behind.
    fn fate(&self, work: &Work<'_>, still: impl FnOnce() -> Result<bool>) -> Result<Fate> {
        match self.lists(work) {
            Some(true) => return Ok(Fate::Running),
            Some(false) => {}
            None => return Ok(Fate::Unknown),
        }
        let again = Arc::new(ask(&self.ctx, &self.clock));
        self.keep(&again);
        Ok(match again.lists(work) {
            Some(false) if still()? => Fate::Interrupted,
            // Listed by now, or it ended meanwhile.
            Some(_) => Fate::Running,
            None => Fate::Unknown,
        })
    }

    /// Remember what it said last. Its silence stays, as checks are blocked
    /// by it: a good answer to another probe must not make it look answered.
    fn keep(&self, answer: &Arc<Answer>) {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        if !matches!(**last, Answer::Silent(_)) {
            *last = answer.clone();
        }
    }

    /// The check `name` of `object` on such work: a pass for the reason
    /// `running`, or `interrupted`.
    pub(super) fn settle(
        &self,
        (object, name): (&str, &'static str),
        work: &Work<'_>,
        still: impl FnOnce() -> Result<bool>,
        running: &str,
        interrupted: impl FnOnce() -> Check,
    ) -> Result<Check> {
        Ok(match self.fate(work, still)? {
            Fate::Running => Check::pass(object, name).because(running),
            Fate::Interrupted => interrupted(),
            Fate::Unknown => Check::blocked(object, name, &self.blocker()),
        })
    }

    /// Whether it runs and said what it does.
    pub(super) fn up(&self) -> bool {
        matches!(*self.last(), Answer::Status(_))
    }

    /// Whether it had more than `time` for its own work since `event`: running,
    /// with the config it has, and not asked to stop beginning any.
    pub(super) fn had(&self, time: Duration, event: SystemTime) -> bool {
        let last = self.last();
        let Answer::Status(status) = &*last else {
            return false;
        };
        let started = status["started"].as_str().map(serde_rfc3339::parse);
        let Some(Ok(started)) = started else {
            return false;
        };
        let loaded = serde_json::from_value(status["config"]["loaded_at"].clone());
        let since = event.max(started).max(loaded.unwrap_or(started));
        status["draining"].is_null() && since.elapsed().is_ok_and(|passed| passed > time)
    }

    /// Whether it said what it does, or does not run at all.
    pub(super) fn known(&self) -> bool {
        !matches!(*self.last(), Answer::Silent(_))
    }

    /// The id of the check everything the daemon says depends on.
    pub(super) fn blocker(&self) -> String {
        match &*self.last() {
            Answer::Silent(check) => check.id(),
            Answer::Status(_) | Answer::Down => check_id(OBJECT, RUNNING),
        }
    }

    /// The step that runs the daemon's startup, which closes what a stopped
    /// operation left open; first of all it has to answer.
    pub(super) fn recover(&self) -> Next {
        let next = |step: Step| step.next(&Target::default());
        match &*self.last() {
            Answer::Status(_) => next(Step::RestartDaemon),
            Answer::Down => next(Step::StartDaemon),
            Answer::Silent(check) => {
                let own = check.next.clone();
                own.unwrap_or_else(|| next(Step::DaemonStatus))
            }
        }
    }

    /// The check to report in place of the first one, when the daemon gave
    /// its status then and has since stopped answering.
    pub(super) fn lost(&self) -> Option<Check> {
        match &*self.last() {
            Answer::Down if self.answered => Some(down()),
            Answer::Silent(check) if self.answered => Some(check.as_ref().clone()),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::report::Status;
    use super::*;
    use strata_types::{Code, StrataError};

    fn gone() -> StrataError {
        strata_client::daemon_down("daemon.sock".as_ref())
    }

    #[test]
    fn work_is_running_only_when_the_daemon_lists_it() {
        let (a, b) = ("s-aaaaaaaa", "s-bbbbbbbb");
        let id = |s: &str| SessionId::try_from(s.to_owned()).unwrap();
        let repo = |s: &str| RepoName::try_from(s.to_owned()).unwrap();
        let (ida, idb, tool, web) = (id(a), id(b), repo("tool"), repo("web"));
        let answer = Answer::Status(Box::new(json!({
            "activity": [{ "kind": "move", "session": a, "repo": "tool" }],
            "inflight": [{ "method": "rm", "session": null }],
        })));
        let lists = |answer: &Answer, kind, session, repos: &[&RepoName]| {
            answer.lists(&Work {
                kinds: &[kind],
                session: Some(session),
                repos,
            })
        };
        assert_eq!(lists(&answer, "move", &ida, &[&tool]), Some(true));
        assert_eq!(lists(&answer, "move", &ida, &[&web, &tool]), Some(true));
        assert_eq!(lists(&answer, "move", &ida, &[&web]), Some(false));
        assert_eq!(lists(&answer, "move", &idb, &[&tool]), Some(false));
        assert_eq!(lists(&answer, "publish", &ida, &[]), Some(false));
        // The removal names no session, so it may be this one's.
        assert_eq!(lists(&answer, "rm", &idb, &[]), Some(true));

        assert_eq!(lists(&Answer::Down, "move", &ida, &[]), Some(false));
        let check = silent(CallError::Down(gone()));
        let silent = Answer::Silent(Box::new(check));
        assert_eq!(lists(&silent, "move", &ida, &[]), None);
    }

    /// None of these is a stopped daemon: a restart would only cut off what
    /// it is doing, or not help.
    #[test]
    fn a_daemon_that_waits_is_not_restarted() {
        let busy = |reason: &str| {
            let detail = json!({
                "reason": reason, "attempts": 3,
                "last_error": { "message": "cannot read /Volumes/X\nprivate" },
                "startup_progress": { "stage": "migrating", "percent": 40 },
            });
            silent(CallError::Failed(
                StrataError::new(Code::Busy, "waiting").with_detail(detail),
            ))
        };
        for (reason, status, run) in [
            ("starting", Status::Warn, Some("git-strata daemon status")),
            ("upgrading", Status::Warn, Some("git-strata daemon status")),
            ("store_unavailable", Status::Fail, None),
            ("other", Status::Fail, Some("git-strata daemon status")),
        ] {
            let c = busy(reason);
            assert_eq!((c.status, c.reason.as_str()), (status, reason));
            assert_eq!(c.next.unwrap().run.as_deref(), run, "{reason}");
        }
        assert_eq!(busy("starting").evidence["stage"], "migrating");
        let error = &busy("store_unavailable").evidence["error"];
        assert_eq!(error, "cannot read /Volumes/X");

        // It has the lock: it refused the connection, or closed it again.
        for error in [CallError::Down(gone()), CallError::Failed(gone())] {
            assert_eq!(silent(error).reason, "not_answering");
        }
    }
}
