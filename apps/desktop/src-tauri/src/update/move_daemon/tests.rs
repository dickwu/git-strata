use std::sync::{Mutex, atomic::AtomicBool};
use std::time::{Instant, SystemTime};

use super::*;
use crate::update::{bundle::BundleInfo, source::VerifiedUpdate};

const FORMULA: &str = "/opt/homebrew/opt/git-strata/bin/git-stratad";
const VERSION: &str = "0.3.0";
const APP_SCHEMA: u32 = 7;
const TIMEOUT: u64 = 12;
/// The `startup_progress.label` of a daemon that answers `Busy starting`.
const STAGE: &str = "Migrating store schema";

fn startup_pending() -> UpdateState {
    UpdateState::StartupPending {
        stage: Some(STAGE.into()),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Loaded {
    Legacy,
    Bundle,
    None,
}

#[derive(Clone, Copy, Default)]
enum BootoutReply {
    #[default]
    Done,
    Rejected,
    Timeout,
    LoadedAfterSuccess,
    PrintFailed,
}

#[derive(Clone, Copy, Default)]
enum StartReply {
    #[default]
    Working,
    Unloaded,
    NoPid,
    WrongVersion,
    NoAnswer,
    WrongSocketPid,
}

struct Sim {
    loaded: Loaded,
    disabled: bool,
    pid: Option<u32>,
    started: u64,
    lease: Option<String>,
    expires: Option<u64>,
    sealed: bool,
    next_lease: u32,
    busy_until: u64,
    /// When the busy work began (seconds since the epoch), if its row says.
    busy_started: Option<u64>,
    /// Answer with the daemon's own `seal_check` (a background size scan).
    seal_check: bool,
    /// Advertise `daemon.drain_prepare` (slice 10d soft phase).
    prepare_feature: bool,
    prepared: bool,
    seal_pause: u64,
    missing: bool,
    stopped: bool,
    feature: bool,
    legacy_status: Option<Value>,
    bundle_version: &'static str,
    bundle_version_on_fence: Option<&'static str>,
    legacy_version: &'static str,
    schema: Option<u32>,
    live_schema: Option<u32>,
    primary_bootout: BootoutReply,
    rollback_bootout: BootoutReply,
    new_start: StartReply,
    init_socket_pid: Option<u32>,
    respawn_on_fence: u32,
    disable_times_out: bool,
    bundle_pid_quits_at: Option<u64>,
    tcc_for: u64,
    /// After its prompt, the bundle daemon answers `Busy starting` until
    /// this time (the post-grant startup).
    starting_until: u64,
    /// The restored legacy daemon (after Move's rollback bootstrap) waits on
    /// the prompt until `.0`, then answers `Busy starting` until `.1`.
    legacy_after_rollback: Option<(u64, u64)>,
    /// Past its prompt and its `Busy starting`, the daemon Move started from
    /// this job does not answer until this time.
    silent: Option<(Loaded, u64)>,
    print_failed: bool,
    bundle_print_failures: u32,
    enable_count: u32,
    events: Vec<String>,
    /// A label mutation from an earlier owner is still running.
    outstanding: bool,
    /// A CLI `daemon stop` completes right after this job's bootout (it
    /// finds the job unloaded, records its intent and returns `already`).
    stop_on_bootout: Option<Loaded>,
    /// An earlier owner's timed-out `enable` lands (lifting the disable)
    /// and exits just as the outstanding-mutation probe runs.
    late_enable_on_probe: bool,
    /// Codex l2r2 #5: the installed plist is rewritten inside the launch
    /// gate, at the settle probe right before a bootstrap.
    swap_plist_before_bootstrap: bool,
    /// Codex l2r2 #8: launchd respawns this job right after the first job
    /// read of a verification (`Verify`/`VerifyLegacy`), before the socket
    /// read: the reply comes from the new PID.
    respawn_after_verify_print: Option<Loaded>,
    /// Codex l3r1 #6: that respawn happens only from this time on.
    respawn_at: u64,
    /// Codex l3r1 #6: a frozen CLI stop boots the job out right after the
    /// respawn, so the verification's PID re-read finds it unloaded.
    quit_after_respawn: bool,
    /// Codex l3r1 #6: the restored legacy job leaves launchd at this time.
    legacy_pid_quits_at: Option<u64>,
    /// Codex l3r1 regression: during a verification, a job read right after
    /// a socket read (the PID re-read) fails.
    fail_print_after_status: bool,
    /// Codex l3r1 follow-up: during a verification, every job read after
    /// one that found the job unloaded fails (launchctl itself fails on the
    /// confirming read).
    fail_print_after_absent: bool,
    /// Set by a verification job read that found the job unloaded.
    absent_read: bool,
    /// Codex l3r2 #4: a frozen CLI stop boots this job out inside a socket
    /// read from this time on; that status call fails (`daemon_down`).
    stop_in_status: Option<(Loaded, u64)>,
    /// Codex l3r2 non-blocker: during a verification, a job read right
    /// after a socket read (the PID re-read) finds the job loaded but
    /// without a PID.
    pidless_recheck: bool,
}

impl Default for Sim {
    fn default() -> Self {
        Self {
            loaded: Loaded::Legacy,
            disabled: false,
            pid: Some(10),
            started: 1,
            lease: None,
            expires: None,
            sealed: false,
            next_lease: 1,
            busy_until: 0,
            busy_started: None,
            seal_check: false,
            prepare_feature: false,
            prepared: false,
            seal_pause: 0,
            missing: false,
            stopped: true,
            feature: true,
            legacy_status: None,
            bundle_version: VERSION,
            bundle_version_on_fence: None,
            legacy_version: VERSION,
            schema: Some(APP_SCHEMA),
            live_schema: Some(APP_SCHEMA),
            primary_bootout: BootoutReply::Done,
            rollback_bootout: BootoutReply::Done,
            new_start: StartReply::Working,
            init_socket_pid: None,
            respawn_on_fence: 0,
            disable_times_out: false,
            bundle_pid_quits_at: None,
            tcc_for: 0,
            starting_until: 0,
            legacy_after_rollback: None,
            silent: None,
            print_failed: false,
            bundle_print_failures: 0,
            enable_count: 0,
            events: Vec::new(),
            outstanding: false,
            stop_on_bootout: None,
            late_enable_on_probe: false,
            swap_plist_before_bootstrap: false,
            respawn_after_verify_print: None,
            respawn_at: 0,
            quit_after_respawn: false,
            legacy_pid_quits_at: None,
            fail_print_after_status: false,
            fail_print_after_absent: false,
            absent_read: false,
            stop_in_status: None,
            pidless_recheck: false,
        }
    }
}

struct Fake {
    sim: Mutex<Sim>,
    time: AtomicU64,
    origin: Instant,
    home: PathBuf,
    program: PathBuf,
}

impl Fake {
    fn plist(&self) -> PathBuf {
        plist_for_home(&self.home)
    }

    fn saved(&self) -> Option<MoveRecord> {
        let bytes = fs::read(self.home.join(APP_SUPPORT).join("update.json")).unwrap();
        let doc: Value = serde_json::from_slice(&bytes).unwrap();
        serde_json::from_value(doc["move"].clone()).ok()
    }

    fn tick(&self, sim: &mut Sim) {
        let now = self.time.load(Ordering::Relaxed);
        if !sim.sealed && sim.expires.is_some_and(|until| now >= until) {
            sim.lease = None;
            sim.expires = None;
        }
        if sim.loaded == Loaded::Bundle && sim.bundle_pid_quits_at.is_some_and(|at| now >= at) {
            sim.loaded = Loaded::None;
            sim.pid = None;
            sim.sealed = false;
            sim.lease = None;
        }
        if sim.loaded == Loaded::Legacy && sim.legacy_pid_quits_at.is_some_and(|at| now >= at) {
            sim.loaded = Loaded::None;
            sim.pid = None;
        }
    }

    fn plist_program(&self) -> PathBuf {
        let bytes = fs::read(self.plist()).unwrap();
        let doc: Plist = serde_json::from_slice(&bytes).unwrap();
        let PlistValue::Array(args) = &doc["ProgramArguments"] else {
            panic!("no ProgramArguments")
        };
        let PlistValue::String(program) = &args[0] else {
            panic!("no program")
        };
        PathBuf::from(program)
    }

    fn record_lifecycle(&self, loaded: Loaded, event: &str) -> String {
        let name = match loaded {
            Loaded::Legacy => "old",
            Loaded::Bundle => "bundle",
            Loaded::None => "absent",
        };
        format!("{event}:{name}")
    }
}

impl Clock for Fake {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(self.time.load(Ordering::Relaxed))
    }

    fn monotonic(&self) -> Instant {
        self.origin + Duration::from_secs(self.time.load(Ordering::Relaxed))
    }

    fn sleep(&self, duration: Duration) -> UpdateFuture<'_, ()> {
        Box::pin(async move {
            self.time.fetch_add(duration.as_secs(), Ordering::Relaxed);
        })
    }
}

impl ServiceManager for Fake {
    fn print(&self, label: &str) -> Result<Option<String>, GuiError> {
        assert_eq!(label, AGENT_LABEL);
        let verifying = fs::read(self.home.join(APP_SUPPORT).join("update.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|doc| serde_json::from_value::<MoveRecord>(doc["move"].clone()).ok())
            .is_some_and(|record| matches!(record.phase, Phase::Verify | Phase::VerifyLegacy));
        let mut sim = self.sim.lock().unwrap();
        self.tick(&mut sim);
        if sim.quit_after_respawn && sim.events.iter().any(|event| event == "respawn") {
            sim.quit_after_respawn = false;
            sim.loaded = Loaded::None;
            sim.pid = None;
            sim.events.push("frozen_stop".into());
        }
        let recheck = verifying
            && sim
                .events
                .last()
                .is_some_and(|event| event.starts_with("status:"));
        let event = self.record_lifecycle(sim.loaded, "print");
        sim.events.push(event);
        if sim.print_failed
            || (recheck && sim.fail_print_after_status)
            || (verifying && sim.fail_print_after_absent && sim.absent_read)
        {
            return Err(GuiError::launchctl_failed("print", Some(1), "probe failed"));
        }
        if sim.loaded == Loaded::Bundle && sim.bundle_print_failures > 0 {
            sim.bundle_print_failures -= 1;
            return Err(GuiError::launchctl_failed("print", Some(1), "probe failed"));
        }
        let program = match sim.loaded {
            Loaded::Legacy => Path::new(FORMULA),
            Loaded::Bundle => &self.program,
            Loaded::None => {
                sim.absent_read |= verifying;
                return Ok(None);
            }
        };
        let pid = sim
            .pid
            .filter(|_| !(recheck && sim.pidless_recheck))
            .map_or(String::new(), |pid| format!("  pid = {pid}\n"));
        let now = self.time.load(Ordering::Relaxed);
        if verifying
            && sim.pid.is_some()
            && sim.respawn_after_verify_print == Some(sim.loaded)
            && now >= sim.respawn_at
        {
            sim.respawn_after_verify_print = None;
            sim.pid = sim.pid.map(|pid| pid + 100);
            sim.started += 1;
            sim.events.push("respawn".into());
        }
        Ok(Some(format!(
            "gui/501/{AGENT_LABEL} = {{\n  path = {}\n  program = {}\n  exit timeout = {TIMEOUT} seconds\n{pid}}}",
            self.plist().display(),
            program.display(),
        )))
    }

    fn print_disabled(&self, label: &str) -> Result<bool, GuiError> {
        assert_eq!(label, AGENT_LABEL);
        Ok(self.sim.lock().unwrap().disabled)
    }

    fn mutation_outstanding(&self, _: &str) -> Result<bool, GuiError> {
        let bootstrapping = self
            .saved()
            .is_some_and(|record| record.service_attempt == Some(ServiceAttempt::Bootstrap));
        let mut sim = self.sim.lock().unwrap();
        if sim.swap_plist_before_bootstrap && bootstrapping && sim.loaded == Loaded::None {
            sim.swap_plist_before_bootstrap = false;
            let mut bytes = fs::read(self.plist()).unwrap();
            bytes.push(b' ');
            fs::write(self.plist(), bytes).unwrap();
            sim.events.push("plist-replaced".into());
        }
        if sim.late_enable_on_probe && sim.disabled {
            sim.late_enable_on_probe = false;
            sim.disabled = false;
            sim.events.push("late-enable".into());
            return Ok(false);
        }
        Ok(sim.outstanding)
    }

    fn kickstart(&self, _: &str) -> Result<(), GuiError> {
        panic!("Move uses bootstrap")
    }

    fn disable(&self, label: &str) -> Result<(), GuiError> {
        assert_eq!(label, AGENT_LABEL);
        let mut sim = self.sim.lock().unwrap();
        let event = self.record_lifecycle(sim.loaded, "disable");
        sim.events.push(event);
        assert_eq!(
            self.saved().unwrap().service_attempt,
            Some(ServiceAttempt::Disable)
        );
        if sim.disable_times_out {
            return Err(GuiError::launchctl_failed(
                "disable",
                None,
                "child still running",
            ));
        }
        sim.disabled = true;
        if let Some(version) = sim.bundle_version_on_fence.take() {
            sim.bundle_version = version;
        }
        if sim.seal_pause != 0 && sim.sealed {
            self.time.fetch_add(sim.seal_pause, Ordering::Relaxed);
            self.tick(&mut sim);
            assert!(sim.sealed && sim.lease.is_some(), "hold expired");
        }
        if sim.respawn_on_fence != 0 && sim.loaded != Loaded::None {
            sim.respawn_on_fence -= 1;
            sim.pid = Some(sim.pid.unwrap_or(10) + 1);
            sim.started += 1;
            sim.lease = None;
            sim.expires = None;
            sim.sealed = false;
        }
        Ok(())
    }

    fn bootout(&self, label: &str) -> Result<(), GuiError> {
        assert_eq!(label, AGENT_LABEL);
        let mut sim = self.sim.lock().unwrap();
        self.tick(&mut sim);
        assert!(sim.disabled);
        let record = self.saved().unwrap();
        let expected = if sim.loaded == Loaded::Legacy {
            Phase::Bootout
        } else {
            Phase::RollbackHold
        };
        assert_eq!(record.phase, expected);
        assert_eq!(record.bootout.as_ref().unwrap().pid, sim.pid);
        assert!(
            sim.pid.is_none() || sim.sealed,
            "bootout of an unsealed process"
        );
        let event = self.record_lifecycle(sim.loaded, "bootout");
        sim.events.push(event);
        let reply = if sim.loaded == Loaded::Legacy {
            sim.primary_bootout
        } else {
            sim.rollback_bootout
        };
        if sim
            .stop_on_bootout
            .is_some_and(|loaded| loaded == sim.loaded)
        {
            let dir = crate::update::registration::config_dir_for_home(&self.home);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(crate::update::registration::STOP_INTENT), b"{}").unwrap();
        }
        match reply {
            BootoutReply::Done => {
                sim.loaded = Loaded::None;
                sim.pid = None;
                sim.lease = None;
                sim.sealed = false;
                Ok(())
            }
            BootoutReply::Rejected => Err(GuiError::launchctl_failed(
                "bootout",
                Some(5),
                "child exited",
            )),
            BootoutReply::Timeout => Err(GuiError::launchctl_failed(
                "bootout",
                None,
                "child still running",
            )),
            BootoutReply::LoadedAfterSuccess => Ok(()),
            BootoutReply::PrintFailed => {
                sim.print_failed = true;
                Err(GuiError::launchctl_failed(
                    "bootout",
                    Some(5),
                    "child exited",
                ))
            }
        }
    }

    fn enable(&self, label: &str) -> Result<(), GuiError> {
        assert_eq!(label, AGENT_LABEL);
        let program = self.plist_program();
        let mut sim = self.sim.lock().unwrap();
        sim.enable_count += 1;
        sim.events.push(
            if program == self.program {
                "enable:bundle"
            } else {
                "enable:old"
            }
            .into(),
        );
        sim.disabled = false;
        Ok(())
    }

    fn bootstrap(&self, plist: &Path) -> Result<(), GuiError> {
        assert_eq!(plist, self.plist());
        let record = self.saved().unwrap();
        assert!(matches!(record.phase, Phase::Start | Phase::StartLegacy));
        assert_eq!(record.service_attempt, Some(ServiceAttempt::Bootstrap));
        let program = self.plist_program();
        let mut sim = self.sim.lock().unwrap();
        assert!(!sim.disabled);
        assert!(sim.loaded == Loaded::None);
        sim.started = self.time.load(Ordering::Relaxed) + 10;
        if program == self.program {
            sim.events.push("bootstrap:bundle".into());
            sim.loaded = Loaded::Bundle;
            sim.pid = Some(20);
            match sim.new_start {
                StartReply::Unloaded => {
                    sim.loaded = Loaded::None;
                    sim.pid = None;
                }
                StartReply::NoPid => sim.pid = None,
                _ => {}
            }
            if matches!(
                sim.new_start,
                StartReply::Unloaded | StartReply::NoPid | StartReply::NoAnswer
            ) {
                return Err(GuiError::launchctl_failed(
                    "bootstrap",
                    Some(5),
                    "startup failed",
                ));
            }
        } else {
            sim.events.push("bootstrap:old".into());
            assert_eq!(program, Path::new(FORMULA));
            assert!(!sim.missing, "bootstrapping a missing program");
            sim.loaded = Loaded::Legacy;
            sim.pid = Some(30);
        }
        Ok(())
    }
}

impl MoveDrain for Fake {
    fn status(&self) -> UpdateFuture<'_, Result<Value, GuiError>> {
        Box::pin(async move {
            let mut sim = self.sim.lock().unwrap();
            self.tick(&mut sim);
            let event = self.record_lifecycle(sim.loaded, "status");
            sim.events.push(event);
            if let Some((loaded, at)) = sim.stop_in_status
                && sim.loaded == loaded
                && self.time.load(Ordering::Relaxed) >= at
            {
                sim.stop_in_status = None;
                sim.loaded = Loaded::None;
                sim.pid = None;
                sim.sealed = false;
                sim.lease = None;
                sim.events.push("frozen_stop".into());
                return Err(move_error(Code::Busy, "daemon_down", "connection refused"));
            }
            if sim.loaded == Loaded::Legacy
                && let Some(status) = &sim.legacy_status
            {
                return Ok(status.clone());
            }
            let now = self.time.load(Ordering::Relaxed);
            let asking = || {
                GuiError::new(
                    Code::Busy,
                    "waiting for access",
                    json!({
                        "reason": "store_unavailable", "last_error": { "detail": { "errno": 13 } },
                    }),
                )
            };
            let starting = || {
                GuiError::new(
                    Code::Busy,
                    "the daemon is starting",
                    json!({
                        "reason": "starting", "startup_progress": { "label": STAGE },
                    }),
                )
            };
            if sim.loaded == Loaded::Bundle && now < sim.tcc_for {
                return Err(asking());
            }
            if sim.loaded == Loaded::Bundle && now < sim.starting_until {
                return Err(starting());
            }
            if sim.loaded == Loaded::Legacy
                && let Some((asks, starts)) = sim.legacy_after_rollback
                && sim.events.iter().any(|event| event == "bootstrap:old")
            {
                if now < asks {
                    return Err(asking());
                }
                if now < starts {
                    return Err(starting());
                }
            }
            if let Some((loaded, until)) = sim.silent
                && sim.loaded == loaded
                && sim.events.iter().any(|event| {
                    event == "bootstrap:bundle" && loaded == Loaded::Bundle
                        || event == "bootstrap:old" && loaded == Loaded::Legacy
                })
                && now < until
            {
                return Err(move_error(Code::Busy, "daemon_down", "connection refused"));
            }
            let pid = match (sim.loaded, sim.new_start) {
                (Loaded::Legacy, _) => sim.init_socket_pid.or(sim.pid),
                (Loaded::Bundle, StartReply::NoAnswer) => None,
                (Loaded::Bundle, StartReply::WrongSocketPid) => Some(99),
                _ => sim.pid,
            }
            .ok_or_else(|| move_error(Code::Busy, "daemon_down", "connection refused"))?;
            let version = match (sim.loaded, sim.new_start) {
                (Loaded::Legacy, _) => sim.legacy_version,
                (Loaded::Bundle, StartReply::WrongVersion) => "9.0.0",
                _ => VERSION,
            };
            let held = sim.lease.as_ref().map(|id| {
                json!({
                    "lease_id": id, "sealed": sim.sealed, "then": sim.sealed.then_some("hold"),
                    "expires_at": sim.expires,
                })
            });
            let busy = now < sim.busy_until;
            let mut status = json!({
                "pid": pid, "version": version,
                "started": strata_types::serde_rfc3339::format(&(SystemTime::UNIX_EPOCH + Duration::from_secs(sim.started))).unwrap(),
                "features": if sim.feature { vec!["daemon.drain"] } else { Vec::new() },
                "store_schema": sim.live_schema,
                "draining": held,
                "inflight": if busy {
                    let mut row = json!({"phase":"running"});
                    if let Some(at) = sim.busy_started {
                        row["started_at"] = json!(strata_types::serde_rfc3339::format(
                            &(SystemTime::UNIX_EPOCH + Duration::from_secs(at))
                        ).unwrap());
                    }
                    vec![row]
                } else { vec![] },
                "holds": if busy { vec![json!({"origin":"background"})] } else { vec![] },
            });
            if sim.seal_check {
                status["features"] = json!(["daemon.drain", "daemon.seal_check"]);
                status["inflight"] = json!([]);
                status["holds"] = json!([]);
                status["seal_check"] = json!({
                    "idle": !busy,
                    "blockers": if busy {
                        vec![json!({"kind":"background_pass","name":"du_scan","started_at":"1970-01-01T00:00:01Z"})]
                    } else { vec![] },
                    "more": 0,
                });
            }
            if sim.prepare_feature
                && let Some(features) = status["features"].as_array_mut()
            {
                features.push(json!(strata_client::DRAIN_PREPARE_FEATURE));
            }
            Ok(status)
        })
    }

