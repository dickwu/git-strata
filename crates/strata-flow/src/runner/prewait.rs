//! The pre-wait before step 1: `--wait-pid <pid>` and the flow-level
//! `wait_until`. Both run in the runner process (never in the daemon), after
//! the flow lock is held (including after winning the FIFO queue) and before
//! step 1, so queued runs stay strictly serialized. While waiting, the
//! runner keeps checking `flow cancel`, SIGINT/SIGTERM, a lost flow lock and
//! the flow `cutoff`; the lock lease keeps being renewed by the caller's
//! heartbeat thread. Progress is recorded in `run.json`'s `prewait` and
//! probes are logged to `flow/prewait.log`.

use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::time::{Duration, Instant};

use crate::cutoff::{Cutoff, check_cutoff};
use crate::envelope::StepError;
use crate::exec::{self, Program, RunLog, Spec};
use crate::prewait::same_process_alive;
use crate::run::{PrewaitPhase, timestamp};
use crate::template::render_env;
use crate::{Reason, Result, RunState, render_shell};

use super::Runner;

/// How often `--wait-pid` checks the target process.
const PID_POLL: Duration = Duration::from_millis(250);
const SLICE: Duration = Duration::from_millis(100);

enum Halt {
    Cancel,
    Interrupted,
    LockLost(String),
    Cutoff(Reason, String),
}

impl Runner<'_, '_> {
    /// Run the pre-wait, if this run has one that is not done. `false` once
    /// the run stopped (canceled, parked).
    pub(super) fn prewait(&mut self) -> Result<bool> {
        let Some(pre) = self.file().prewait.clone() else {
            return Ok(true);
        };
        if pre.phase == PrewaitPhase::Done {
            return Ok(true);
        }
        // Only before step 1 has started. `flow resume --rerun` or `--skip`
        // records the step without starting it.
        let file = self.file();
        if file.cursor.step != 1 || file.steps.iter().any(|r| r.attempts > 0) {
            self.set_prewait(PrewaitPhase::Done, Some("step 1 already started".into()))?;
            return Ok(true);
        }
        if self.file().state == RunState::Queued {
            self.enter_running()?;
        }
        if let Some(target) = pre.wait_pid.clone() {
            let already_done = matches!(
                pre.phase,
                PrewaitPhase::WaitUntil | PrewaitPhase::WaitUntilSettle
            );
            if !already_done && !self.wait_for_pid(&target, pre.phase)? {
                return Ok(false);
            }
        }
        if let Some(wait_until) = self.flow.wait_until.clone()
            && !self.wait_until(&wait_until)?
        {
            return Ok(false);
        }
        self.set_prewait(PrewaitPhase::Done, Some("pre-wait finished".into()))?;
        Ok(true)
    }

    fn set_prewait(&mut self, phase: PrewaitPhase, detail: Option<String>) -> Result<()> {
        let now = timestamp(self.engine.clock.now());
        self.update(|file| {
            if let Some(pre) = file.prewait.as_mut() {
                if pre.since.is_none() || pre.phase != phase {
                    pre.since = Some(now);
                }
                pre.phase = phase;
                pre.detail = detail;
            }
        })
    }

