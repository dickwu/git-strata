//! `git-strata doctor`: look at what the sessions depend on, and say what is
//! wrong and what to do about it.
//!
//! It only reads. It asks a running daemon for `daemon_status` and nothing
//! else, does not connect while no daemon holds its lock (that could start
//! one), opens the store read-only, and reads local refs without a fetch.

mod daemon;
mod files;
mod memory;
mod probe;
mod repo;
mod report;
mod session;
mod skill;
mod status;
mod step;
mod store;
mod timing;
mod workspace;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::Arc;

use serde_json::json;
use strata_store::{Lifecycle, SESSION_IDLE, SessionRecord};
use strata_types::{Config, RepoName};

use crate::Result;
use crate::args::DoctorArgs;
use crate::ctx::Ctx;
use crate::envelope::Envelope;
use crate::ro;
use daemon::{Daemon, Inspected};
use probe::{Clock, Outcome, Probe, run_all};
use repo::Repos;
use report::{Check, Redactor, Status};
use step::Target;
use store::{Base, Lists, Scope, Shared};

/// The whole budget without `--timeout` or `GIT_STRATA_TIMEOUT`.
const BUDGET_SECS: u64 = 30;
/// The most findings listed without `--json`; the counts always cover all.
const SHOWN: usize = 20;

pub(crate) fn run(ctx: &Ctx, args: &DoctorArgs) -> Result<Envelope> {
    let clock = Clock::new(crate::wait::budget(&ctx.wait, BUDGET_SECS)?);
    // Pin the local selection before daemon/config checks the applied source.
    // Timing can make a second status call before the local probes begin.
    let config = store::config(ctx);
    let Inspected {
        checks: of_daemon,
        daemon,
        timing,
    } = daemon::inspect(ctx, &clock);
    let mut look = Look {
        clock,
        daemon: Arc::new(daemon),
        checks: Vec::new(),
    };
    let scope = look.all(ctx, args, config, &of_daemon)?;
    for result in run_all(&look.clock, 1, vec![skill::probe(ctx.paths.home.clone())]) {
        look.checks.extend(result.checks);
    }
    let checks = in_order(of_daemon, look.checks, look.daemon.lost());
    let redactor = Redactor::new(&ctx.paths.home);
    let (shown, omitted) = shown(&checks, args.json);
    if !args.json && crate::tty::stderr_is_tty() {
        eprint!("{}", summary(&checks, &shown, omitted, &redactor));
    }
    let counts: BTreeMap<&str, usize> = Status::ALL.map(|s| (s.name(), count(&checks, s))).into();
    Ok(Envelope::ok(json!({
        "healthy": checks.iter().all(|c| c.status == Status::Pass),
        "summary": counts,
        "scope": { "session": scope.session, "repo": args.repo },
        "checks": shown.iter().map(|c| c.json(&redactor)).collect::<Vec<_>>(),
        "omitted": omitted,
        "timing": timing.json(&scope, args.json),
        "elapsed_ms": look.clock.elapsed().as_millis() as u64,
    })))
}

/// All checks, those of one object side by side: the config first and then
/// the daemon, as the rest builds on them. `lost` is what became of the
/// daemon since it was asked.
fn in_order(of_daemon: Vec<Check>, mut others: Vec<Check>, lost: Option<Check>) -> Vec<Check> {
    let rest = others.split_off(others.len().min(1));
    let all = others.into_iter().chain(of_daemon).chain(rest);
    let mut checks: Vec<Check> = all
        .map(|c| match &lost {
            Some(now) if now.id() == c.id() => now.clone(),
            _ => c,
        })
        .collect();
    let mut place = BTreeMap::new();
    for c in &checks {
        let next = place.len();
        place.entry(c.object.clone()).or_insert(next);
    }
    checks.sort_by_key(|c| place[&c.object]);
    checks
}

fn count(checks: &[Check], status: Status) -> usize {
    checks.iter().filter(|c| c.status == status).count()
}

/// The checks to list: all of them in order with `full`, else the ones that
/// did not pass, the worst first, and how many more there are. A session that
/// nobody uses can wait: there may be many, and they hide nothing else.
fn shown(checks: &[Check], full: bool) -> (Vec<&Check>, usize) {
    if full {
        return (checks.iter().collect(), 0);
    }
    let rank = |s: Status| match s {
        Status::Fail => 0,
        Status::Warn => 1,
        Status::Unchecked | Status::Pass => 2,
    };
    let mut found: Vec<&Check> = checks.iter().filter(|c| c.status != Status::Pass).collect();
    found.sort_by_key(|c| (c.reason == SESSION_IDLE, rank(c.status)));
    let omitted = found.len().saturating_sub(SHOWN);
    found.truncate(SHOWN);
    (found, omitted)
}