    fn drain(&self, params: Value) -> UpdateFuture<'_, Result<Value, GuiError>> {
        Box::pin(async move {
            let mut sim = self.sim.lock().unwrap();
            self.tick(&mut sim);
            let from_bundle = sim.loaded == Loaded::Bundle;
            let now = self.time.load(Ordering::Relaxed);
            assert!(sim.pid.is_some());
            if let Some(on) = params.get("prepare").and_then(Value::as_bool) {
                assert!(sim.prepare_feature && !from_bundle);
                assert_eq!(params, strata_client::drain_prepare_params(on));
                // The soft phase never runs with a lease.
                assert!(sim.lease.is_none());
                sim.prepared = on;
                sim.events
                    .push(if on { "soft_on" } else { "soft_off" }.into());
                return Ok(json!({ "preparing": on }));
            }
            if from_bundle && params["on"] != false {
                assert_eq!(self.saved().unwrap().phase, Phase::RollbackHold);
            }
            if params["seal"] == true {
                let record = self.saved().unwrap();
                assert_eq!(
                    record.phase,
                    if from_bundle {
                        Phase::RollbackHold
                    } else {
                        Phase::SealedHold
                    }
                );
                let hold = record.hold.unwrap();
                assert_eq!(Some(hold.daemon.pid), sim.pid);
                assert_eq!(params["lease_id"], hold.lease_id);
                assert_eq!(params["then"], "hold");
                assert_eq!(params["lease_id"].as_str(), sim.lease.as_deref());
                assert!(now >= sim.busy_until);
                sim.sealed = true;
                sim.expires = None;
                let event = self.record_lifecycle(sim.loaded, "seal");
                sim.events.push(event);
            } else if params["on"] == true {
                assert_eq!(params["ttl_s"], TTL_S);
                if let Some(id) = params["lease_id"].as_str() {
                    assert_eq!(Some(id), sim.lease.as_deref());
                    sim.events.push("renew".into());
                } else {
                    assert!(sim.lease.is_none());
                    sim.lease = Some(format!("lease-{}", sim.next_lease));
                    sim.next_lease += 1;
                    let event = self.record_lifecycle(sim.loaded, "drain");
                    sim.events.push(event);
                }
                sim.expires = Some(now + u64::from(TTL_S));
            } else {
                assert_eq!(params["on"], false);
                assert_eq!(params["lease_id"].as_str(), sim.lease.as_deref());
                sim.events.push("unseal".into());
                sim.lease = None;
                sim.sealed = false;
            }
            Ok(json!({ "lease_id": sim.lease }))
        })
    }
}

impl MovePlatform for Fake {
    fn bundle_version(&self) -> Result<String, GuiError> {
        Ok(self.sim.lock().unwrap().bundle_version.into())
    }

    fn render_plist(&self, program: &Path) -> Result<Vec<u8>, GuiError> {
        self.sim
            .lock()
            .unwrap()
            .events
            .push(format!("render:{}", program.display()));
        self.encode_plist(&template(program))
    }

    fn lint_plist(&self, _: &Path) -> Result<(), GuiError> {
        Ok(())
    }

    fn decode_plist(&self, bytes: &[u8]) -> Result<Plist, GuiError> {
        serde_json::from_slice(bytes).map_err(|e| GuiError::internal(e.to_string()))
    }

    fn encode_plist(&self, plist: &Plist) -> Result<Vec<u8>, GuiError> {
        Ok(serde_json::to_vec(plist).unwrap())
    }

    fn store_schema(&self) -> Option<u32> {
        self.sim.lock().unwrap().schema
    }

    fn socket_refusing_and_lock_free(&self) -> Result<bool, GuiError> {
        let mut sim = self.sim.lock().unwrap();
        self.tick(&mut sim);
        let event = self.record_lifecycle(sim.loaded, "stopped");
        sim.events.push(event);
        Ok(sim.stopped && sim.pid.is_none())
    }

    fn program_missing(&self, program: &Path) -> Result<bool, GuiError> {
        Ok(program == Path::new(FORMULA) && self.sim.lock().unwrap().missing)
    }
}

impl BundleOps for Fake {
    fn read_info_plist(&self, _: &Path) -> Result<BundleInfo, GuiError> {
        Ok(BundleInfo {
            version: VERSION.into(),
            store_schema: APP_SCHEMA,
            downgrade_floor: VERSION.into(),
        })
    }

    fn codesign_verify(&self, _: &Path) -> Result<(), GuiError> {
        Ok(())
    }

    fn extract(&self, _: &[u8], _: &Path) -> Result<PathBuf, GuiError> {
        panic!("Move does not extract a bundle")
    }

    fn zip_backup(&self, _: &Path, _: &Path) -> Result<(), GuiError> {
        panic!("Move backs up the plist only")
    }

    fn install(&self, _: VerifiedUpdate) -> tauri_plugin_updater::Result<()> {
        panic!("Move uses the installed bundle")
    }

    fn restore_zip(&self, _: &Path, _: &Path) -> Result<(), GuiError> {
        panic!("Move restores the plist only")
    }
}

fn template(program: &Path) -> Plist {
    let text = |s: &str| PlistValue::String(s.into());
    Plist::from([
        ("Label".into(), text(AGENT_LABEL)),
        (
            "ProgramArguments".into(),
            PlistValue::Array(vec![text(program.to_str().unwrap())]),
        ),
        (
            "KeepAlive".into(),
            PlistValue::Dictionary(Plist::from([(
                "SuccessfulExit".into(),
                PlistValue::Bool(false),
            )])),
        ),
        ("RunAtLoad".into(), PlistValue::Bool(true)),
        ("ExitTimeOut".into(), PlistValue::Other(vec![0x90, 0x00])),
        ("StandardErrorPath".into(), text("/tmp/daemon.err.log")),
        (
            "EnvironmentVariables".into(),
            PlistValue::Dictionary(Plist::from([("PATH".into(), text("/usr/bin:/bin"))])),
        ),
    ])
}

struct Test {
    _temp: tempfile::TempDir,
    fake: Arc<Fake>,
    mover: MoveDaemon,
    legacy: Vec<u8>,
}

impl Test {
    fn new(sim: Sim) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let bundle = home.join("GIT STRATA.app");
        let fake = Arc::new(Fake {
            sim: Mutex::new(sim),
            time: AtomicU64::new(2),
            origin: Instant::now(),
            home: home.clone(),
            program: bundle.join("Contents/MacOS/git-stratad"),
        });
        let mover = MoveDaemon::scoped(
            home,
            bundle,
            VERSION.into(),
            MoveAdapters {
                service: fake.clone(),
                daemon: fake.clone(),
                platform: fake.clone(),
                bundle: fake.clone(),
                clock: fake.clone(),
            },
        );
        let mut old = template(Path::new(FORMULA));
        old.insert("KeepAlive".into(), PlistValue::Bool(true));
        let legacy = fake.encode_plist(&old).unwrap();
        atomic_write(&mover.plist(), &legacy).unwrap();
        atomic_write(
            &mover.journal(),
            br#"{"future_check":{ "enabled": true },"txn":null}"#,
        )
        .unwrap();
        Self {
            _temp: temp,
            fake,
            mover,
            legacy,
        }
    }

    async fn run(&self) -> Result<(), GuiError> {
        self.mover.run(None, None, &mut |_| {}).await
    }

    fn recorded(&self, phase: Phase) -> MoveRecord {
        let record = self.fake.saved().unwrap();
        assert_eq!(record.phase, phase);
        record
    }

    fn events(&self) -> Vec<String> {
        self.fake.sim.lock().unwrap().events.clone()
    }

    fn actions(&self) -> Vec<String> {
        let actions = [
            "disable:",
            "bootout:",
            "enable:",
            "bootstrap:",
            "seal:",
            "drain:",
            "unseal",
        ];
        self.events()
            .into_iter()
            .filter(|event| actions.iter().any(|action| event.starts_with(action)))
            .collect()
    }

    async fn interrupted(&self, phase: Phase, attempt: Option<BootoutAttempt>) {
        let Prepared {
            mut record,
            rendered,
            ..
        } = self.mover.prepare(None).await.unwrap();
        atomic_write(&self.mover.backup(), &self.legacy).unwrap();
        atomic_write(&self.mover.staged(), &rendered).unwrap();
        atomic_write(&self.mover.replacement(), &rendered).unwrap();
        record.phase = phase;
        record.bootout = attempt;
        self.mover.save(Some(&record)).unwrap();
        self.fake.sim.lock().unwrap().events.clear();
    }
}

#[tokio::test]
async fn moves_formula_in_order_with_renewal_and_a_hold_longer_than_any_ttl() {
    let test = Test::new(Sim {
        busy_until: 35,
        seal_pause: 1_800,
        ..Sim::default()
    });
    let mut progress = Vec::new();
    test.mover
        .run(None, None, &mut |p| progress.push(p))
        .await
        .unwrap();
    assert_eq!(
        test.actions(),
        [
            "drain:old",
            "seal:old",
            "disable:old",
            "bootout:old",
            "enable:bundle",
            "bootstrap:bundle",
        ]
    );
    assert!(test.events().contains(&"renew".into()));
    assert!(progress.iter().any(|p| matches!(p, UpdateState::Draining { inflight, background, .. } if inflight.len() == 1 && background.len() == 1)));
    assert_eq!(progress.last(), Some(&UpdateState::Done));
    assert_eq!(test.fake.plist_program(), test.mover.program());
    assert_eq!(fs::read(test.mover.backup()).unwrap(), test.legacy);
    assert_eq!(
        test.mover.update_doc().unwrap()["future_check"],
        json!({ "enabled": true })
    );
    assert!(test.fake.saved().is_none());
}

fn stop_intent(test: &Test) -> PathBuf {
    crate::update::registration::config_dir_for_home(&test.fake.home)
        .join(crate::update::registration::STOP_INTENT)
}