    /// Cancel, interrupt, lost lock, cutoff. `Some` once stopped.
    fn prewait_halt(&mut self) -> Result<Option<Halt>> {
        if crate::run::is_cancel_requested(&self.context.layout) {
            return Ok(Some(Halt::Cancel));
        }
        if self
            .engine
            .interrupt
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Ok(Some(Halt::Interrupted));
        }
        if let Some(name) = self.lost_lock() {
            return Ok(Some(Halt::LockLost(name)));
        }
        if let Some(cutoff_str) = &self.flow.cutoff
            && let Some(cutoff) = Cutoff::parse(cutoff_str)
            && let Ok(now) = self.engine.clock.local(self.engine.clock.now())
        {
            let check = check_cutoff(cutoff, &now, self.file().day_anchor);
            if let Some(reason) = check.reason() {
                let summary = format!(
                    "{} (while in the pre-wait before step 1)",
                    super::cutoff_summary(check, cutoff)
                );
                return Ok(Some(Halt::Cutoff(reason, summary)));
            }
        }
        Ok(None)
    }

    fn stop_prewait(&mut self, halt: Halt) -> Result<()> {
        match halt {
            Halt::Cancel => self.cancel(None, |_| {}),
            Halt::Interrupted => self.park(Reason::Interrupted, None, |_| {}),
            Halt::LockLost(name) => self.park_lock_lost(&name, None),
            Halt::Cutoff(reason, summary) => {
                let info = self.stop_info(None, summary, self.resume_action());
                self.stop(RunState::Parked, Some(reason), false, info, None, |_| {})
            }
        }
    }

    /// Real-time sleep in short slices, checking for a halt. `Ok(Some)` if
    /// halted.
    fn prewait_sleep(&mut self, duration: Duration) -> Result<Option<Halt>> {
        let end = Instant::now() + duration;
        loop {
            if let Some(halt) = self.prewait_halt()? {
                return Ok(Some(halt));
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            std::thread::sleep(left.min(SLICE));
        }
    }

    fn log_prewait(&self, line: &str) {
        let path = self.context.layout.flow().join("prewait.log");
        let opened = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(path);
        if let Ok(mut file) = opened {
            let at = crate::run::timestamp(self.engine.clock.now());
            let at = serde_json::to_value(at)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default();
            let _ = writeln!(file, "{at} {line}");
        }
        eprintln!("flow {}: pre-wait: {line}", self.run_id());
    }

    /// `false` once stopped.
    fn wait_for_pid(&mut self, target: &crate::run::WaitPid, phase: PrewaitPhase) -> Result<bool> {
        let pid = target.pid;
        let waiting =
            || same_process_alive(pid, target.identity.as_deref(), target.start.as_deref());
        let mut settling = phase == PrewaitPhase::WaitPidSettle;
        if target.gone_at_start && !settling {
            // Already finished before the run started: proceed without the
            // post-exit settle delay.
            self.log_prewait(&format!("pid {pid} had already exited at flow run"));
        } else if !settling {
            if !waiting() {
                self.log_prewait(&format!("pid {pid} has already exited"));
            } else {
                self.set_prewait(
                    PrewaitPhase::WaitPid,
                    Some(format!("waiting for pid {pid} to exit")),
                )?;
                self.log_prewait(&format!("waiting for pid {pid} to exit"));
                loop {
                    if let Some(halt) = self.prewait_sleep(PID_POLL)? {
                        self.stop_prewait(halt)?;
                        return Ok(false);
                    }
                    if !waiting() {
                        self.log_prewait(&format!("pid {pid} exited (or its PID was reused)"));
                        break;
                    }
                }
            }
            settling = true;
        }
        if settling && target.settle_secs > 0 {
            self.set_prewait(
                PrewaitPhase::WaitPidSettle,
                Some(format!(
                    "pid {pid} exited; settling for {} s",
                    target.settle_secs
                )),
            )?;
            if let Some(halt) = self.prewait_sleep(Duration::from_secs(target.settle_secs))? {
                self.stop_prewait(halt)?;
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// `false` once stopped.
    fn wait_until(&mut self, wait: &crate::WaitUntil) -> Result<bool> {
        let interval = Duration::from_secs(wait.interval_secs.max(1));
        let settle = Duration::from_secs(wait.settle_secs);
        self.set_prewait(
            PrewaitPhase::WaitUntil,
            Some("waiting for wait_until to exit 0".into()),
        )?;
        self.log_prewait("wait_until: polling");
        let log_path = self.context.layout.flow().join("prewait.log");
        let mut stable_since: Option<Instant> = None;
        let mut probes = self.file().prewait.as_ref().map_or(0, |p| p.probes);
        // From here on: a slow write above must not cost the first probe.
        let started = Instant::now();
        let deadline = wait.timeout_secs.map(|t| started + Duration::from_secs(t));
        loop {
            if let Some(halt) = self.prewait_halt()? {
                self.stop_prewait(halt)?;
                return Ok(false);
            }
            let left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
            if left == Some(Duration::ZERO) {
                return self.timeout_prewait(wait.timeout_secs.unwrap_or(0));
            }
            probes += 1;
            let ready = self
                .probe_spec(wait, left)
                .and_then(|spec| Ok((spec, RunLog::open(&log_path)?)));
            let (ok, exit) = match ready {
                Ok((spec, log)) => {
                    let label = format!("wait_until probe {probes}");
                    let outcome = exec::run(&spec, &label, &log, self.interrupt(), |_| {});
                    (outcome.succeeded(), super::exit_code(&outcome))
                }
                // For example a store that is busy: the next probe may do better.
                Err(e) => {
                    let why = super::error_suffix(&StepError::of_error(&e));
                    self.log_prewait(&format!("wait_until probe {probes}: not started{why}"));
                    (false, None)
                }
            };
            self.update(|file| {
                if let Some(pre) = file.prewait.as_mut() {
                    pre.probes = probes;
                    pre.last_exit = exit;
                }
            })?;
            if let Some(halt) = self.prewait_halt()? {
                self.stop_prewait(halt)?;
                return Ok(false);
            }
            let now = Instant::now();
            if ok {
                let since = *stable_since.get_or_insert(now);
                if now.duration_since(since) >= settle {
                    self.log_prewait(&format!("wait_until probe {probes}: exit 0; proceeding"));
                    return Ok(true);
                }
                self.set_prewait(
                    PrewaitPhase::WaitUntilSettle,
                    Some(format!(
                        "wait_until exited 0; checking stability for {} s",
                        wait.settle_secs
                    )),
                )?;
                self.log_prewait(&format!("wait_until probe {probes}: exit 0; settling"));
            } else {
                if stable_since.take().is_some() {
                    self.log_prewait(&format!(
                        "wait_until probe {probes}: not exit 0; settle window reset"
                    ));
                } else {
                    self.log_prewait(&format!("wait_until probe {probes}: not exit 0"));
                }
                self.set_prewait(
                    PrewaitPhase::WaitUntil,
                    Some(format!(
                        "wait_until probe {probes} did not exit 0{}",
                        exit.map_or_else(String::new, |c| format!(" (exit {c})"))
                    )),
                )?;
            }
            let mut nap = interval;
            if let Some(d) = deadline {
                nap = nap.min(d.saturating_duration_since(Instant::now()));
            }
            if let Some(halt) = self.prewait_sleep(nap)? {
                self.stop_prewait(halt)?;
                return Ok(false);
            }
        }
    }

    fn timeout_prewait(&mut self, timeout: u64) -> Result<bool> {
        let summary = format!("wait_until did not succeed within {timeout} s");
        self.log_prewait(&summary);
        let info = self.stop_info(None, summary, self.resume_action());
        self.stop(
            RunState::Parked,
            Some(Reason::WaitUntilTimeout),
            false,
            info,
            None,
            |_| {},
        )?;
        Ok(false)
    }

    /// Variables available before the first test, shared with strict
    /// publish message templates. Read origin only on demand.
    pub(super) fn source_vars<'a>(
        &mut self,
        mut templates: impl Iterator<Item = &'a String>,
    ) -> Result<std::collections::BTreeMap<String, String>> {
        let mut vars = self.command_vars(1, &self.flow.steps[0], true)?;
        if !vars.contains_key("origin_head")
            && templates.any(|t| super::names_root(t, "origin_head"))
        {
            vars.insert("origin_head".into(), self.engine.host.origin_head()?);
        }
        Ok(vars)
    }

    /// The probe: the rendered shell command in the run directory, with the
    /// flow's `env` and the runner's own variables, inheriting the runner's
    /// environment. It gets the default step timeout, but no more than what
    /// is `left` of the wait.
    fn probe_spec(&mut self, wait: &crate::WaitUntil, left: Option<Duration>) -> Result<Spec> {
        let templates = std::iter::once(&wait.command).chain(self.flow.env.values());
        let vars = self.source_vars(templates)?;
        let script = render_shell(&wait.command, &vars)?;
        let host = &*self.engine.host;
        let lookup = |name: &str| host.env_var(name);
        let mut env = self
            .flow
            .env
            .iter()
            .map(|(key, value)| Ok((key.clone(), render_env(value, &vars, &lookup)?)))
            .collect::<Result<std::collections::BTreeMap<_, _>>>()?;
        let file = self.store.file();
        env.insert("STRATA_FLOW_RUN_ID".into(), file.run_id.to_string());
        env.insert("STRATA_FLOW_NAME".into(), file.flow.clone());
        env.insert(
            "STRATA_HANDOFF_DIR".into(),
            self.context.layout.run_dir().to_string_lossy().into_owned(),
        );
        if let Some(session) = &file.session {
            env.insert("STRATA_SESSION".into(), session.to_string());
        }
        let timeout = Duration::from_secs(self.flow.defaults.timeout_secs.max(1));
        Ok(Spec {
            program: Program::Shell(script),
            cwd: self.context.layout.run_dir().to_path_buf(),
            env,
            timeout: left.map_or(timeout, |left| timeout.min(left)),
            capture: None,
        })
    }
}