/// The same for a person, on stderr.
fn summary(all: &[Check], shown: &[&Check], omitted: usize, redactor: &Redactor) -> String {
    let counts = Status::ALL
        .map(|s| format!("{} {}", count(all, s), s.name()))
        .join(", ");
    let mut out = format!("doctor: {counts}\n");
    for c in shown {
        let why = match &c.blocked_by {
            Some(by) => format!("blocked by {by}"),
            None => c.reason.clone(),
        };
        let _ = writeln!(out, "  {:<9} {}  {why}", c.status.name(), c.id());
        if let Some(next) = &c.next {
            let run = next.run.as_deref().map(|r| redactor.command(r));
            let run = run.map_or(String::new(), |r| format!("{r}  # "));
            let _ = writeln!(out, "            {}: {run}{}", next.by.name(), next.note);
        }
    }
    if omitted > 0 {
        let _ = writeln!(out, "  and {omitted} more; --json lists all");
    }
    out
}

/// One run over everything but the daemon's own checks.
struct Look {
    clock: Clock,
    daemon: Arc<Daemon>,
    /// The config's first.
    checks: Vec<Check>,
}

impl Look {
    fn all(
        &mut self,
        ctx: &Ctx,
        args: &DoctorArgs,
        (check, config): (Check, Option<Config>),
        daemon_checks: &[Check],
    ) -> Result<Scope> {
        let repo = args.repo.as_deref().map(ro::repo_name).transpose()?;
        // What was asked for, until the store says whose session it is.
        let asked = Scope {
            session: args.session.clone(),
            repos: repo.clone().map(|r| BTreeSet::from([r])),
        };
        let at = Target {
            selector: args.session.clone(),
            repo: repo.clone(),
            ..Target::default()
        };
        let unreadable = check.id();
        self.checks.push(check);
        let Some(config) = config else {
            let open = Check::blocked(store::OBJECT, store::OPEN, &unreadable);
            self.checks.push(open);
            self.checks.push(memory::blocked(&unreadable));
            self.no_store(args, &unreadable);
            if let Some(r) = &repo {
                self.checks.extend(repo::blocked(r, &unreadable));
            }
            return Ok(asked);
        };
        if let Some(r) = &repo {
            config.repo(r)?;
        }
        let base = Arc::new(Base {
            config,
            pins: ctx.pins(),
            daemon: self.daemon.clone(),
        });
        let opened = self.run(&base, vec![store::open(&base, &at)]);
        let shared = opened.into_iter().flatten().flatten().next();
        let root = memory::root(ctx, &base, daemon_checks, &at, shared.is_some());
        let root_ok = self
            .run(&base, vec![root])
            .into_iter()
            .next()
            .flatten()
            .unwrap_or(false);
        if let Some(shared) = shared {
            return self.with_store(&shared, args, asked, &at, root_ok);
        }
        self.no_store(args, &store::open_id());
        let scope = asked.of(&[]);
        let repos = self.repos(&base, None, &scope.repos_or_all(&base.config), None, &at);
        let mut probes = chains(&base, &repos, &at);
        probes.extend(memory::probes(&base, &repos, &at, root_ok, None));
        self.run(&base, probes);
        Ok(scope)
    }