// Codex l2r1 #1: a CLI stop while Move has the job unloaded holds. The
// bootstrap goes through the launch gate, is refused before dispatch, and
// the record stays in Start (retryable, no rollback) until the stop is
// lifted; the next click then finishes the move.
#[tokio::test]
async fn a_cli_stop_while_the_move_has_the_job_unloaded_holds() {
    let test = Test::new(Sim {
        stop_on_bootout: Some(Loaded::Legacy),
        ..Sim::default()
    });
    let error = test.run().await.unwrap_err();
    assert_eq!(error.reason(), Some("cli_stopped"));
    assert_eq!(
        test.actions(),
        [
            "drain:old",
            "seal:old",
            "disable:old",
            "bootout:old",
            "enable:bundle",
        ]
    );
    assert_eq!(test.recorded(Phase::Start).service_attempt, None);
    assert!(test.fake.sim.lock().unwrap().loaded == Loaded::None);
    // Still stopped on a retry while the intent stands.
    assert_eq!(test.run().await.unwrap_err().reason(), Some("cli_stopped"));
    assert_eq!(test.recorded(Phase::Start).service_attempt, None);
    fs::remove_file(stop_intent(&test)).unwrap();
    test.run().await.unwrap();
    assert_eq!(
        test.actions().last().map(String::as_str),
        Some("bootstrap:bundle")
    );
    assert!(test.fake.saved().is_none());
}

// Codex l2r2 #5: the installed plist is replaced after Move compared it,
// while its bootstrap waits inside the launch gate. Compared again right
// before bootstrap, it is refused: nothing loads, and the move stops for
// the user (the replaced plist is theirs to compare).
#[tokio::test]
async fn a_plist_replaced_inside_the_gate_is_never_bootstrapped() {
    let test = Test::new(Sim {
        swap_plist_before_bootstrap: true,
        ..Sim::default()
    });
    let error = test.run().await.unwrap_err();
    assert_eq!(error.reason(), Some("move_incomplete"));
    assert_eq!(
        error.detail["cause"],
        "The installed LaunchAgent no longer matches the plist saved by the move."
    );
    assert!(
        !test.fake.sim.lock().unwrap().swap_plist_before_bootstrap,
        "replaced in the gate"
    );
    assert!(
        !test.actions().iter().any(|a| a.starts_with("bootstrap")),
        "{:?}",
        test.actions()
    );
}

// The same for the rollback's legacy bootstrap: a stop during its unloaded
// interval holds, and the record stays in StartLegacy (never incomplete).
#[tokio::test]
async fn a_cli_stop_during_the_rollbacks_unloaded_interval_holds() {
    let test = Test::new(Sim {
        new_start: StartReply::NoPid,
        stop_on_bootout: Some(Loaded::Bundle),
        ..Sim::default()
    });
    let error = test.run().await.unwrap_err();
    assert_eq!(error.reason(), Some("cli_stopped"));
    assert_eq!(
        &test.actions()[6..],
        ["disable:bundle", "bootout:bundle", "enable:old"]
    );
    assert_eq!(test.recorded(Phase::StartLegacy).service_attempt, None);
    fs::remove_file(stop_intent(&test)).unwrap();
    let error = test.run().await.unwrap_err();
    assert_eq!(error.reason(), Some("move_restored"));
    assert_eq!(
        test.actions().last().map(String::as_str),
        Some("bootstrap:old")
    );
    assert_eq!(test.fake.plist_program(), Path::new(FORMULA));
    assert!(test.fake.saved().is_none());
}

// Codex l2r1 #4: the fence is read only after earlier label changes
// settled. An `enable` that lands and exits during the settle check is
// then seen (the label reads enabled) and nothing is booted out.
#[tokio::test]
async fn a_late_enable_landing_during_the_settle_check_is_seen_before_bootout() {
    let test = Test::new(Sim {
        late_enable_on_probe: true,
        ..Sim::default()
    });
    let error = test.run().await.unwrap_err();
    let actions = test.actions();
    assert!(test.events().contains(&"late-enable".into()));
    // The old daemon keeps serving: unsealed, nothing unloaded, no record.
    assert_eq!(error.reason(), Some("move_restored"));
    assert_eq!(actions, ["drain:old", "seal:old", "disable:old", "unseal"]);
    assert!(test.fake.saved().is_none());
    assert!(
        !actions.iter().any(|a| a.starts_with("bootout:")),
        "booted out under a lifted fence: {actions:?} ({:?})",
        error.reason()
    );
}

#[tokio::test]
async fn preconditions_refuse_disabled_foreign_pid_old_feature_and_wrong_versions() {
    for (sim, reason) in [
        (
            Sim {
                disabled: true,
                ..Sim::default()
            },
            "agent_disabled",
        ),
        (
            Sim {
                init_socket_pid: Some(99),
                ..Sim::default()
            },
            "move_identity_changed",
        ),
        (
            Sim {
                feature: false,
                ..Sim::default()
            },
            "daemon_too_old",
        ),
        (
            Sim {
                bundle_version: "0.2.9",
                ..Sim::default()
            },
            "move_bundle_version",
        ),
        (
            Sim {
                legacy_version: "0.3.1",
                ..Sim::default()
            },
            "move_version_mismatch",
        ),
    ] {
        let test = Test::new(sim);
        assert_eq!(test.run().await.unwrap_err().reason(), Some(reason));
        assert!(test.actions().is_empty());
        assert!(test.fake.saved().is_none());
    }
}

#[tokio::test]
async fn legacy_status_without_identity_reports_missing_drain_feature_first() {
    let reply: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/legacy/daemon_status-c98794f.json"
    ))
    .unwrap();
    let test = Test::new(Sim {
        legacy_status: Some(reply["data"].clone()),
        ..Sim::default()
    });
    let err = test.run().await.unwrap_err();
    assert_eq!(err.code, Code::Unsupported.as_str());
    assert_eq!(err.reason(), Some("daemon_too_old"));
    assert!(test.actions().is_empty());
}

#[tokio::test]
async fn an_existing_drain_is_refused_before_saving_a_move() {
    let test = Test::new(Sim {
        lease: Some("other-operation".into()),
        ..Sim::default()
    });
    assert_eq!(test.run().await.unwrap_err().reason(), Some("draining"));
    assert!(test.actions().is_empty());
    assert!(!test.mover.has_pending_move().unwrap());
}

#[tokio::test]
async fn legacy_env_edits_and_unknown_keys_require_an_exact_review() {
    let test = Test::new(Sim::default());
    let mut old = test.fake.decode_plist(&test.legacy).unwrap();
    let PlistValue::Dictionary(env) = old.get_mut("EnvironmentVariables").unwrap() else {
        unreachable!()
    };
    env.insert("PATH".into(), PlistValue::String("/somewhere:/bin".into()));
    let unknown = PlistValue::Dictionary(Plist::from([(
        "data".into(),
        PlistValue::Other(vec![1, 2, 3]),
    )]));
    old.insert("Custom".into(), unknown.clone());
    old.insert(
        "StandardErrorPath".into(),
        PlistValue::String("/somewhere/log".into()),
    );
    old.insert(
        "Program".into(),
        PlistValue::String("/different/program".into()),
    );
    atomic_write(&test.mover.plist(), &test.fake.encode_plist(&old).unwrap()).unwrap();

    let error = test.run().await.unwrap_err();
    assert_eq!(error.reason(), Some("move_plist_decision"));
    assert_eq!(
        error.detail["carry_over"],
        json!(["Custom", "EnvironmentVariables.PATH"])
    );
    assert_eq!(
        error.detail["requires_review"],
        json!(["Program", "StandardErrorPath"])
    );
    assert!(test.actions().is_empty());
    let review = test.mover.review(None).await.unwrap().unwrap();

    old.insert("Custom".into(), PlistValue::Bool(true));
    atomic_write(&test.mover.plist(), &test.fake.encode_plist(&old).unwrap()).unwrap();
    let error = test
        .mover
        .run(None, Some(&review), &mut |_| {})
        .await
        .unwrap_err();
    assert_eq!(error.reason(), Some("move_plist_decision"));
    assert!(test.actions().is_empty());

    old.insert("Custom".into(), unknown.clone());
    atomic_write(&test.mover.plist(), &test.fake.encode_plist(&old).unwrap()).unwrap();
    test.mover
        .run(None, Some(&review), &mut |_| {})
        .await
        .unwrap();
    let installed = test
        .fake
        .decode_plist(&fs::read(test.mover.plist()).unwrap())
        .unwrap();
    let mut wanted = template(&test.mover.program());
    wanted.insert("Custom".into(), unknown);
    let PlistValue::Dictionary(env) = wanted.get_mut("EnvironmentVariables").unwrap() else {
        unreachable!()
    };
    env.insert("PATH".into(), PlistValue::String("/somewhere:/bin".into()));
    assert_eq!(installed, wanted);
}

#[tokio::test]
async fn program_missing_skips_old_render_and_drain_and_requires_schema_consent() {
    for schema in [None, Some(APP_SCHEMA - 1), Some(APP_SCHEMA)] {
        let test = Test::new(Sim {
            pid: None,
            missing: true,
            schema,
            ..Sim::default()
        });
        if schema != Some(APP_SCHEMA) {
            let error = test.run().await.unwrap_err();
            assert_eq!(error.reason(), Some("move_schema_ack_required"));
            assert_eq!(error.detail["from_schema"], json!(schema));
            assert_eq!(error.detail["to_schema"], APP_SCHEMA);
            assert!(test.fake.saved().is_none());
            assert!(test.actions().is_empty());
        }
        test.mover
            .run(Some(APP_SCHEMA), None, &mut |_| {})
            .await
            .unwrap();
        assert_eq!(
            test.actions(),
            [
                "disable:old",
                "bootout:old",
                "enable:bundle",
                "bootstrap:bundle"
            ]
        );
        let events = test.events();
        assert!(!events.contains(&format!("render:{FORMULA}")));
        assert!(!events.contains(&"status:old".into()));
        assert!(test.fake.time.load(Ordering::Relaxed) >= 2 + 2 * STEADY.as_secs());
    }
}

#[tokio::test]
async fn program_missing_refuses_older_schema_or_disabled_job_before_changes() {
    for (disabled, expected) in [(true, "agent_disabled"), (false, "move_schema_too_old")] {
        let test = Test::new(Sim {
            pid: None,
            missing: true,
            disabled,
            schema: Some(APP_SCHEMA + 1),
            ..Sim::default()
        });
        let error = test
            .mover
            .run(Some(APP_SCHEMA), None, &mut |_| {})
            .await
            .unwrap_err();
        assert_eq!(error.reason(), Some(expected));
        assert!(test.actions().is_empty());
    }
}

#[tokio::test]
async fn program_missing_checks_and_definite_failures_restore_enabled_without_daemon_status() {
    for (respawn_on_fence, primary_bootout, expected) in [
        (1, BootoutReply::Done, vec!["disable:old", "enable:old"]),
        (
            0,
            BootoutReply::Rejected,
            vec!["disable:old", "bootout:old", "enable:old"],
        ),
    ] {
        let test = Test::new(Sim {
            pid: None,
            missing: true,
            respawn_on_fence,
            primary_bootout,
            ..Sim::default()
        });
        let error = test.run().await.unwrap_err();
        assert_eq!(error.reason(), Some("move_incomplete"));
        assert_eq!(error.detail["retry_move"], true);
        assert_eq!(test.actions(), expected);
        assert!(!test.events().contains(&"status:old".into()));
        assert!(!test.mover.has_pending_move().unwrap());
        assert!(!test.fake.sim.lock().unwrap().disabled);
    }
}

#[tokio::test]
async fn program_missing_failed_bootstrap_keeps_bundle_plist_and_ends_incomplete() {
    let test = Test::new(Sim {
        pid: None,
        missing: true,
        new_start: StartReply::NoPid,
        ..Sim::default()
    });
    let error = test.run().await.unwrap_err();
    assert_eq!(error.reason(), Some("move_incomplete"));
    assert_eq!(test.fake.plist_program(), test.mover.program());
    assert_eq!(
        test.actions(),
        [
            "disable:old",
            "bootout:old",
            "enable:bundle",
            "bootstrap:bundle",
            "enable:bundle"
        ]
    );
    assert!(!test.events().iter().any(|e| e.starts_with("status:")));
    test.recorded(Phase::Incomplete);
}

#[tokio::test]
async fn identity_change_after_hold_restores_enabled_and_resumes_from_drain() {
    let test = Test::new(Sim {
        respawn_on_fence: 1,
        ..Sim::default()
    });
    let error = test.run().await.unwrap_err();
    assert_eq!(error.reason(), Some("move_identity_changed"));
    assert_eq!(
        test.actions(),
        ["drain:old", "seal:old", "disable:old", "enable:old"]
    );
    test.recorded(Phase::Drain);
    test.run().await.unwrap();
    assert_eq!(
        test.actions()
            .iter()
            .filter(|s| *s == "bootout:old")
            .count(),
        1
    );
}

#[tokio::test]
async fn explicit_bootout_failure_waits_and_unseals_the_original_daemon() {
    let test = Test::new(Sim {
        primary_bootout: BootoutReply::Rejected,
        ..Sim::default()
    });
    let error = test.run().await.unwrap_err();
    assert_eq!(error.reason(), Some("move_restored"));
    assert_eq!(
        test.actions(),
        [
            "drain:old",
            "seal:old",
            "disable:old",
            "bootout:old",
            "unseal",
            "enable:old",
        ]
    );
    assert_eq!(
        test.fake.time.load(Ordering::Relaxed),
        2 + TIMEOUT + STEADY.as_secs()
    );
    assert_eq!(test.fake.plist_program(), Path::new(FORMULA));
    assert!(test.fake.saved().is_none());
}

#[tokio::test]
async fn unknown_print_and_unfinished_child_both_preserve_the_fence_and_bootout_record() {
    for case in [
        BootoutReply::Timeout,
        BootoutReply::PrintFailed,
        BootoutReply::LoadedAfterSuccess,
    ] {
        let test = Test::new(Sim {
            primary_bootout: case,
            ..Sim::default()
        });
        let error = test.run().await.unwrap_err();
        assert_eq!(error.reason(), Some("move_incomplete"));
        assert!(error.detail["manual_steps"].as_array().unwrap().len() >= 3);
        assert!(test.fake.sim.lock().unwrap().disabled);
        assert_eq!(
            test.actions(),
            ["drain:old", "seal:old", "disable:old", "bootout:old"]
        );
        test.recorded(Phase::Bootout);
    }
}

fn attempted(pid: u32) -> Option<BootoutAttempt> {
    Some(BootoutAttempt {
        pid: Some(pid),
        exit_timeout_s: TIMEOUT,
        timeout_reported: true,
        child_failed: false,
    })
}

#[tokio::test]
async fn resumed_bootout_probes_first_never_reissues_and_swaps_when_unloaded() {
    for check_repair in [false, true] {
        let test = Test::new(Sim::default());
        test.interrupted(Phase::Bootout, attempted(10)).await;
        {
            let mut sim = test.fake.sim.lock().unwrap();
            sim.disabled = true;
            sim.loaded = Loaded::None;
            sim.pid = None;
        }
        if check_repair {
            test.mover.check_repair(&mut |_| {}).await.unwrap();
        } else {
            test.run().await.unwrap();
        }
        assert_eq!(test.events().first().unwrap(), "print:absent");
        assert_eq!(test.actions(), ["enable:bundle", "bootstrap:bundle"]);
    }
}

#[tokio::test]
async fn confirmed_repair_completes_a_bootout_journaled_before_submission() {
    let test = Test::new(Sim::default());
    interrupted_hold(&test).await;
    let mut record = test.recorded(Phase::SealedHold);
    record.bootout = attempted(10);
    test.mover.phase(&mut record, Phase::Bootout).unwrap();
    test.fake.time.fetch_add(1_800, Ordering::Relaxed);

    let error = test.run().await.unwrap_err();
    assert_eq!(error.reason(), Some("move_incomplete"));
    assert_eq!(error.detail["confirm_service_exit"], true);
    assert!(test.actions().is_empty());

    test.mover.check_repair(&mut |_| {}).await.unwrap();
    assert_eq!(
        test.actions(),
        ["bootout:old", "enable:bundle", "bootstrap:bundle"]
    );
    assert!(!test.mover.has_pending_move().unwrap());
}

#[tokio::test]
async fn bootout_repair_requires_the_disabled_label_and_the_exact_sealed_job() {
    let changes: [fn(&mut Sim); 5] = [
        |sim| sim.disabled = false,
        |sim| sim.pid = Some(11),
        |sim| sim.started += 1,
        |sim| sim.lease = Some("different-lease".into()),
        |sim| sim.sealed = false,
    ];
    for change in changes {
        let test = Test::new(Sim::default());
        interrupted_hold(&test).await;
        let mut record = test.recorded(Phase::SealedHold);
        record.bootout = attempted(10);
        test.mover.phase(&mut record, Phase::Bootout).unwrap();
        change(&mut test.fake.sim.lock().unwrap());

        let error = test.mover.check_repair(&mut |_| {}).await.unwrap_err();
        assert_eq!(error.reason(), Some("move_incomplete"));
        assert!(test.actions().is_empty());
        assert!(test.recorded(Phase::Bootout).bootout.is_some());
    }
}

#[tokio::test]
async fn confirmed_repair_completes_an_interrupted_rollback_bootout() {
    let test = Test::new(Sim {
        new_start: StartReply::WrongVersion,
        rollback_bootout: BootoutReply::Timeout,
        ..Sim::default()
    });
    assert_eq!(
        test.run().await.unwrap_err().reason(),
        Some("move_incomplete")
    );
    assert!(test.recorded(Phase::RollbackHold).bootout.is_some());
    test.fake.sim.lock().unwrap().rollback_bootout = BootoutReply::Done;
    let already_ran = test.actions().len();

    let result = test.mover.check_repair(&mut |_| {}).await;
    assert_eq!(result.unwrap_err().reason(), Some("move_restored"));
    assert_eq!(
        &test.actions()[already_ran..],
        ["bootout:bundle", "enable:old", "bootstrap:old"]
    );
    assert!(!test.mover.has_pending_move().unwrap());
}

#[tokio::test]
async fn missing_program_bootout_repair_rechecks_no_process_and_free_lock() {
    for (missing, stopped) in [(true, true), (false, true), (true, false)] {
        let test = Test::new(Sim {
            missing: true,
            pid: None,
            ..Sim::default()
        });
        let attempt = BootoutAttempt {
            pid: None,
            ..attempted(10).unwrap()
        };
        test.interrupted(Phase::Bootout, Some(attempt)).await;
        {
            let mut sim = test.fake.sim.lock().unwrap();
            sim.disabled = true;
            sim.missing = missing;
            sim.stopped = stopped;
        }
        let result = test.mover.check_repair(&mut |_| {}).await;
        if missing && stopped {
            result.unwrap();
            assert_eq!(
                test.actions(),
                ["bootout:old", "enable:bundle", "bootstrap:bundle"]
            );
        } else {
            assert_eq!(result.unwrap_err().reason(), Some("move_incomplete"));
            assert!(test.actions().is_empty());
            assert!(test.recorded(Phase::Bootout).bootout.is_some());
        }
    }
}

#[tokio::test]
async fn rollback_handles_new_daemon_with_pid_no_pid_and_unloaded() {
    for (reply, expected) in [
        (
            StartReply::WrongVersion,
            vec![
                "drain:bundle",
                "seal:bundle",
                "disable:bundle",
                "bootout:bundle",
                "enable:old",
                "bootstrap:old",
            ],
        ),
        (
            StartReply::NoPid,
            vec![
                "disable:bundle",
                "bootout:bundle",
                "enable:old",
                "bootstrap:old",
            ],
        ),
        (
            StartReply::Unloaded,
            vec!["disable:absent", "enable:old", "bootstrap:old"],
        ),
    ] {
        let test = Test::new(Sim {
            new_start: reply,
            ..Sim::default()
        });
        let error = test.run().await.unwrap_err();
        assert_eq!(error.reason(), Some("move_restored"));
        assert_eq!(&test.actions()[6..], expected);
        assert_eq!(test.fake.plist_program(), Path::new(FORMULA));
        assert!(test.fake.saved().is_none());
    }
}

#[tokio::test]
async fn rollback_pid_without_a_reply_is_never_booted_out() {
    for quits in [None, Some(5)] {
        let test = Test::new(Sim {
            new_start: StartReply::NoAnswer,
            bundle_pid_quits_at: quits,
            ..Sim::default()
        });
        let error = test.run().await.unwrap_err();
        let actions = test.actions();
        assert!(!actions.contains(&"bootout:bundle".into()));
        assert!(!actions.contains(&"drain:bundle".into()));
        if quits.is_some() {
            assert_eq!(error.reason(), Some("move_restored"));
            assert_eq!(
                &actions[6..],
                ["disable:absent", "enable:old", "bootstrap:old"]
            );
            assert!(test.fake.time.load(Ordering::Relaxed) >= 5);
        } else {
            assert_eq!(error.reason(), Some("move_incomplete"));
            assert_eq!(test.fake.time.load(Ordering::Relaxed), 2 + TIMEOUT);
            test.recorded(Phase::RollbackHold);
        }
    }
}

#[tokio::test]
async fn resumed_rollback_re_fences_an_unloaded_job_if_its_label_is_enabled() {
    for (attempt, disabled, expected) in [
        (attempted(20), true, vec!["enable:old", "bootstrap:old"]),
        (
            attempted(20),
            false,
            vec!["disable:absent", "enable:old", "bootstrap:old"],
        ),
        (
            None,
            false,
            vec!["disable:absent", "enable:old", "bootstrap:old"],
        ),
    ] {
        let test = Test::new(Sim::default());
        test.interrupted(Phase::RollbackHold, attempt).await;
        fs::rename(test.mover.staged(), test.mover.plist()).unwrap();
        {
            let mut sim = test.fake.sim.lock().unwrap();
            sim.loaded = Loaded::None;
            sim.pid = None;
            sim.disabled = disabled;
        }
        assert_eq!(
            test.run().await.unwrap_err().reason(),
            Some("move_restored")
        );
        assert_eq!(test.events().first().unwrap(), "print:absent");
        if !disabled {
            let events = test.events();
            let fence = events.iter().position(|e| e == "disable:absent").unwrap();
            assert_eq!(events[fence + 1], "print:absent");
        }
        assert_eq!(test.actions(), expected);
    }
}

#[tokio::test]
async fn rollback_retries_identity_change_once() {
    let test = Test::new(Sim::default());
    test.interrupted(Phase::RollbackHold, None).await;
    fs::rename(test.mover.staged(), test.mover.plist()).unwrap();
    {
        let mut sim = test.fake.sim.lock().unwrap();
        sim.loaded = Loaded::Bundle;
        sim.pid = Some(20);
        sim.respawn_on_fence = 2;
    }
    let error = test.run().await.unwrap_err();
    assert_eq!(error.reason(), Some("move_incomplete"));
    assert_eq!(
        test.actions(),
        [
            "drain:bundle",
            "seal:bundle",
            "disable:bundle",
            "enable:bundle",
            "drain:bundle",
            "seal:bundle",
            "disable:bundle",
            "enable:bundle",
        ]
    );
    assert!(test.recorded(Phase::Incomplete).rollback_retried);
}

#[tokio::test]
async fn failed_restore_keeps_the_fence_and_does_not_start_any_daemon() {
    let test = Test::new(Sim::default());
    test.interrupted(Phase::RollbackHold, None).await;
    fs::rename(test.mover.staged(), test.mover.plist()).unwrap();
    fs::remove_file(test.mover.backup()).unwrap();
    {
        let mut sim = test.fake.sim.lock().unwrap();
        sim.loaded = Loaded::None;
        sim.pid = None;
    }
    assert_eq!(
        test.run().await.unwrap_err().reason(),
        Some("move_incomplete")
    );
    assert_eq!(test.actions(), ["disable:absent"]);
    assert!(test.fake.sim.lock().unwrap().disabled);
    test.recorded(Phase::RestoreLegacy);
}

#[tokio::test]
async fn verify_rejects_wrong_answering_pid() {
    let wrong = Test::new(Sim {
        new_start: StartReply::WrongSocketPid,
        ..Sim::default()
    });
    let error = wrong.run().await.unwrap_err();
    assert_eq!(error.reason(), Some("move_incomplete"));
    assert!(!wrong.actions().contains(&"bootout:bundle".into()));
    assert!(
        wrong
            .recorded(Phase::RollbackHold)
            .failure
            .unwrap()
            .contains("answering daemon")
    );
}

/// mythos 14b: the permission prompt spends the verify budget. At its end
/// the Move is pending (record kept in `Verify`, no rollback); while the
/// prompt is open another click says so again; once access is allowed the
/// next click only re-verifies and finishes.
#[tokio::test]
async fn a_permission_wait_ends_the_move_as_pending_and_the_next_click_finishes() {
    let test = Test::new(Sim {
        tcc_for: 1_000,
        ..Sim::default()
    });
    let mut progress = Vec::new();
    test.mover
        .run(None, None, &mut |p| progress.push(p))
        .await
        .unwrap();
    assert!(progress.contains(&UpdateState::WaitingPermission));
    assert_eq!(progress.last(), Some(&UpdateState::PermissionPending));
    assert!(
        test.fake.time.load(Ordering::Relaxed) < 1_000,
        "never suspended"
    );
    let record = test.recorded(Phase::Verify);
    assert!(record.failure.is_none());
    let actions = test.actions();
    assert!(
        !actions
            .iter()
            .any(|a| a.contains("old") && a.starts_with("bootstrap"))
    );

    let mut again = Vec::new();
    test.mover
        .run(None, None, &mut |p| again.push(p))
        .await
        .unwrap();
    assert_eq!(again.last(), Some(&UpdateState::PermissionPending));
    test.recorded(Phase::Verify);
    assert_eq!(test.actions(), actions, "re-verify changes nothing");

    test.fake.time.fetch_add(1_000, Ordering::Relaxed);
    let mut last = Vec::new();
    test.mover
        .run(None, None, &mut |p| last.push(p))
        .await
        .unwrap();
    assert_eq!(last.last(), Some(&UpdateState::Done));
    assert!(!test.mover.has_pending_move().unwrap());
    assert_eq!(
        test.actions(),
        actions,
        "finishing changes nothing in launchd"
    );
}

#[tokio::test]
async fn verify_retries_a_transient_print_failure() {
    let test = Test::new(Sim {
        bundle_print_failures: 1,
        ..Sim::default()
    });
    test.run().await.unwrap();
    assert!(!test.mover.has_pending_move().unwrap());
    assert_eq!(
        test.actions(),
        [
            "drain:old",
            "seal:old",
            "disable:old",
            "bootout:old",
            "enable:bundle",
            "bootstrap:bundle"
        ]
    );
}

#[tokio::test]
async fn unknown_move_phase_or_pending_update_is_preserved() {
    for (doc, reason) in [
        (
            br#"{"move":{"phase":"future"}}"#.as_slice(),
            "move_record_unknown",
        ),
        (
            br#"{"txn":{"phase":"installing"}}"#.as_slice(),
            "update_in_progress",
        ),
    ] {
        let test = Test::new(Sim::default());
        atomic_write(&test.mover.journal(), doc).unwrap();
        assert_eq!(test.run().await.unwrap_err().reason(), Some(reason));
        assert_eq!(fs::read(test.mover.journal()).unwrap(), doc);
        assert!(test.events().is_empty());
    }
}

async fn interrupted_hold(test: &Test) {
    test.interrupted(Phase::SealedHold, None).await;
    let mut record = test.recorded(Phase::SealedHold);
    record.hold = Some(Hold {
        daemon: record.predecessor.clone().unwrap(),
        lease_id: "saved-hold".into(),
    });
    test.mover.save(Some(&record)).unwrap();
    let doc = test.mover.update_doc().unwrap();
    assert_eq!(doc["move"]["pid"], 10);
    assert_eq!(doc["move"]["lease_id"], "saved-hold");
    let mut sim = test.fake.sim.lock().unwrap();
    sim.disabled = true;
    sim.lease = Some("saved-hold".into());
    sim.sealed = true;
}

#[tokio::test]
async fn resume_reuses_the_saved_hold_but_refuses_a_recycled_pid() {
    let matching = Test::new(Sim::default());
    interrupted_hold(&matching).await;
    matching.fake.time.fetch_add(1_800, Ordering::Relaxed);
    matching.run().await.unwrap();
    assert_eq!(
        matching.actions(),
        [
            "disable:old",
            "bootout:old",
            "enable:bundle",
            "bootstrap:bundle",
        ]
    );

    let restarted = Test::new(Sim::default());
    interrupted_hold(&restarted).await;
    {
        let mut sim = restarted.fake.sim.lock().unwrap();
        sim.started += 1;
        sim.sealed = false;
        sim.lease = None;
    }
    assert_eq!(
        restarted.run().await.unwrap_err().reason(),
        Some("move_identity_changed")
    );
    restarted.recorded(Phase::Drain);
    assert_eq!(restarted.actions(), ["enable:old"]);
}

#[tokio::test]
async fn cancel_unseals_the_saved_hold_but_refuses_an_outstanding_bootout() {
    let safe = Test::new(Sim::default());
    interrupted_hold(&safe).await;
    let mut progress = Vec::new();
    assert!(safe.mover.has_pending_move().unwrap());
    safe.mover
        .cancel_pending(&mut |state| progress.push(state))
        .await
        .unwrap();
    assert_eq!(progress.last(), Some(&UpdateState::Cancelled));
    assert_eq!(safe.actions(), ["unseal", "enable:old"]);
    assert!(!safe.mover.has_pending_move().unwrap());

    let unsafe_to_cancel = Test::new(Sim::default());
    unsafe_to_cancel
        .interrupted(Phase::Bootout, attempted(10))
        .await;
    let error = unsafe_to_cancel
        .mover
        .cancel_pending(&mut |_| {})
        .await
        .unwrap_err();
    assert_eq!(error.reason(), Some("move_cancel_blocked"));
    assert!(unsafe_to_cancel.actions().is_empty());
}

#[tokio::test]
async fn a_replaced_bundle_is_not_started_using_saved_move_consent() {
    let test = Test::new(Sim {
        bundle_version_on_fence: Some("0.2.9"),
        ..Sim::default()
    });
    assert_eq!(
        test.run().await.unwrap_err().reason(),
        Some("move_restored")
    );
    assert_eq!(
        test.actions(),
        [
            "drain:old",
            "seal:old",
            "disable:old",
            "bootout:old",
            "disable:absent",
            "enable:old",
            "bootstrap:old",
        ]
    );
}

#[tokio::test]
async fn rollback_preserves_a_plist_edit_made_after_backup() {
    let test = Test::new(Sim::default());
    let mut plist = test.fake.decode_plist(&test.legacy).unwrap();
    plist.insert(
        "StandardErrorPath".into(),
        PlistValue::String("/tmp/edited.log".into()),
    );
    let edited = test.fake.encode_plist(&plist).unwrap();
    let error = test
        .mover
        .run(None, None, &mut |state| {
            if state == UpdateState::Stopping {
                atomic_write(&test.mover.plist(), &edited).unwrap();
            }
        })
        .await
        .unwrap_err();
    assert_eq!(error.reason(), Some("move_incomplete"));
    assert_eq!(fs::read(test.mover.plist()).unwrap(), edited);
    assert_eq!(fs::read(test.mover.backup()).unwrap(), test.legacy);
    let steps = error.detail["manual_steps"].to_string();
    assert!(steps.contains("Preserve your edited LaunchAgent"));
    assert!(steps.contains("Compare it with the saved original"));
    assert!(!steps.contains("plutil -lint"));
    assert!(!steps.contains("launchctl enable"));
    assert!(!steps.contains("bootstrap"));
    assert_eq!(
        test.actions(),
        [
            "drain:old",
            "seal:old",
            "disable:old",
            "bootout:old",
            "disable:absent"
        ]
    );
    test.recorded(Phase::RestoreLegacy);

    // The operator started the expected formula with their corrected plist.
    {
        let mut sim = test.fake.sim.lock().unwrap();
        sim.loaded = Loaded::Legacy;
        sim.disabled = false;
        sim.pid = Some(30);
        sim.lease = Some("another-operation".into());
        sim.sealed = true;
    }
    assert_eq!(
        test.mover
            .check_repair(&mut |_| {})
            .await
            .unwrap_err()
            .reason(),
        Some("move_incomplete")
    );
    assert!(test.mover.has_pending_move().unwrap());
    {
        let mut sim = test.fake.sim.lock().unwrap();
        sim.lease = None;
        sim.sealed = false;
    }
    let mut progress = Vec::new();
    test.mover
        .check_repair(&mut |state| progress.push(state))
        .await
        .unwrap();
    assert_eq!(
        progress,
        [UpdateState::Restored {
            from: VERSION.into()
        }]
    );
    assert!(!test.mover.has_pending_move().unwrap());
    assert_eq!(fs::read(test.mover.plist()).unwrap(), edited);
}