    /// Run the probes and keep their checks; their values, in order.
    fn run<T: Send + 'static>(&mut self, base: &Base, probes: Vec<Probe<T>>) -> Vec<Option<T>> {
        let width = base.config.status.parallel as usize;
        let mut values = Vec::new();
        for Outcome { checks, value } in run_all(&self.clock, width, probes) {
            self.checks.extend(checks);
            values.push(value);
        }
        values
    }

    /// What needs the store, when `by` keeps it from being read.
    fn no_store(&mut self, args: &DoctorArgs, by: &str) {
        self.checks.extend(store::blocked(by, whole(args)));
        if let Some(s) = &args.session {
            self.checks.push(session::blocked(s, by));
        }
    }

    /// `at` is what a longer run looks at.
    fn with_store(
        &mut self,
        shared: &Arc<Shared>,
        args: &DoctorArgs,
        asked: Scope,
        at: &Target,
        root_ok: bool,
    ) -> Result<Scope> {
        let base = &shared.base;
        let mut probes = store::lists(shared, at);
        let named = args.session.as_deref();
        probes.extend(named.map(|s| session::named(shared, s, at)));
        let read = self.run(base, probes).into_iter().flatten();
        let mut lists = read.fold(Lists::default(), Lists::or);
        let listed = lists.sessions.is_some();
        // Without the list or the session asked for, its check says why.
        let sessions = match named {
            Some(_) => lists.named.take().transpose()?.into_iter().collect(),
            None => lists.sessions.take().unwrap_or_default(),
        };
        let scope = asked.of(&sessions);
        let sessions: Vec<SessionRecord> = sessions
            .into_iter()
            .filter(|r| r.manifest.repos.keys().any(|r| scope.repo(r)))
            .collect();

        let mut repos = scope.repos_or_all(&base.config);
        // A session can still have a repo that left the config.
        let of_sessions = store::repos_of(&sessions);
        repos.extend(of_sessions.iter().filter(|r| scope.repo(r)).cloned());
        let used = listed.then_some(&of_sessions);
        let repos = self.repos(base, Some(shared), &repos, used, at);

        let mut probes = chains(base, &repos, at);
        let selected = named
            .and_then(|_| sessions.first())
            .map(|rec| (shared, rec));
        probes.extend(memory::probes(base, &repos, at, root_ok, selected));
        probes.extend(store::publishes(shared, &lists, &scope, &repos, at));
        probes.extend(store::open_proposals(shared, &lists, &scope, at));
        if whole(args) {
            probes.extend(store::whole(shared));
        }
        for rec in &sessions {
            if named.is_none() {
                probes.push(session::probe(shared, rec, at));
            }
            if rec.lifecycle == Lifecycle::Active {
                probes.push(session::leftovers(shared, rec, at));
                probes.extend(workspace::probes(shared, rec, &repos, &scope));
            }
        }
        self.run(base, probes);
        Ok(scope)
    }

    /// `used` are the repos that sessions have; `None` while nobody can say.
    fn repos(
        &mut self,
        base: &Arc<Base>,
        shared: Option<&Arc<Shared>>,
        names: &BTreeSet<RepoName>,
        used: Option<&BTreeSet<RepoName>>,
        at: &Target,
    ) -> Repos {
        let used = |r: &RepoName| used.is_none_or(|used| used.contains(r));
        let probes = names
            .iter()
            .map(|r| repo::probe(base, shared, r, used(r), at));
        let from = self.checks.len();
        let opened = self.run(base, probes.collect());
        let found = &self.checks[from..];
        names
            .iter()
            .zip(opened)
            .map(|(name, repo)| {
                let repo = repo.flatten().ok_or_else(|| repo::obstacle(name, found));
                (name.clone(), repo)
            })
            .collect()
    }
}

/// One probe for the publish chain of each repo.
fn chains(base: &Arc<Base>, repos: &Repos, at: &Target) -> Vec<Probe<()>> {
    let probe = |(name, repo)| repo::chain_probe(base, name, repo, at);
    repos.iter().map(probe).collect()
}

/// Whether this run covers the whole store.
fn whole(args: &DoctorArgs) -> bool {
    args.session.is_none() && args.repo.is_none()
}

#[cfg(test)]
mod tests {
    use super::step::{Step, Target};
    use super::*;

    fn checks(fail: usize, warn: usize) -> Vec<Check> {
        let next = || Step::DaemonStatus.next(&Target::default());
        let mut out = vec![Check::pass("a", "x"), Check::blocked("b", "x", "a/x")];
        out.extend((0..warn).map(|i| Check::warn(&format!("w{i}"), "x", "late", next())));
        out.extend((0..fail).map(|i| Check::fail(&format!("f{i}"), "x", "broken", next())));
        out
    }

    #[test]
    fn the_default_list_has_no_passes_and_the_worst_first() {
        let all = checks(1, 2);
        let (list, omitted) = shown(&all, false);
        let objects: Vec<_> = list.iter().map(|c| c.object.as_str()).collect();
        assert_eq!((objects, omitted), (vec!["f0", "w0", "w1", "b"], 0));
        let (list, omitted) = shown(&all, true);
        assert_eq!((list.len(), omitted), (all.len(), 0));
        assert_eq!(list[0].object, "a", "in the order found");
    }

    #[test]
    fn a_session_that_nobody_uses_is_listed_last() {
        let next = Step::DaemonStatus.next(&Target::default());
        let idle = Check::warn("idle", "x", SESSION_IDLE, next);
        let all: Vec<_> = [idle].into_iter().chain(checks(1, 1)).collect();
        let (list, omitted) = shown(&all, false);
        let objects: Vec<_> = list.iter().map(|c| c.object.as_str()).collect();
        assert_eq!((objects, omitted), (vec!["f0", "w0", "b", "idle"], 0));
    }

    #[test]
    fn a_long_list_is_cut_and_says_by_how_much() {
        let all = checks(2, SHOWN);
        let (list, omitted) = shown(&all, false);
        assert_eq!(
            (list.len(), omitted),
            (SHOWN, 3),
            "two warnings and the blocked one"
        );
        assert_eq!(shown(&all, true).0.len(), all.len());

        let text = summary(&all, &list, omitted, &Redactor::new("/home/me".as_ref()));
        assert!(
            text.starts_with("doctor: 1 pass, 20 warn, 2 fail, 1 unchecked\n"),
            "{text}"
        );
        assert!(text.contains("fail      f0/x  broken\n"), "{text}");
        assert!(
            text.contains("agent: git-strata daemon status  # "),
            "{text}"
        );
        assert!(text.ends_with("and 3 more; --json lists all\n"), "{text}");
    }
}