#[tokio::test]
async fn resumed_start_refuses_both_an_edited_replacement_and_a_legacy_program_override() {
    for phase in [Phase::Start, Phase::StartLegacy] {
        let test = Test::new(Sim::default());
        test.interrupted(phase, None).await;
        let bundle = phase == Phase::Start;
        let mut plist = if bundle {
            template(&test.mover.program())
        } else {
            test.fake.decode_plist(&test.legacy).unwrap()
        };
        plist.insert(
            "Program".into(),
            PlistValue::String("/unexpected/executable".into()),
        );
        let bytes = test.fake.encode_plist(&plist).unwrap();
        if !bundle {
            atomic_write(&test.mover.backup(), &bytes).unwrap();
        }
        atomic_write(&test.mover.plist(), &bytes).unwrap();
        {
            let mut sim = test.fake.sim.lock().unwrap();
            sim.loaded = Loaded::None;
            sim.pid = None;
            sim.disabled = true;
        }
        assert_eq!(
            test.run().await.unwrap_err().reason(),
            Some("move_incomplete")
        );
        assert!(
            test.actions()
                .iter()
                .all(|action| !action.starts_with("enable:") && !action.starts_with("bootstrap:"))
        );
        assert_eq!(fs::read(test.mover.plist()).unwrap(), bytes);
    }
}

#[tokio::test]
async fn timed_out_disable_keeps_the_hold_and_cannot_race_an_enable() {
    let test = Test::new(Sim {
        disable_times_out: true,
        ..Sim::default()
    });
    let error = test.run().await.unwrap_err();
    assert_eq!(error.reason(), Some("move_incomplete"));
    assert_eq!(error.detail["confirm_service_exit"], true);
    assert_eq!(
        test.recorded(Phase::SealedHold).service_attempt,
        Some(ServiceAttempt::Disable)
    );
    assert_eq!(test.actions(), ["drain:old", "seal:old", "disable:old"]);
    assert_eq!(
        test.run().await.unwrap_err().reason(),
        Some("move_incomplete")
    );
    assert_eq!(test.actions(), ["drain:old", "seal:old", "disable:old"]);
    {
        let mut sim = test.fake.sim.lock().unwrap();
        assert!(sim.sealed);
        assert!(!sim.disabled);
        sim.disabled = true; // The earlier child completed after its wrapper timed out.
    }
    assert_eq!(
        test.mover
            .check_repair(&mut |_| {})
            .await
            .unwrap_err()
            .reason(),
        Some("move_restored")
    );
    assert_eq!(&test.actions()[3..], ["unseal", "enable:old"]);
    assert!(!test.mover.has_pending_move().unwrap());
}

#[tokio::test]
async fn rollback_resume_releases_its_hold_when_the_formula_disappears() {
    let test = Test::new(Sim::default());
    test.interrupted(Phase::RollbackHold, None).await;
    fs::rename(test.mover.staged(), test.mover.plist()).unwrap();
    let mut record = test.recorded(Phase::RollbackHold);
    record.hold = Some(Hold {
        daemon: DaemonIdentity {
            pid: 20,
            started: SystemTime::UNIX_EPOCH + Duration::from_secs(20),
            version: VERSION.into(),
        },
        lease_id: "rollback-hold".into(),
    });
    test.mover.save(Some(&record)).unwrap();
    {
        let mut sim = test.fake.sim.lock().unwrap();
        sim.loaded = Loaded::Bundle;
        sim.pid = Some(20);
        sim.started = 20;
        sim.lease = Some("rollback-hold".into());
        sim.sealed = true;
        sim.disabled = true;
        sim.missing = true;
    }
    assert_eq!(
        test.run().await.unwrap_err().reason(),
        Some("move_incomplete")
    );
    assert_eq!(test.actions(), ["unseal", "enable:bundle"]);
    assert!(test.recorded(Phase::Incomplete).hold.is_none());
    assert_eq!(test.fake.plist_program(), test.mover.program());
}

#[tokio::test]
async fn rollback_fence_repair_releases_a_hold_only_after_the_disable_is_resolved() {
    let test = Test::new(Sim::default());
    test.interrupted(Phase::RollbackHold, None).await;
    fs::rename(test.mover.staged(), test.mover.plist()).unwrap();
    let mut record = test.recorded(Phase::RollbackHold);
    record.service_attempt = Some(ServiceAttempt::Disable);
    record.hold = Some(Hold {
        daemon: DaemonIdentity {
            pid: 20,
            started: SystemTime::UNIX_EPOCH + Duration::from_secs(20),
            version: VERSION.into(),
        },
        lease_id: "rollback-hold".into(),
    });
    test.mover.save(Some(&record)).unwrap();
    {
        let mut sim = test.fake.sim.lock().unwrap();
        sim.loaded = Loaded::Bundle;
        sim.pid = Some(20);
        sim.started = 20;
        sim.lease = Some("rollback-hold".into());
        sim.sealed = true;
    }
    let error = test.run().await.unwrap_err();
    assert_eq!(error.detail["confirm_service_exit"], true);
    assert!(test.actions().is_empty());
    test.fake.sim.lock().unwrap().disabled = true;
    let error = test.mover.check_repair(&mut |_| {}).await.unwrap_err();
    assert_eq!(error.reason(), Some("move_incomplete"));
    assert_eq!(error.detail["confirm_service_exit"], false);
    assert_eq!(test.actions(), ["unseal", "enable:bundle"]);
    test.mover.check_repair(&mut |_| {}).await.unwrap();
    assert!(!test.mover.has_pending_move().unwrap());
}

#[tokio::test]
async fn resumed_mismatched_rollback_hold_cannot_spend_a_second_retry() {
    let test = Test::new(Sim::default());
    test.interrupted(Phase::RollbackHold, None).await;
    fs::rename(test.mover.staged(), test.mover.plist()).unwrap();
    let mut record = test.recorded(Phase::RollbackHold);
    record.rollback_retried = true;
    record.hold = Some(Hold {
        daemon: record.predecessor.clone().unwrap(),
        lease_id: "old-hold".into(),
    });
    test.mover.save(Some(&record)).unwrap();
    {
        let mut sim = test.fake.sim.lock().unwrap();
        sim.loaded = Loaded::Bundle;
        sim.pid = Some(20);
    }
    assert_eq!(
        test.run().await.unwrap_err().reason(),
        Some("move_incomplete")
    );
    assert_eq!(test.actions(), ["enable:bundle"]);
    assert!(test.recorded(Phase::Incomplete).rollback_retried);
}

#[tokio::test]
async fn repair_retries_a_rollback_enable_interrupted_before_submission() {
    let test = Test::new(Sim::default());
    test.interrupted(Phase::RollbackHold, None).await;
    fs::rename(test.mover.staged(), test.mover.plist()).unwrap();
    let mut record = test.recorded(Phase::RollbackHold);
    record.service_attempt = Some(ServiceAttempt::Enable);
    record.hold = Some(Hold {
        daemon: DaemonIdentity {
            pid: 20,
            started: SystemTime::UNIX_EPOCH + Duration::from_secs(20),
            version: VERSION.into(),
        },
        lease_id: "lost-rollback-hold".into(),
    });
    test.mover.save(Some(&record)).unwrap();
    {
        let mut sim = test.fake.sim.lock().unwrap();
        sim.loaded = Loaded::Bundle;
        sim.disabled = true;
        sim.pid = Some(21);
        sim.started = 21;
    }

    let error = test.run().await.unwrap_err();
    assert_eq!(error.reason(), Some("move_incomplete"));
    assert_eq!(error.detail["confirm_service_exit"], true);
    assert!(
        error.detail["manual_steps"]
            .to_string()
            .contains("choose Check repair to reconcile")
    );
    assert!(test.actions().is_empty());

    let error = test
        .mover
        .check_repair(&mut |state| {
            if state == UpdateState::Stopping {
                assert!(test.recorded(Phase::RollbackHold).rollback_retried);
            }
        })
        .await
        .unwrap_err();
    assert_eq!(error.reason(), Some("move_restored"));
    assert_eq!(
        test.actions(),
        [
            "enable:bundle",
            "drain:bundle",
            "seal:bundle",
            "disable:bundle",
            "bootout:bundle",
            "enable:old",
            "bootstrap:old",
        ]
    );
    assert!(!test.fake.sim.lock().unwrap().disabled);
    assert!(!test.mover.has_pending_move().unwrap());
}

#[tokio::test]
async fn no_pid_rollback_repair_enables_before_draining_and_consumes_the_retry() {
    let test = Test::new(Sim::default());
    test.interrupted(Phase::RollbackHold, None).await;
    fs::rename(test.mover.staged(), test.mover.plist()).unwrap();
    let mut record = test.recorded(Phase::RollbackHold);
    record.service_attempt = Some(ServiceAttempt::Enable);
    assert!(record.hold.is_none());
    test.mover.save(Some(&record)).unwrap();
    {
        let mut sim = test.fake.sim.lock().unwrap();
        sim.loaded = Loaded::Bundle;
        sim.disabled = true;
        sim.pid = Some(21);
        sim.started = 21;
        sim.respawn_on_fence = 1;
    }

    let error = test
        .mover
        .check_repair(&mut |state| {
            if matches!(state, UpdateState::Draining { .. }) {
                assert!(test.recorded(Phase::RollbackHold).rollback_retried);
                assert!(!test.fake.sim.lock().unwrap().disabled);
            }
        })
        .await
        .unwrap_err();
    assert_eq!(error.reason(), Some("move_incomplete"));
    assert_eq!(
        test.actions(),
        [
            "enable:bundle",
            "drain:bundle",
            "seal:bundle",
            "disable:bundle",
            "enable:bundle"
        ]
    );
    assert!(test.recorded(Phase::Incomplete).rollback_retried);
}

#[tokio::test]
async fn resumes_unissued_starts_only_after_resolving_any_outstanding_bootstrap() {
    for (phase, expected) in [
        (Phase::Start, ["enable:bundle", "bootstrap:bundle"]),
        (Phase::StartLegacy, ["enable:old", "bootstrap:old"]),
    ] {
        for uncertain in [false, true] {
            let test = Test::new(Sim::default());
            test.interrupted(phase, None).await;
            if phase == Phase::Start {
                fs::rename(test.mover.staged(), test.mover.plist()).unwrap();
            }
            {
                let mut sim = test.fake.sim.lock().unwrap();
                sim.loaded = Loaded::None;
                sim.pid = None;
                sim.disabled = true;
            }
            let result = if uncertain {
                let mut record = test.recorded(phase);
                record.service_attempt = Some(ServiceAttempt::Bootstrap);
                test.mover.save(Some(&record)).unwrap();
                assert_eq!(
                    test.run().await.unwrap_err().reason(),
                    Some("move_incomplete")
                );
                assert!(test.actions().is_empty());
                test.mover.check_repair(&mut |_| {}).await
            } else {
                test.run().await
            };
            if phase == Phase::Start {
                result.unwrap();
            } else {
                assert_eq!(result.unwrap_err().reason(), Some("move_restored"));
            }
            assert_eq!(test.actions(), expected);
            assert!(!test.mover.has_pending_move().unwrap());
        }
    }
}

#[tokio::test]
async fn interrupted_enable_recovers_the_loaded_formula_only_with_the_saved_plist() {
    for plist_edited in [false, true] {
        let test = Test::new(Sim::default());
        test.interrupted(Phase::StartLegacy, None).await;
        let mut record = test.recorded(Phase::StartLegacy);
        record.service_attempt = Some(ServiceAttempt::Enable);
        test.mover.save(Some(&record)).unwrap();
        test.fake.sim.lock().unwrap().disabled = true;
        if plist_edited {
            let mut plist = template(Path::new(FORMULA));
            plist.insert(
                "ProcessType".into(),
                PlistValue::String("Interactive".into()),
            );
            atomic_write(
                &test.mover.plist(),
                &test.fake.encode_plist(&plist).unwrap(),
            )
            .unwrap();
        }
        assert_eq!(
            test.run().await.unwrap_err().reason(),
            Some("move_incomplete")
        );
        assert!(test.actions().is_empty());

        let error = test.mover.check_repair(&mut |_| {}).await.unwrap_err();
        if plist_edited {
            assert_eq!(error.reason(), Some("move_incomplete"));
            assert!(test.actions().is_empty());
            assert!(test.mover.has_pending_move().unwrap());
        } else {
            assert_eq!(error.reason(), Some("move_restored"));
            assert_eq!(test.actions(), ["enable:old"]);
            assert!(!test.fake.sim.lock().unwrap().disabled);
            assert!(!test.mover.has_pending_move().unwrap());
        }
    }
}

#[tokio::test]
async fn interrupted_bootstrap_with_a_loaded_but_failed_bundle_rolls_back() {
    let test = Test::new(Sim::default());
    test.interrupted(Phase::Start, None).await;
    fs::rename(test.mover.staged(), test.mover.plist()).unwrap();
    let mut record = test.recorded(Phase::Start);
    record.service_attempt = Some(ServiceAttempt::Bootstrap);
    test.mover.save(Some(&record)).unwrap();
    {
        let mut sim = test.fake.sim.lock().unwrap();
        sim.loaded = Loaded::Bundle;
        sim.pid = Some(20);
        sim.new_start = StartReply::WrongVersion;
    }

    let error = test.mover.check_repair(&mut |_| {}).await.unwrap_err();
    assert_eq!(error.reason(), Some("move_restored"));
    assert_eq!(
        test.actions(),
        [
            "drain:bundle",
            "seal:bundle",
            "disable:bundle",
            "bootout:bundle",
            "enable:old",
            "bootstrap:old"
        ]
    );
    assert!(!test.mover.has_pending_move().unwrap());
}

#[tokio::test]
async fn interrupted_enable_of_the_missing_formula_restores_enabled_and_allows_retry() {
    let test = Test::new(Sim {
        missing: true,
        pid: None,
        ..Sim::default()
    });
    test.interrupted(Phase::RestoreMissing, None).await;
    let mut record = test.recorded(Phase::RestoreMissing);
    record.service_attempt = Some(ServiceAttempt::Enable);
    test.mover.save(Some(&record)).unwrap();
    test.fake.sim.lock().unwrap().disabled = true;

    let error = test.mover.check_repair(&mut |_| {}).await.unwrap_err();
    assert_eq!(error.reason(), Some("move_incomplete"));
    assert_eq!(error.detail["retry_move"], true);
    assert_eq!(test.actions(), ["enable:old"]);
    assert!(!test.mover.has_pending_move().unwrap());
}

#[tokio::test]
async fn ordinary_legacy_repair_still_requires_the_saved_version() {
    let test = Test::new(Sim::default());
    test.interrupted(Phase::VerifyLegacy, None).await;
    test.fake.sim.lock().unwrap().legacy_version = "0.4.0";
    assert_eq!(
        test.mover
            .check_repair(&mut |_| {})
            .await
            .unwrap_err()
            .reason(),
        Some("move_incomplete")
    );
    test.recorded(Phase::VerifyLegacy);
    assert!(test.actions().is_empty());
}

#[tokio::test]
async fn a_failed_intent_save_submits_no_service_call_and_restores_in_memory_state() {
    let test = Test::new(Sim::default());
    interrupted_hold(&test).await;
    let mut record = test.recorded(Phase::SealedHold);
    atomic_write(&test.mover.journal(), b"{").unwrap();

    assert!(test.mover.disable(&mut record).await.is_err());
    assert!(record.service_attempt.is_none());
    let mut job = test.mover.job().await.unwrap().unwrap();
    job.exit_timeout += STEADY;
    assert!(
        test.mover
            .begin_bootout(&mut record, &job, false)
            .await
            .is_err()
    );
    assert_eq!(record.phase, Phase::SealedHold);
    assert_eq!(record.exit_timeout_s, TIMEOUT);
    assert!(record.bootout.is_none());
    assert!(test.actions().is_empty());
}

#[tokio::test]
async fn active_drain_consumes_cancel_without_waiting_for_the_daemon_to_be_idle() {
    let test = Test::new(Sim {
        busy_until: 120,
        ..Sim::default()
    });
    let cancel = AtomicBool::new(false);
    let mut progress = Vec::new();
    test.mover
        .run_cancellable(
            None,
            None,
            &|| cancel.load(Ordering::Relaxed),
            &mut |state| {
                if matches!(state, UpdateState::Draining { .. }) {
                    cancel.store(true, Ordering::Relaxed);
                }
                progress.push(state);
            },
        )
        .await
        .unwrap();
    assert_eq!(progress.last(), Some(&UpdateState::Cancelled));
    assert_eq!(test.actions(), ["drain:old", "unseal"]);
    assert!(!test.fake.sim.lock().unwrap().disabled);
    assert!(test.fake.time.load(Ordering::Relaxed) < 120);
    assert!(!test.mover.has_pending_move().unwrap());
}

#[tokio::test]
async fn move_draining_progress_uses_seal_check() {
    let test = Test::new(Sim {
        busy_until: 35,
        seal_check: true,
        ..Sim::default()
    });
    let mut progress = Vec::new();
    test.mover
        .run(None, None, &mut |p| progress.push(p))
        .await
        .unwrap();
    let draining: Vec<_> = progress
        .iter()
        .filter_map(|p| match p {
            UpdateState::Draining {
                inflight,
                blockers,
                hidden,
                ..
            } => Some((inflight.len(), blockers.clone(), *hidden)),
            _ => None,
        })
        .collect();
    assert!(!draining.is_empty());
    for (inflight, blockers, hidden) in draining {
        assert_eq!((inflight, blockers.len(), hidden), (0, 1, false));
        assert_eq!(blockers[0]["name"], "du_scan");
    }
    assert_eq!(progress.last(), Some(&UpdateState::Done));
}

#[tokio::test]
async fn move_soft_phase_waits_without_a_lease_then_holds() {
    let test = Test::new(Sim {
        busy_until: 5,
        seal_check: true,
        prepare_feature: true,
        ..Sim::default()
    });
    let mut progress = Vec::new();
    test.mover
        .run(None, None, &mut |p| progress.push(p))
        .await
        .unwrap();
    assert_eq!(progress.last(), Some(&UpdateState::Done));
    let events = test.fake.sim.lock().unwrap().events.clone();
    let at = |e: &str| events.iter().position(|x| x == e);
    let soft = at("soft_on").expect("soft phase");
    let drain = at("drain:old").expect("lease taken");
    assert!(soft < drain, "{events:?}");
    assert!(at("soft_off").is_none(), "the hold ends it: {events:?}");
    assert!(
        progress
            .iter()
            .any(|p| matches!(p, UpdateState::Draining { .. }))
    );
}

#[tokio::test]
async fn move_soft_phase_has_no_ceiling_and_takes_the_lease_once_quiet() {
    let test = Test::new(Sim {
        busy_until: 400,
        busy_started: None,
        seal_check: true,
        prepare_feature: true,
        ..Sim::default()
    });
    let mut progress = Vec::new();
    test.mover
        .run(None, None, &mut |p| progress.push(p))
        .await
        .unwrap();
    assert_eq!(progress.last(), Some(&UpdateState::Done));
    let events = test.fake.sim.lock().unwrap().events.clone();
    let at = |e: &str| events.iter().position(|x| x == e);
    let soft = at("soft_on").expect("soft phase");
    let drain = at("drain:old").expect("lease taken once quiet");
    assert!(soft < drain, "{events:?}");
    assert!(
        progress
            .iter()
            .any(|p| matches!(p, UpdateState::Draining { waited_s, .. } if *waited_s >= 300)),
        "the wait ran past 3 minutes: {progress:?}"
    );
}

#[tokio::test]
async fn move_precheck_busy_saves_no_hold() {
    let test = Test::new(Sim {
        busy_until: 10_000,
        busy_started: Some(0),
        ..Sim::default()
    });
    test.fake.time.store(100, Ordering::Relaxed);
    let mut progress = Vec::new();
    let error = test
        .mover
        .run(None, None, &mut |p| progress.push(p))
        .await
        .unwrap_err();
    assert_eq!(error.reason(), Some("move_restored"));
    assert_eq!(error.detail["drain"]["reason"], "move_daemon_busy");
    assert_eq!(
        error.detail["drain"]["blockers"].as_array().unwrap().len(),
        2
    );
    // No lease, no seal, no journal left behind, and the legacy daemon serves.
    assert!(test.actions().is_empty(), "{:?}", test.events());
    assert!(
        !test
            .events()
            .iter()
            .any(|e| e.starts_with("drain:") || e == "unseal")
    );
    assert!(!test.mover.has_pending_move().unwrap());
    assert!(
        !progress
            .iter()
            .any(|p| matches!(p, UpdateState::Draining { .. }))
    );
}

#[tokio::test]
async fn move_drain_timeout_releases_hold_and_restores_legacy() {
    let test = Test::new(Sim {
        busy_until: 10_000,
        ..Sim::default()
    });
    let mut progress = Vec::new();
    let error = test
        .mover
        .run(None, None, &mut |p| progress.push(p))
        .await
        .unwrap_err();
    assert_eq!(error.reason(), Some("move_restored"), "{error:?}");
    assert_eq!(error.detail["drain"]["reason"], "move_drain_timeout");
    assert_eq!(
        error.detail["drain"]["blockers"].as_array().unwrap().len(),
        2
    );
    assert!(test.events().iter().any(|e| e == "drain:old"));
    assert!(
        test.events().iter().any(|e| e == "unseal"),
        "the lease is released"
    );
    assert!(!test.events().iter().any(|e| e.starts_with("seal:")));
    assert!(!test.fake.sim.lock().unwrap().disabled);
    assert!(!test.mover.has_pending_move().unwrap());
    assert!(
        progress
            .iter()
            .any(|p| matches!(p, UpdateState::Draining { waited_s, .. } if *waited_s >= 175))
    );
    let waited = test.fake.time.load(Ordering::Relaxed);
    assert!((180..200).contains(&waited), "waited until {waited}");
}

#[tokio::test]
async fn resumed_move_restarts_drain_timer() {
    let test = Test::new(Sim::default());
    test.interrupted(Phase::Drain, None).await;
    let mut record = test.recorded(Phase::Drain);
    record.hold = Some(Hold {
        daemon: record.predecessor.clone().unwrap(),
        lease_id: "saved-hold".into(),
    });
    test.mover.save(Some(&record)).unwrap();
    {
        let mut sim = test.fake.sim.lock().unwrap();
        sim.lease = Some("saved-hold".into());
        sim.busy_until = 100_000;
    }
    // The move began long ago; only the time since this run counts.
    test.fake.time.fetch_add(5_000, Ordering::Relaxed);
    let before = test.fake.time.load(Ordering::Relaxed);
    let error = test.run().await.unwrap_err();
    assert_eq!(error.reason(), Some("move_restored"), "{error:?}");
    let waited = test.fake.time.load(Ordering::Relaxed) - before;
    assert!((180..200).contains(&waited), "waited {waited}");
    assert!(test.events().iter().any(|e| e == "unseal"));
}

#[tokio::test]
async fn rollback_drain_does_not_release_on_timeout() {
    let test = Test::new(Sim::default());
    test.interrupted(Phase::RollbackHold, None).await;
    fs::rename(test.mover.staged(), test.mover.plist()).unwrap();
    let mut record = test.recorded(Phase::RollbackHold);
    record.service_attempt = Some(ServiceAttempt::Enable);
    test.mover.save(Some(&record)).unwrap();
    {
        let mut sim = test.fake.sim.lock().unwrap();
        sim.loaded = Loaded::Bundle;
        sim.disabled = true;
        sim.pid = Some(21);
        sim.started = 21;
        sim.busy_until = 600;
    }
    let mut progress = Vec::new();
    let _ = test.mover.check_repair(&mut |p| progress.push(p)).await;
    let events = test.events();
    let seal = events.iter().position(|e| e.starts_with("seal:"));
    let unseal = events.iter().position(|e| e == "unseal");
    assert!(
        seal.is_some(),
        "rollback waited out the busy work and sealed: {events:?}"
    );
    assert!(
        unseal.is_none_or(|u| Some(u) > seal),
        "never released before the seal: {events:?}"
    );
    assert!(test.fake.time.load(Ordering::Relaxed) >= 600);
    assert!(
        progress
            .iter()
            .any(|p| matches!(p, UpdateState::Draining { waited_s, .. } if *waited_s >= 180))
    );
}

#[tokio::test]
async fn missing_program_reappearing_before_disable_clears_the_no_change_move() {
    let test = Test::new(Sim {
        pid: None,
        missing: true,
        ..Sim::default()
    });
    test.interrupted(Phase::Drain, None).await;
    {
        let mut sim = test.fake.sim.lock().unwrap();
        sim.missing = false;
        sim.pid = Some(10);
    }
    let error = test.run().await.unwrap_err();
    assert_eq!(error.reason(), Some("move_incomplete"));
    assert_eq!(error.detail["retry_move"], true);
    assert!(!test.mover.has_pending_move().unwrap());
    assert!(test.actions().is_empty());
    test.run().await.unwrap();
}

#[tokio::test]
async fn schema_refusal_after_unload_is_saved_and_never_advises_bootstrapping() {
    let test = Test::new(Sim {
        pid: None,
        missing: true,
        ..Sim::default()
    });
    let error = test
        .mover
        .run(None, None, &mut |state| {
            if state == UpdateState::Stopping {
                test.fake.sim.lock().unwrap().schema = Some(APP_SCHEMA + 1);
            }
        })
        .await
        .unwrap_err();
    assert_eq!(error.reason(), Some("move_incomplete"));
    assert_eq!(
        test.recorded(Phase::Incomplete)
            .schema_block
            .unwrap()
            .reason(),
        Some("move_schema_too_old")
    );
    let steps = error.detail["manual_steps"].to_string();
    assert!(steps.contains("Keep the original LaunchAgent"));
    assert!(!steps.contains("bootstrap"));
    assert_eq!(test.actions(), ["disable:old", "bootout:old", "enable:old"]);
    assert_eq!(fs::read(test.mover.plist()).unwrap(), test.legacy);

    // Even an answering job cannot clear the saved refusal for this bundle.
    fs::rename(test.mover.staged(), test.mover.plist()).unwrap();
    {
        let mut sim = test.fake.sim.lock().unwrap();
        sim.loaded = Loaded::Bundle;
        sim.pid = Some(20);
    }
    assert_eq!(
        test.mover
            .check_repair(&mut |_| {})
            .await
            .unwrap_err()
            .reason(),
        Some("move_incomplete")
    );
    assert!(test.mover.has_pending_move().unwrap());

    // An operator can restore a compatible formula at the saved executable.
    atomic_write(&test.mover.plist(), &test.legacy).unwrap();
    {
        let mut sim = test.fake.sim.lock().unwrap();
        sim.loaded = Loaded::Legacy;
        sim.missing = false;
        sim.pid = Some(30);
        sim.legacy_version = "0.4.0";
        sim.init_socket_pid = Some(99);
    }
    assert_eq!(
        test.mover
            .check_repair(&mut |_| {})
            .await
            .unwrap_err()
            .reason(),
        Some("move_incomplete")
    );
    {
        let mut sim = test.fake.sim.lock().unwrap();
        sim.init_socket_pid = None;
        sim.lease = Some("other-operation".into());
    }
    assert_eq!(
        test.mover
            .check_repair(&mut |_| {})
            .await
            .unwrap_err()
            .reason(),
        Some("move_incomplete")
    );
    {
        let mut sim = test.fake.sim.lock().unwrap();
        sim.lease = None;
        sim.live_schema = None;
    }
    assert_eq!(
        test.mover
            .check_repair(&mut |_| {})
            .await
            .unwrap_err()
            .reason(),
        Some("move_incomplete")
    );
    test.fake.sim.lock().unwrap().live_schema = Some(APP_SCHEMA);
    assert_eq!(
        test.mover
            .check_repair(&mut |_| {})
            .await
            .unwrap_err()
            .reason(),
        Some("move_incomplete")
    );
    test.fake.sim.lock().unwrap().live_schema = Some(APP_SCHEMA + 1);
    let mut progress = Vec::new();
    test.mover
        .check_repair(&mut |state| progress.push(state))
        .await
        .unwrap();
    assert_eq!(
        progress.last(),
        Some(&UpdateState::Restored {
            from: "0.4.0".into()
        })
    );
    assert_eq!(test.actions(), ["disable:old", "bootout:old", "enable:old"]);
    assert!(!test.mover.has_pending_move().unwrap());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn move_then_update_uses_the_same_plist_and_journal() {
    let test = Test::new(Sim::default());
    let journal = test.mover.journal();
    // Keep the production cache writer active while the Move and install
    // coordinators use the same document. Writes must never replace the roots
    // owned by the other coordinator.
    let cache_path = journal.clone();
    let writer = std::thread::spawn(move || {
        for _ in 0..64 {
            super::super::cache::write_automatic(&cache_path, false).unwrap();
            std::thread::sleep(Duration::from_millis(1));
        }
    });
    test.run().await.unwrap();
    assert!(!test.mover.has_pending_move().unwrap());
    assert_eq!(test.fake.plist_program(), test.mover.program());
    let peer = MoveDrain::status(test.fake.as_ref()).await.unwrap();
    super::super::install::tests::upgrade_moved_installation(
        test.mover.bundle.clone(),
        test.mover.plist(),
        journal.parent().unwrap().to_owned(),
        &peer,
    )
    .await;
    writer.join().unwrap();
    let document = crate::update::cache::read_document(&journal).unwrap();
    assert_eq!(document.get("future_check"), Some(&json!({"enabled":true})));
    assert_eq!(document.get("check").unwrap()["automatic"], false);
    assert!(document.get("txn").is_none());
    assert!(document.get("move").is_none());
}

/// Codex r3 #3: a late `enable` from an earlier owner (an older re-register
/// whose child outlived its deadline) must not lift the Move's fence after
/// it was checked: the Move stops before any bootout and restores.
#[tokio::test]
async fn a_late_label_mutation_from_an_earlier_owner_holds_the_move_before_bootout() {
    let test = Test::new(Sim {
        outstanding: true,
        ..Sim::default()
    });
    let error = test.run().await.unwrap_err();
    // Refused at the fence check, then the formula daemon is restored.
    assert_eq!(error.reason(), Some("move_restored"));
    assert!(error.message.contains("still running"), "{error:?}");
    assert!(
        !test.actions().iter().any(|a| a.starts_with("bootout")),
        "{:?}",
        test.actions()
    );
}

/// Codex r2 #2: an older build left a Move and a re-register record side by
/// side. Re-register recovery yields to the Move, so the Move must still
/// resume and close its own record; the re-register record is left for its
/// own recovery afterwards.
#[tokio::test]
async fn a_recorded_move_resumes_past_an_older_reregister_record() {
    let test = Test::new(Sim::default());
    test.interrupted(Phase::Bootout, attempted(10)).await;
    {
        let mut sim = test.fake.sim.lock().unwrap();
        sim.disabled = true;
        sim.loaded = Loaded::None;
        sim.pid = None;
    }
    crate::update::txn::TxnStore::new(test.mover.journal())
        .edit_document(|doc| {
            doc.insert(
                crate::update::reregister_journal::KEY.into(),
                serde_json::json!({"phase": "disabling", "was_enabled": true}),
            );
            Ok(())
        })
        .unwrap();
    test.run().await.unwrap();
    assert_eq!(test.actions(), ["enable:bundle", "bootstrap:bundle"]);
    let doc = crate::update::cache::read_document(&test.mover.journal()).unwrap();
    assert!(doc.get("move").is_none(), "the Move closed its record");
    assert!(doc.get(crate::update::reregister_journal::KEY).is_some());
    // A new Move is still refused while that record is open.
    assert_eq!(
        test.run().await.unwrap_err().reason(),
        Some("reregister_pending")
    );
}

/// The daemon Move started migrates its store and answers `starting` for
/// longer than the budget: a slow start is waited for. The formula daemon,
/// which could not open the migrated store, is never put back.
#[tokio::test]
async fn a_healthy_slow_start_is_not_rolled_back() {
    let test = Test::new(Sim {
        starting_until: 300,
        ..Sim::default()
    });
    let mut progress = Vec::new();
    test.mover
        .run(None, None, &mut |p| progress.push(p))
        .await
        .unwrap();
    assert_eq!(progress.last(), Some(&UpdateState::Done));
    assert_eq!(test.fake.time.load(Ordering::Relaxed), 300);
    assert!(!test.mover.has_pending_move().unwrap());
    let actions = test.actions();
    assert!(!actions.contains(&"bootout:bundle".into()), "{actions:?}");
    assert!(!actions.contains(&"bootstrap:old".into()), "{actions:?}");
}

/// The cap ends a verification on a daemon that keeps `starting`: the Move
/// ends pending with the new location in place, however long it took, and a
/// Finish move click once it serves changes nothing more.
#[tokio::test]
async fn a_daemon_still_starting_at_the_cap_leaves_the_move_in_place() {
    let begun = verify_deadline(Sim {
        tcc_for: 1_000,
        ..Sim::default()
    })
    .await
        - VERIFY_TIMEOUT.as_secs();
    let test = Test::new(Sim {
        starting_until: 10_000,
        ..Sim::default()
    });
    let mut progress = Vec::new();
    test.mover
        .run(None, None, &mut |p| progress.push(p))
        .await
        .unwrap();
    assert!(progress.contains(&UpdateState::WaitingStartup {
        stage: Some(STAGE.into())
    }));
    assert_eq!(progress.last(), Some(&startup_pending()));
    assert_eq!(
        test.fake.time.load(Ordering::Relaxed),
        begun + STARTING_CAP.as_secs()
    );
    assert!(!test.recorded(Phase::Verify).permission_pending);
    let actions = test.actions();
    assert!(!actions.contains(&"bootout:bundle".into()), "{actions:?}");
    assert!(!actions.contains(&"bootstrap:old".into()), "{actions:?}");
    assert_eq!(test.fake.plist_program(), test.fake.program);

    test.fake.time.store(10_000, Ordering::Relaxed);
    let mut last = Vec::new();
    test.mover
        .run(None, None, &mut |p| last.push(p))
        .await
        .unwrap();
    assert_eq!(last.last(), Some(&UpdateState::Done));
    assert_eq!(test.actions(), actions, "finishing changes nothing");
}

/// `Busy starting` is free, but silence is not: a daemon that stops
/// answering for 150 s has failed and Move turns to its rollback.
#[tokio::test]
async fn a_daemon_silent_after_starting_is_rolled_back() {
    let begun = verify_deadline(Sim {
        tcc_for: 1_000,
        ..Sim::default()
    })
    .await
        - VERIFY_TIMEOUT.as_secs();
    let silent = begun + 300;
    let test = Test::new(Sim {
        starting_until: silent,
        silent: Some((Loaded::Bundle, u64::MAX)),
        ..Sim::default()
    });
    let error = test.run().await.unwrap_err();
    // The rollback cannot seal a daemon that does not answer.
    assert_eq!(error.reason(), Some("move_incomplete"), "{error:?}");
    let record = test.recorded(Phase::RollbackHold);
    assert_eq!(
        record.failure.as_deref(),
        Some("The daemon did not answer within 150 seconds.")
    );
    // The last `starting` answer came one second before the silence.
    assert_eq!(
        test.fake.time.load(Ordering::Relaxed),
        silent - 1 + VERIFY_TIMEOUT.as_secs() + TIMEOUT
    );
}

/// Codex l2r1 #9: once the prompt was seen, a `Busy starting` last poll
/// (access was just allowed) is inconclusive: the Move ends pending in
/// `Verify`, never `move_verify_timeout` and a rollback.
#[tokio::test]
async fn a_starting_reply_on_the_last_poll_keeps_the_move_pending() {
    let test = Test::new(Sim {
        tcc_for: 20,
        starting_until: 10_000,
        ..Sim::default()
    });
    let mut progress = Vec::new();
    test.mover
        .run(None, None, &mut |p| progress.push(p))
        .await
        .unwrap();
    assert!(progress.contains(&UpdateState::WaitingPermission));
    assert_eq!(progress.last(), Some(&startup_pending()));
    test.recorded(Phase::Verify);
    let actions = test.actions();
    assert!(!actions.contains(&"bootout:bundle".into()), "no rollback");

    test.fake.time.store(10_000, Ordering::Relaxed);
    let mut last = Vec::new();
    test.mover
        .run(None, None, &mut |p| last.push(p))
        .await
        .unwrap();
    assert_eq!(last.last(), Some(&UpdateState::Done));
    assert_eq!(test.actions(), actions, "finishing changes nothing");
}

/// Codex l2r1 #9: a Finish move click whose reads are all inconclusive
/// (no answer, or `Busy starting`; never the prompt again) keeps the saved
/// verification; launchd state changes only on positive evidence.
#[tokio::test]
async fn a_finish_move_click_with_inconclusive_reads_stays_pending() {
    for (starting_until, pending) in [
        (0, UpdateState::PermissionPending),
        (10_000, startup_pending()),
    ] {
        let test = Test::new(Sim {
            tcc_for: 1_000,
            starting_until,
            silent: Some((Loaded::Bundle, 10_000)),
            ..Sim::default()
        });
        test.mover.run(None, None, &mut |_| {}).await.unwrap();
        test.recorded(Phase::Verify);
        let actions = test.actions();

        test.fake.time.store(1_000, Ordering::Relaxed);
        let mut again = Vec::new();
        test.mover
            .run(None, None, &mut |p| again.push(p))
            .await
            .unwrap();
        assert_eq!(again.last(), Some(&pending));
        test.recorded(Phase::Verify);
        assert_eq!(test.actions(), actions, "no rollback, no launchctl change");

        test.fake.time.store(10_000, Ordering::Relaxed);
        let mut last = Vec::new();
        test.mover
            .run(None, None, &mut |p| last.push(p))
            .await
            .unwrap();
        assert_eq!(last.last(), Some(&UpdateState::Done));
        assert_eq!(test.actions(), actions);
    }
}

/// Codex l2r1 #9, rollback side (`VerifyLegacy`): the restored legacy
/// daemon waits on the prompt, then does not answer or answers `Busy
/// starting`. The Move ends pending (never `move_incomplete`); a Finish move
/// click with inconclusive reads stays pending; once it serves, the next
/// click restores.
#[tokio::test]
async fn a_rollback_permission_wait_stays_pending_through_inconclusive_reads() {
    for (starting, pending) in [
        (false, UpdateState::PermissionPending),
        (true, startup_pending()),
    ] {
        let test = Test::new(Sim {
            new_start: StartReply::WrongVersion,
            legacy_after_rollback: Some((u64::MAX, u64::MAX)),
            ..Sim::default()
        });
        let mut progress = Vec::new();
        test.mover
            .run(None, None, &mut |p| progress.push(p))
            .await
            .unwrap();
        assert_eq!(progress.last(), Some(&UpdateState::PermissionPending));
        test.recorded(Phase::VerifyLegacy);
        let actions = test.actions();
        assert!(actions.contains(&"bootstrap:old".into()));

        let now = test.fake.time.load(Ordering::Relaxed);
        {
            let mut sim = test.fake.sim.lock().unwrap();
            sim.legacy_after_rollback = Some((now, if starting { now + 10_000 } else { now }));
            sim.silent = Some((Loaded::Legacy, now + 10_000));
        }
        let mut again = Vec::new();
        test.mover
            .run(None, None, &mut |p| again.push(p))
            .await
            .unwrap();
        assert_eq!(again.last(), Some(&pending));
        test.recorded(Phase::VerifyLegacy);
        assert_eq!(test.actions(), actions, "no launchctl change");

        test.fake.time.store(now + 10_000, Ordering::Relaxed);
        let error = test.run().await.unwrap_err();
        assert_eq!(error.reason(), Some("move_restored"));
        assert!(!test.mover.has_pending_move().unwrap());
        assert_eq!(test.actions(), actions);
    }
}

/// Codex l2r2 #8, forward: launchd respawns the new daemon between the job
/// read and the socket read, so the reply comes from a PID the first read
/// did not show. Verification re-reads the job against the answering PID
/// and finishes; a healthy daemon is never rolled back.
#[tokio::test]
async fn a_respawn_between_the_job_and_socket_reads_does_not_roll_back_the_move() {
    let test = Test::new(Sim {
        respawn_after_verify_print: Some(Loaded::Bundle),
        ..Sim::default()
    });
    test.run().await.unwrap();
    assert!(test.events().contains(&"respawn".to_owned()));
    assert!(!test.mover.has_pending_move().unwrap());
    assert!(
        !test.actions().contains(&"bootstrap:old".into()),
        "no rollback"
    );
}

/// Codex l2r2 #8, rollback: the same interleaving while verifying the
/// restored legacy daemon ends restored, not `move_incomplete`.
#[tokio::test]
async fn a_respawn_between_the_job_and_socket_reads_does_not_fail_the_rollback() {
    let test = Test::new(Sim {
        new_start: StartReply::WrongVersion,
        respawn_after_verify_print: Some(Loaded::Legacy),
        ..Sim::default()
    });
    let error = test.run().await.unwrap_err();
    assert!(test.events().contains(&"respawn".to_owned()));
    assert_eq!(error.reason(), Some("move_restored"));
    assert!(!test.mover.has_pending_move().unwrap());
}

/// Codex l2r3 #3 (Move): a 0.3.4-0.3.6 CLI boots out the newly registered
/// bundled daemon while forward verification waits for volume permission.
/// The saved `Verify` phase says the forward bootstrap landed, so the job
/// leaving launchd is a stop: no rollback, no legacy start, the formula
/// plist is not restored. The record goes back to `Start`; the next Finish
/// move click starts the bundled daemon again and finishes.
#[tokio::test]
async fn a_frozen_stop_during_forward_verification_leaves_the_move_retryable() {
    let test = Test::new(Sim {
        tcc_for: 1_000,
        bundle_pid_quits_at: Some(20),
        ..Sim::default()
    });
    let error = test.run().await.unwrap_err();
    assert_eq!(error.reason(), Some("move_daemon_stopped"), "{error:?}");
    // Codex l3r1: the record is back in Start without pending, so the
    // visible button is Resume move; a current CLI's stop needs a start.
    assert!(error.message.contains("Click Resume move"), "{error:?}");
    assert!(error.message.contains("`git-strata daemon start`"));
    let actions = test.actions();
    assert!(!actions.contains(&"bootstrap:old".into()), "{actions:?}");
    assert_ne!(test.fake.plist_program(), Path::new(FORMULA));
    let record = test.recorded(Phase::Start);
    assert!(!record.permission_pending);
    {
        let mut sim = test.fake.sim.lock().unwrap();
        sim.bundle_pid_quits_at = None;
        sim.tcc_for = 0;
    }
    test.mover.run(None, None, &mut |_| {}).await.unwrap();
    assert!(!test.mover.has_pending_move().unwrap());
    let again = test.actions();
    assert_eq!(
        again
            .iter()
            .filter(|a| a.starts_with("bootstrap:bundle"))
            .count(),
        2,
        "{again:?}"
    );
}

/// Codex l2r3 #5, foreign responder: the Move was left pending on the
/// prompt; on the Finish move click the socket answers from a PID that
/// stays different from launchd's job on every read (re-read included). A
/// persistent, corroborated mismatch is positive evidence at the deadline:
/// the click acts on it as an identity failure instead of returning
/// `permission_pending` on every click forever.
#[tokio::test]
async fn a_persistent_foreign_responder_after_a_pending_move_is_not_pending() {
    let test = Test::new(Sim {
        new_start: StartReply::WrongSocketPid,
        tcc_for: 1_000,
        ..Sim::default()
    });
    let mut progress = Vec::new();
    test.mover
        .run(None, None, &mut |p| progress.push(p))
        .await
        .unwrap();
    assert_eq!(progress.last(), Some(&UpdateState::PermissionPending));
    assert!(test.recorded(Phase::Verify).permission_pending);

    test.fake.time.store(1_000, Ordering::Relaxed);
    let error = test.run().await.unwrap_err();
    assert_ne!(error.reason(), Some("move_permission_pending"), "{error:?}");
    assert_eq!(error.reason(), Some("move_incomplete"), "{error:?}");
    assert!(
        test.recorded(Phase::RollbackHold)
            .failure
            .unwrap()
            .contains("answering daemon")
    );
}

/// Codex l2r3 #5, healthy transition (forward): the Move was left pending
/// on the prompt; on the Finish move click launchd's job is between PIDs
/// while the socket still answers with the prompt. A sample without a PID
/// is inconclusive, so the established pending survives: no rollback, no
/// `move_verify_timeout`; once access is allowed the next click finishes.
#[tokio::test]
async fn a_pidless_sample_with_the_prompt_keeps_a_pending_move_pending() {
    let test = Test::new(Sim {
        tcc_for: 1_000,
        ..Sim::default()
    });
    test.mover.run(None, None, &mut |_| {}).await.unwrap();
    assert!(test.recorded(Phase::Verify).permission_pending);
    let actions = test.actions();
    let pid = {
        let mut sim = test.fake.sim.lock().unwrap();
        sim.tcc_for = u64::MAX;
        sim.pid.take()
    };

    let mut again = Vec::new();
    let result = test.mover.run(None, None, &mut |p| again.push(p)).await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(again.last(), Some(&UpdateState::PermissionPending));
    assert!(test.recorded(Phase::Verify).permission_pending);
    assert_eq!(test.actions(), actions, "no rollback");

    {
        let mut sim = test.fake.sim.lock().unwrap();
        sim.tcc_for = 0;
        sim.pid = pid.map(|pid| pid + 100);
        sim.started += 1;
    }
    let mut last = Vec::new();
    test.mover
        .run(None, None, &mut |p| last.push(p))
        .await
        .unwrap();
    assert_eq!(last.last(), Some(&UpdateState::Done));
    assert_eq!(test.actions(), actions);
}

/// Codex l2r3 #5, healthy transition (rollback, `VerifyLegacy`): the same
/// pidless sample while the restored legacy daemon waits on the prompt
/// keeps the pending restore; never `move_incomplete`.
#[tokio::test]
async fn a_pidless_sample_with_the_prompt_keeps_a_pending_restore_pending() {
    let test = Test::new(Sim {
        new_start: StartReply::WrongVersion,
        legacy_after_rollback: Some((u64::MAX, u64::MAX)),
        ..Sim::default()
    });
    test.mover.run(None, None, &mut |_| {}).await.unwrap();
    assert!(test.recorded(Phase::VerifyLegacy).permission_pending);
    let actions = test.actions();
    let pid = test.fake.sim.lock().unwrap().pid.take();

    let mut again = Vec::new();
    let result = test.mover.run(None, None, &mut |p| again.push(p)).await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(again.last(), Some(&UpdateState::PermissionPending));
    assert!(test.recorded(Phase::VerifyLegacy).permission_pending);
    assert_eq!(test.actions(), actions, "no launchctl change");

    {
        let mut sim = test.fake.sim.lock().unwrap();
        sim.legacy_after_rollback = Some((0, 0));
        sim.pid = pid;
    }
    let error = test.run().await.unwrap_err();
    assert_eq!(error.reason(), Some("move_restored"), "{error:?}");
    assert!(!test.mover.has_pending_move().unwrap());
}

/// The fake time at which a verification of `sim` left pending reaches its
/// deadline: the time of its final poll. Every Move whose steps before
/// verification and whose answers match `sim`'s polls for the last time then.
async fn verify_deadline(sim: Sim) -> u64 {
    let test = Test::new(sim);
    let _ = test.mover.run(None, None, &mut |_| {}).await;
    assert!(test.mover.has_pending_move().unwrap());
    test.fake.time.load(Ordering::Relaxed)
}

/// Codex l3r1 #6: a frozen CLI stop lands on the verification's final poll,
/// either as the poll's job read or as its PID re-read after a respawn.
/// One absent read is not resolved until a second read confirms it, so the
/// deadline neither times out nor fails identity on it: the Move is left to
/// start the stopped job again, and the formula daemon is never started.
#[tokio::test]
async fn a_frozen_stop_on_the_final_forward_verification_poll_is_not_rolled_back() {
    for (name, base) in [
        (
            "prompt",
            (|| Sim {
                tcc_for: 1_000,
                ..Sim::default()
            }) as fn() -> Sim,
        ),
        ("starting", || Sim {
            starting_until: 1_000,
            ..Sim::default()
        }),
    ] {
        let end = verify_deadline(base()).await;
        let stop_on_poll = Sim {
            bundle_pid_quits_at: Some(end),
            ..base()
        };
        // The PID re-read needs an answer on the final poll, so each history
        // runs up to the deadline: the prompt until then, or `Busy starting`
        // until then with no prompt.
        let (tcc_for, starting_until) = if name == "prompt" { (end, 0) } else { (0, end) };
        let stop_on_recheck = Sim {
            tcc_for,
            starting_until,
            respawn_after_verify_print: Some(Loaded::Bundle),
            respawn_at: end,
            quit_after_respawn: true,
            ..base()
        };
        for (case, sim) in [("poll", stop_on_poll), ("recheck", stop_on_recheck)] {
            let test = Test::new(sim);
            let error = test.run().await.unwrap_err();
            assert_eq!(
                error.reason(),
                Some("move_daemon_stopped"),
                "{name}/{case}: {error:?} {:?}",
                test.events()
            );
            assert_eq!(test.fake.time.load(Ordering::Relaxed), end, "{name}/{case}");
            if case == "recheck" {
                assert!(test.events().contains(&"frozen_stop".to_owned()));
            }
            let actions = test.actions();
            assert!(
                !actions.contains(&"bootstrap:old".into()),
                "{name}/{case}: {actions:?}"
            );
            assert_ne!(test.fake.plist_program(), Path::new(FORMULA));
            assert!(!test.recorded(Phase::Start).permission_pending);
        }
    }
}

/// Codex l3r1 follow-up: the confirming read of a frozen stop on the final
/// poll fails (launchctl itself). One absent read that no second read
/// confirmed is inconclusive: no timeout, no identity error and no rollback
/// to the formula daemon; the record stays in `Verify` for the next click.
#[tokio::test]
async fn an_unconfirmed_absence_at_the_forward_deadline_keeps_the_move_retryable() {
    for (name, base) in [
        (
            "prompt",
            (|| Sim {
                tcc_for: 1_000,
                ..Sim::default()
            }) as fn() -> Sim,
        ),
        ("starting", || Sim {
            starting_until: 1_000,
            ..Sim::default()
        }),
    ] {
        let end = verify_deadline(base()).await;
        let stop_on_poll = Sim {
            bundle_pid_quits_at: Some(end),
            fail_print_after_absent: true,
            ..base()
        };
        // The PID re-read needs an answer on the final poll, so each history
        // runs up to the deadline: the prompt until then, or `Busy starting`
        // until then with no prompt.
        let (tcc_for, starting_until) = if name == "prompt" { (end, 0) } else { (0, end) };
        let stop_on_recheck = Sim {
            tcc_for,
            starting_until,
            respawn_after_verify_print: Some(Loaded::Bundle),
            respawn_at: end,
            quit_after_respawn: true,
            fail_print_after_absent: true,
            ..base()
        };
        for (case, sim) in [("poll", stop_on_poll), ("recheck", stop_on_recheck)] {
            let test = Test::new(sim);
            let error = test.run().await.unwrap_err();
            assert_eq!(
                error.reason(),
                Some("move_verify_inconclusive"),
                "{name}/{case}: {error:?} {:?}",
                test.events()
            );
            assert_eq!(test.fake.time.load(Ordering::Relaxed), end, "{name}/{case}");
            let actions = test.actions();
            assert!(
                !actions.contains(&"bootstrap:old".into()),
                "{name}/{case}: {actions:?}"
            );
            assert_ne!(test.fake.plist_program(), Path::new(FORMULA));
            test.recorded(Phase::Verify);
            assert!(test.mover.has_pending_move().unwrap(), "{name}/{case}");
        }
    }
}

/// The same unconfirmed absence on the restored legacy daemon's final
/// poll: the record stays in `VerifyLegacy`, never `move_incomplete` or a
/// second legacy bootstrap.
#[tokio::test]
async fn an_unconfirmed_absence_at_the_restore_deadline_keeps_the_move_retryable() {
    for (name, asks) in [("prompt", u64::MAX), ("starting", 0)] {
        let base = || Sim {
            new_start: StartReply::WrongVersion,
            legacy_after_rollback: Some((asks, u64::MAX)),
            fail_print_after_absent: true,
            ..Sim::default()
        };
        let end = verify_deadline(base()).await;
        let stop_on_poll = Sim {
            legacy_pid_quits_at: Some(end),
            ..base()
        };
        // As above: the prompt until the deadline, or `Busy starting` until
        // then with no prompt.
        let stop_on_recheck = Sim {
            legacy_after_rollback: Some((if name == "prompt" { end } else { 0 }, end)),
            respawn_after_verify_print: Some(Loaded::Legacy),
            respawn_at: end,
            quit_after_respawn: true,
            ..base()
        };
        for (case, sim) in [("poll", stop_on_poll), ("recheck", stop_on_recheck)] {
            let test = Test::new(sim);
            let error = test.run().await.unwrap_err();
            assert_eq!(
                error.reason(),
                Some("move_verify_inconclusive"),
                "{name}/{case}: {error:?} {:?}",
                test.events()
            );
            assert_eq!(test.fake.time.load(Ordering::Relaxed), end, "{name}/{case}");
            let actions = test.actions();
            assert_eq!(
                actions.iter().filter(|a| *a == "bootstrap:old").count(),
                1,
                "{name}/{case}: {actions:?}"
            );
            test.recorded(Phase::VerifyLegacy);
        }
    }
}

/// Codex l3r1 #6, rollback (`VerifyLegacy`): the same stop on the final
/// poll of the restored legacy daemon's verification leaves the restore to
/// start it again (`StartLegacy`), never `move_incomplete` or a second
/// legacy bootstrap.
#[tokio::test]
async fn a_frozen_stop_on_the_final_restore_verification_poll_is_not_a_failure() {
    for (name, asks) in [("prompt", u64::MAX), ("starting", 0)] {
        let base = || Sim {
            new_start: StartReply::WrongVersion,
            legacy_after_rollback: Some((asks, u64::MAX)),
            ..Sim::default()
        };
        let end = verify_deadline(base()).await;
        let stop_on_poll = Sim {
            legacy_pid_quits_at: Some(end),
            ..base()
        };
        // As above: the prompt until the deadline, or `Busy starting` until
        // then with no prompt.
        let stop_on_recheck = Sim {
            legacy_after_rollback: Some((if name == "prompt" { end } else { 0 }, end)),
            respawn_after_verify_print: Some(Loaded::Legacy),
            respawn_at: end,
            quit_after_respawn: true,
            ..base()
        };
        for (case, sim) in [("poll", stop_on_poll), ("recheck", stop_on_recheck)] {
            let test = Test::new(sim);
            let error = test.run().await.unwrap_err();
            assert_eq!(
                error.reason(),
                Some("move_daemon_stopped"),
                "{name}/{case}: {error:?} {:?}",
                test.events()
            );
            assert_eq!(test.fake.time.load(Ordering::Relaxed), end, "{name}/{case}");
            if case == "recheck" {
                assert!(test.events().contains(&"frozen_stop".to_owned()));
            }
            let actions = test.actions();
            assert_eq!(
                actions.iter().filter(|a| *a == "bootstrap:old").count(),
                1,
                "{name}/{case}: {actions:?}"
            );
            assert!(!test.recorded(Phase::StartLegacy).permission_pending);
        }
    }
}

/// Codex l3r1 regression (section 3): only a re-read that observed a PID
/// still different from the reply corroborates a mismatch. A failed re-read
/// on every poll is inconclusive, so a pending Move stays pending; once the
/// re-read does observe the other PID, the mismatch is acted on.
#[tokio::test]
async fn a_failed_pid_reread_does_not_corroborate_a_mismatch() {
    let test = Test::new(Sim {
        new_start: StartReply::WrongSocketPid,
        tcc_for: 1_000,
        ..Sim::default()
    });
    test.mover.run(None, None, &mut |_| {}).await.unwrap();
    assert!(test.recorded(Phase::Verify).permission_pending);
    let actions = test.actions();

    test.fake.time.store(1_000, Ordering::Relaxed);
    test.fake.sim.lock().unwrap().fail_print_after_status = true;
    let mut again = Vec::new();
    let result = test.mover.run(None, None, &mut |p| again.push(p)).await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(again.last(), Some(&UpdateState::PermissionPending));
    assert!(test.recorded(Phase::Verify).permission_pending);
    assert_eq!(test.actions(), actions, "no rollback");

    test.fake.sim.lock().unwrap().fail_print_after_status = false;
    let error = test.run().await.unwrap_err();
    assert_eq!(error.reason(), Some("move_incomplete"), "{error:?}");
}

/// Codex l3r2 #4: the final poll's job read sees the started job, and a
/// frozen CLI stop boots it out while that poll's status RPC is in flight.
/// The deadline then has no absent read, but the failure is confirmed
/// against launchd before it is acted on: two reads without the job are the
/// stop. The forward Move stays in `Start` with the bundled plist and no
/// formula bootstrap; the restore stays in `StartLegacy` with its one
/// legacy bootstrap, never `move_incomplete`.
#[tokio::test]
async fn a_frozen_stop_inside_the_final_status_rpc_is_not_rolled_back() {
    let bundle = || Sim {
        starting_until: 1_000,
        ..Sim::default()
    };
    let end = verify_deadline(bundle()).await;
    let test = Test::new(Sim {
        stop_in_status: Some((Loaded::Bundle, end)),
        ..bundle()
    });
    let error = test.run().await.unwrap_err();
    assert_eq!(
        error.reason(),
        Some("move_daemon_stopped"),
        "{error:?} {:?}",
        test.events()
    );
    assert_eq!(test.fake.time.load(Ordering::Relaxed), end);
    assert!(test.events().contains(&"frozen_stop".to_owned()));
    let actions = test.actions();
    assert!(!actions.contains(&"bootstrap:old".into()), "{actions:?}");
    assert_eq!(test.fake.plist_program(), test.fake.program);
    assert!(!test.recorded(Phase::Start).permission_pending);

    let legacy = || Sim {
        new_start: StartReply::WrongVersion,
        legacy_after_rollback: Some((0, u64::MAX)),
        ..Sim::default()
    };
    let end = verify_deadline(legacy()).await;
    let test = Test::new(Sim {
        stop_in_status: Some((Loaded::Legacy, end)),
        ..legacy()
    });
    let error = test.run().await.unwrap_err();
    assert_eq!(
        error.reason(),
        Some("move_daemon_stopped"),
        "{error:?} {:?}",
        test.events()
    );
    assert_eq!(test.fake.time.load(Ordering::Relaxed), end);
    assert!(test.events().contains(&"frozen_stop".to_owned()));
    let actions = test.actions();
    assert_eq!(
        actions.iter().filter(|a| *a == "bootstrap:old").count(),
        1,
        "{actions:?}"
    );
    assert!(!test.recorded(Phase::StartLegacy).permission_pending);
}

/// Codex l3r3 #6: the bundled daemon does not answer through the
/// verification deadline, so the job is confirmed registered and Move rolls
/// back. One poll later, inside rollback's wait for that PID to serve and
/// before Move's own bootout, a frozen CLI stop boots it out. The verified
/// registration is carried into rollback: the absence is confirmed and the
/// Move returns to `Start` with the bundled plist, never restoring and
/// starting the formula daemon.
#[tokio::test]
async fn a_frozen_stop_during_the_rollback_wait_is_not_rolled_back() {
    let end = verify_deadline(Sim {
        tcc_for: 1_000,
        ..Sim::default()
    })
    .await;
    let test = Test::new(Sim {
        silent: Some((Loaded::Bundle, u64::MAX)),
        stop_in_status: Some((Loaded::Bundle, end + POLL.as_secs())),
        ..Sim::default()
    });
    let error = test.run().await.unwrap_err();
    assert!(
        test.events().contains(&"frozen_stop".to_owned()),
        "{:?}",
        test.events()
    );
    assert_eq!(
        error.reason(),
        Some("move_daemon_stopped"),
        "{error:?} {:?}",
        test.events()
    );
    let actions = test.actions();
    assert!(!actions.contains(&"bootstrap:old".into()), "{actions:?}");
    assert_eq!(test.fake.plist_program(), test.fake.program);
    test.recorded(Phase::Start);
}

/// Codex l3r3 #6, restore half: the formula daemon Move's rollback started
/// does not answer through its verification deadline and a frozen CLI stop
/// lands one poll later. A restore has no rollback wait (its
/// failed verification leaves the Move incomplete in `VerifyLegacy`, nothing
/// is booted out or started), so no poll sees the stop; the next click's
/// verification confirms the absence and returns to `StartLegacy`, still
/// with the rollback's one formula bootstrap.
#[tokio::test]
async fn a_frozen_stop_after_the_restore_verification_deadline_is_kept() {
    let legacy = || Sim {
        new_start: StartReply::WrongVersion,
        silent: Some((Loaded::Legacy, u64::MAX)),
        ..Sim::default()
    };
    let end = verify_deadline(Sim {
        legacy_after_rollback: Some((u64::MAX, u64::MAX)),
        ..legacy()
    })
    .await;
    let test = Test::new(Sim {
        stop_in_status: Some((Loaded::Legacy, end + POLL.as_secs())),
        ..legacy()
    });
    let old_bootstraps = |test: &Test| {
        test.actions()
            .iter()
            .filter(|a| *a == "bootstrap:old")
            .count()
    };
    let error = test.run().await.unwrap_err();
    assert_eq!(error.reason(), Some("move_incomplete"), "{error:?}");
    assert!(!test.events().contains(&"frozen_stop".to_owned()));
    assert_eq!(old_bootstraps(&test), 1, "{:?}", test.actions());
    test.recorded(Phase::VerifyLegacy);

    let error = test.run().await.unwrap_err();
    assert!(test.events().contains(&"frozen_stop".to_owned()));
    assert_eq!(
        error.reason(),
        Some("move_daemon_stopped"),
        "{error:?} {:?}",
        test.events()
    );
    assert_eq!(old_bootstraps(&test), 1, "{:?}", test.actions());
    test.recorded(Phase::StartLegacy);
}

/// Codex l3r2 non-blocker: a re-read that finds the job loaded without a
/// PID observed no different PID, so it does not corroborate a mismatch:
/// a pending Move stays pending on every such poll. Once the re-read
/// observes the other PID, the mismatch is acted on.
#[tokio::test]
async fn a_pidless_pid_reread_does_not_corroborate_a_mismatch() {
    let test = Test::new(Sim {
        new_start: StartReply::WrongSocketPid,
        tcc_for: 1_000,
        ..Sim::default()
    });
    test.mover.run(None, None, &mut |_| {}).await.unwrap();
    assert!(test.recorded(Phase::Verify).permission_pending);
    let actions = test.actions();

    test.fake.time.store(1_000, Ordering::Relaxed);
    test.fake.sim.lock().unwrap().pidless_recheck = true;
    let mut again = Vec::new();
    let result = test.mover.run(None, None, &mut |p| again.push(p)).await;
    assert!(result.is_ok(), "{result:?} {:?}", test.events());
    assert_eq!(again.last(), Some(&UpdateState::PermissionPending));
    assert!(test.recorded(Phase::Verify).permission_pending);
    assert_eq!(test.actions(), actions, "no rollback");

    test.fake.sim.lock().unwrap().pidless_recheck = false;
    let error = test.run().await.unwrap_err();
    assert_eq!(error.reason(), Some("move_incomplete"), "{error:?}");
}
