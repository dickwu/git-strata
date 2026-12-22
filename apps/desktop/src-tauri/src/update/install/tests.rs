use super::*;
use crate::service::start_wait::STARTING_CAP;
use crate::update::bundle::{VerifiedBundle, probe_bundle};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

const FROM: &str = "0.3.0";
const TO: &str = "0.3.1";
/// The running app ([`FROM`]) records its own compiled schema; the update ([`TO`]) migrates.
const FROM_SCHEMA: u32 = STORE_SCHEMA;
const TO_SCHEMA: u32 = STORE_SCHEMA + 1;
const PID: u32 = 42;

#[derive(Clone, Copy)]
enum Stop {
    Clean(u64),
    Respawn,
    RespawnExitsClean,
    Loop,
}

#[derive(Clone, Copy)]
enum Swap {
    Replace,
    Unchanged,
    Missing,
    Kept,
}

#[derive(Clone, Copy)]
enum Disable {
    Ready,
    Timeout(u64),
    JournalWriteFails,
    PreflightFails,
}

#[derive(Clone, Copy)]
enum Bootout {
    Unload,
    Failed,
    Uncertain,
    PrintFailed,
    PreflightFails,
}

#[derive(Clone, Copy)]
enum Boot {
    Ready,
    Codesign(u64),
    Permission(u64),
    /// The process is up at once and answers `starting` for this long.
    Starting(u64),
    /// As `Starting`, but then the process is gone for good.
    Crashes(u64),
    Never,
}

struct FakeState {
    bundle: Option<&'static str>,
    daemon_version: &'static str,
    loaded: bool,
    disabled: bool,
    pid: Option<u32>,
    answering_pid: Option<u32>,
    answering_version: Option<&'static str>,
    feature: bool,
    lock_busy: bool,
    lock_busy_after_unload: bool,
    pending_on_disable: bool,
    disable: Disable,
    external_disable_during_refusal: bool,
    disable_at: Option<u64>,
    fail_enable: bool,
    last_exit: i32,
    exit_report: Option<&'static str>,
    exit_timeout: u32,
    exit_unreadable: bool,
    started: u64,
    lease: bool,
    /// The lease is sealed `hold` (a hot swap holds the daemon).
    hold: bool,
    /// The daemon advertises `daemon.hold_exit` and the host allows the hot swap.
    hot_feature: bool,
    /// Advertise `daemon.drain_prepare` (slice 10d soft phase).
    prepare_feature: bool,
    prepared: bool,
    /// A successor replaces the open transaction (same content, new ID)
    /// during the first sleep of the soft phase, while the flow has let go
    /// of the lifecycle lock.
    replace_txn_in_soft_wait: bool,
    hot_ready: bool,
    lease_expires: Option<u64>,
    drain_status_override: Option<Option<Value>>,
    drain_status_override_until: Option<u64>,
    drain_busy_until: u64,
    /// The first `acquire` makes the daemon busy for this many more seconds
    /// (a request admitted just before the lease).
    busy_on_acquire: Option<u64>,
    seal_race: Option<&'static str>,
    seals: u32,
    seal_at: Option<u64>,
    transient_print_failures: u8,
    transient_fence_failures: u8,
    transient_enabled_failures: u8,
    stop: Stop,
    bootout: Bootout,
    boot: Boot,
    boot_at: Option<u64>,
    swap: Swap,
    bundle_probe_error: Option<&'static str>,
    bundle_probe_error_on_bootout: bool,
    restore_ok: bool,
    exchange_refused: bool,
    expected_target_recovery: Option<TargetRecovery>,
    stop_during_prepare: bool,
    retained_schema: Option<u32>,
    confirmed_schemas: Vec<Option<u32>>,
    consent: bool,
    replace_during_confirmation: Option<&'static str>,
    close_error: Option<Value>,
    calls: Vec<(&'static str, u64)>,
    /// The daemon's config dir: launches run under its launch gate.
    config_dir: Option<PathBuf>,
    /// At this fake second a 0.3.4–0.3.6 CLI boots the job out (no intent).
    frozen_bootout_at: Option<u64>,
    /// The installed bundle's daemon CDHash (`InstallHost::daemon_cdhash`).
    bundled_cdhash: Option<&'static str>,
    /// The running image's CDHash the daemon reports
    /// (`daemon.cdhash_running`).
    running_cdhash: Option<&'static str>,
    /// Codex l2r2 #4: `bootstrap`'s child outlives its deadline: the call
    /// fails with nothing loaded yet and the child still running.
    bootstrap_times_out: bool,
    /// Codex l2r3 #2: as `bootstrap_times_out`, but the child landed, was
    /// booted out by a frozen CLI and exited before the error is classified.
    bootstrap_times_out_settled: bool,
    /// Codex l2r3 #3: right after a bootstrap lands, before anything else
    /// reads launchd, a 0.3.4-0.3.6 CLI boots the job out (no intent, no
    /// shutdown record: the daemon never ran).
    frozen_bootout_after_bootstrap: bool,
    /// `bootstrap` fails outright: its child exited, nothing loaded.
    bootstrap_fails: bool,
    /// The app dies right after its bootstrap landed (the call panics with
    /// the job loaded).
    crash_after_bootstrap: bool,
    /// A launchctl child of ours is still running (`mutation_outstanding`).
    outstanding: bool,
    /// Codex l2r2 #5: inside the launch gate, at the settle check right
    /// before dispatch, the plist is replaced (`validate` then fails).
    replace_plist_on_settle: bool,
    plist_replaced: bool,
    /// Codex l2r3 #1: at the next clock sleep (recovery Start's gap between
    /// its two unloaded samples), a current CLI's `daemon stop` records a
    /// new intent in `config_dir`.
    stop_on_sleep: bool,
    /// Codex l3r2 #3a: at the next enabled-state read while the job is
    /// loaded (between `needs_bootstrap`'s two job reads), a 0.3.4-0.3.6
    /// CLI boots the job out (no intent, no shutdown record).
    frozen_bootout_on_enabled_check: bool,
    /// Codex l3r3 #3: this many fake seconds after the last bootstrap, a
    /// 0.3.4-0.3.6 CLI boots the job out inside a status RPC: the poll's
    /// job read before it saw the job, the RPC fails.
    frozen_bootout_in_status_after: Option<u64>,
}

impl Default for FakeState {
    fn default() -> Self {
        Self {
            bundle: Some(FROM),
            daemon_version: FROM,
            loaded: true,
            disabled: false,
            pid: Some(PID),
            answering_pid: None,
            answering_version: None,
            feature: true,
            lock_busy: false,
            lock_busy_after_unload: false,
            pending_on_disable: false,
            disable: Disable::Ready,
            external_disable_during_refusal: false,
            disable_at: None,
            fail_enable: false,
            last_exit: 0,
            exit_report: None,
            exit_timeout: 3,
            exit_unreadable: false,
            started: 0,
            lease: false,
            hold: false,
            hot_feature: false,
            prepare_feature: false,
            prepared: false,
            replace_txn_in_soft_wait: false,
            stop_on_sleep: false,
            frozen_bootout_on_enabled_check: false,
            frozen_bootout_in_status_after: None,
            bootstrap_times_out_settled: false,
            frozen_bootout_after_bootstrap: false,
            hot_ready: false,
            lease_expires: None,
            drain_status_override: None,
            drain_status_override_until: None,
            drain_busy_until: 0,
            busy_on_acquire: None,
            seal_race: None,
            seals: 0,
            seal_at: None,
            transient_print_failures: 0,
            transient_fence_failures: 0,
            transient_enabled_failures: 0,
            stop: Stop::Clean(1),
            bootout: Bootout::Unload,
            boot: Boot::Ready,
            boot_at: None,
            swap: Swap::Replace,
            bundle_probe_error: None,
            bundle_probe_error_on_bootout: false,
            restore_ok: true,
            exchange_refused: false,
            expected_target_recovery: None,
            stop_during_prepare: false,
            retained_schema: Some(FROM_SCHEMA),
            confirmed_schemas: Vec::new(),
            consent: true,
            replace_during_confirmation: None,
            close_error: None,
            calls: Vec::new(),
            config_dir: None,
            frozen_bootout_at: None,
            bundled_cdhash: None,
            running_cdhash: None,
            bootstrap_times_out: false,
            bootstrap_fails: false,
            crash_after_bootstrap: false,
            outstanding: false,
            replace_plist_on_settle: false,
            plist_replaced: false,
        }
    }
}

/// The lifecycle lock a [`Fake`] sleep checks, and what each check saw.
type SleepProbe = (Arc<tokio::sync::Mutex<()>>, Vec<bool>);

struct Fake {
    epoch: Instant,
    elapsed: AtomicU64,
    bundle: PathBuf,
    plist: PathBuf,
    program: PathBuf,
    update_lock: PathBuf,
    state: Mutex<FakeState>,
    /// `refresh_plist` calls: once per cold start, before its bootstrap.
    refreshes: AtomicU64,
    /// When set, each sleep records whether this lifecycle lock was free.
    sleep_probe: Mutex<Option<SleepProbe>>,
}

impl Fake {
    fn seconds(&self) -> u64 {
        self.elapsed.load(AtomicOrdering::SeqCst)
    }

    fn data(&self) -> MutexGuard<'_, FakeState> {
        let now = self.seconds();
        let mut state = self.state.lock().unwrap();
        if state.lease_expires.is_some_and(|at| now >= at) {
            state.lease = false;
            state.lease_expires = None;
        }
        if state
            .drain_status_override_until
            .is_some_and(|at| now >= at)
        {
            state.drain_status_override = None;
            state.drain_status_override_until = None;
        }
        if state.disable_at.is_some_and(|at| now >= at) {
            state.disable_at = None;
            state.disabled = true;
            self.record(&mut state, "disable_effect");
        }
        if state.frozen_bootout_at.is_some_and(|at| now >= at) {
            state.frozen_bootout_at = None;
            state.loaded = false;
            state.pid = None;
            state.boot_at = None;
            self.record(&mut state, "frozen_bootout");
        }
        if let Some(sealed_at) = state.seal_at {
            match state.stop {
                Stop::Clean(delay) if now >= sealed_at + delay => {
                    state.pid = None;
                    state.lease = false;
                    state.seal_at = None;
                    state.last_exit = 0;
                }
                Stop::Respawn if now >= sealed_at + 2 => {
                    state.pid = Some(PID + 1);
                    state.started = now;
                    state.lease = false;
                    state.seal_at = None;
                    state.stop = Stop::Clean(1);
                    state.last_exit = 1;
                }
                Stop::RespawnExitsClean if now > sealed_at => {
                    state.pid = (now == sealed_at + 1).then_some(PID + 1);
                    state.lease = false;
                    state.last_exit = i32::from(state.pid.is_some());
                    if state.pid.is_none() {
                        state.seal_at = None;
                    }
                }
                Stop::Loop if now > sealed_at => {
                    state.pid = (!state.disabled && (now - sealed_at) % 10 == 5).then_some(PID + 1);
                    state.lease = false;
                    state.last_exit = 1;
                }
                _ => {}
            }
        }
        if let Some(boot_at) = state.boot_at {
            let ready = match state.boot {
                Boot::Ready => true,
                Boot::Codesign(delay) | Boot::Permission(delay) | Boot::Starting(delay) => {
                    now >= boot_at + delay
                }
                Boot::Crashes(delay) => {
                    if now >= boot_at + delay {
                        state.pid = None;
                        state.last_exit = 1;
                        state.boot = Boot::Never;
                    }
                    false
                }
                Boot::Never => false,
            };
            if ready {
                state.pid = Some(PID + 10 + state.seals);
                state.started = now + 1;
                state.boot_at = None;
            }
        }
        state
    }

    fn trace(&self) -> Vec<&'static str> {
        self.data()
            .calls
            .iter()
            .map(|(op, _)| *op)
            .filter(|op| !matches!(*op, "print" | "loop_probe"))
            .collect()
    }

    fn record(&self, state: &mut FakeState, op: &'static str) {
        state.calls.push((op, self.seconds()));
    }

    fn boot(&self, state: &mut FakeState, op: &'static str) {
        assert!(!state.disabled);
        self.record(state, op);
        state.loaded = true;
        state.lease = false;
        state.last_exit = i32::from(matches!(state.boot, Boot::Codesign(_)));
        state.pid = matches!(
            state.boot,
            Boot::Permission(_) | Boot::Starting(_) | Boot::Crashes(_)
        )
        .then_some(PID + 10);
        state.boot_at = Some(self.seconds());
        if op == "bootstrap" && state.frozen_bootout_after_bootstrap {
            state.frozen_bootout_after_bootstrap = false;
            state.loaded = false;
            state.pid = None;
            state.boot_at = None;
            self.record(state, "frozen_bootout");
        }
    }

    fn assert_target_recovery(&self, state: &FakeState) {
        if let Some(reason) = state.expected_target_recovery {
            let store = TxnStore::new(self.update_lock.with_extension("json"));
            let txn = store.load().unwrap().unwrap();
            let attempt = store.rollback(&txn).unwrap().unwrap();
            assert_eq!(attempt.phase, RollbackPhase::StartingTarget);
            assert_eq!(attempt.target_recovery, Some(reason));
        }
    }

    fn kept(&self) -> PathBuf {
        self.bundle
            .with_file_name("GIT STRATA (previous version).app")
    }

    fn block_journal_writes(&self) {
        // Keep the durable txn readable while making its next write fail.
        fs::remove_file(&self.update_lock).unwrap();
        fs::create_dir(&self.update_lock).unwrap();
    }

    fn info(version: &str) -> BundleInfo {
        BundleInfo {
            version: version.into(),
            store_schema: if version == FROM {
                FROM_SCHEMA
            } else {
                TO_SCHEMA
            },
            downgrade_floor: FROM.into(),
        }
    }

    fn swap_previous(&self, bundle: &Path, staged: &Path, displaced: &str) {
        let mut state = self.data();
        assert!(state.disabled && !state.loaded);
        self.record(&mut state, "restore_zip");
        let temporary = staged.with_extension("held");
        fs::rename(bundle, &temporary).unwrap();
        fs::rename(staged, bundle).unwrap();
        fs::rename(temporary, staged).unwrap();
        fs::write(staged.join("test-version"), displaced).unwrap();
        state.bundle = Some(FROM);
        state.daemon_version = FROM;
    }
}

struct Harness {
    _dir: tempfile::TempDir,
    fake: Arc<Fake>,
    coordinator: InstallCoordinator,
}

impl Harness {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let paths = InstallPaths {
            bundle: dir.path().join("Applications/GIT STRATA.app"),
            plist: dir.path().join("Library/LaunchAgents/daemon.plist"),
            app_support: dir.path().join("support"),
            app_version: FROM.into(),
        };
        Self::at(dir, paths)
    }

    fn at(dir: tempfile::TempDir, paths: InstallPaths) -> Self {
        fs::create_dir_all(&paths.bundle).unwrap();
        let fake = Arc::new(Fake {
            epoch: Instant::now(),
            elapsed: AtomicU64::new(0),
            bundle: paths.bundle.clone(),
            plist: paths.plist.clone(),
            program: paths.bundle.join("Contents/MacOS/git-stratad"),
            update_lock: paths.app_support.join("update.lock"),
            state: Mutex::new(FakeState::default()),
            refreshes: AtomicU64::new(0),
            sleep_probe: Mutex::new(None),
        });
        let adapters = InstallAdapters {
            service: fake.clone(),
            daemon: fake.clone(),
            bundles: fake.clone(),
            host: fake.clone(),
            clock: fake.clone(),
        };
        let coordinator =
            InstallCoordinator::new(paths, adapters, Arc::new(tokio::sync::Mutex::new(())));
        Self {
            _dir: dir,
            fake,
            coordinator,
        }
    }

    fn record(&self, phase: Phase, predecessor: bool, was_enabled: Option<bool>) -> Txn {
        let txn = Txn {
            phase: phase.name().into(),
            from: FROM.into(),
            to: TO.into(),
            from_schema: FROM_SCHEMA,
            to_schema: TO_SCHEMA,
            to_floor: FROM.into(),
            from_daemon: predecessor.then_some(DaemonIdentity {
                pid: PID,
                started: self.fake.now(),
                version: FROM.into(),
            }),
            program: self.fake.program.clone(),
            rollback_zip: self.coordinator.rollback_zip(FROM),
            was_enabled,
        };
        self.coordinator.store.begin(&txn).unwrap();
        txn
    }

    async fn install(&self) -> InstallOutcome {
        self.coordinator
            .install(TO, Some(TO_SCHEMA), &mut |_| {})
            .await
            .unwrap()
    }

    fn app(&self, version: &str) -> InstallCoordinator {
        InstallCoordinator::new(
            InstallPaths {
                bundle: self.fake.bundle.clone(),
                plist: self.fake.plist.clone(),
                app_support: self.coordinator.paths.app_support.clone(),
                app_version: version.into(),
            },
            InstallAdapters {
                service: self.fake.clone(),
                daemon: self.fake.clone(),
                bundles: self.fake.clone(),
                host: self.fake.clone(),
                clock: self.fake.clone(),
            },
            Arc::new(tokio::sync::Mutex::new(())),
        )
    }

    async fn reconcile(&self) -> InstallOutcome {
        let app = self.app(self.fake.data().bundle.unwrap_or(FROM));
        app.reconcile(&mut |_| {}).await.unwrap().unwrap()
    }

    fn txn(&self) -> Option<Txn> {
        self.coordinator.store.load().unwrap()
    }
}

#[cfg(target_os = "macos")]
pub(in crate::update) async fn upgrade_moved_installation(
    bundle: PathBuf,
    plist: PathBuf,
    app_support: PathBuf,
    peer: &Value,
) {
    assert_eq!(peer["version"], FROM);
    let original_plist = fs::read(&plist).unwrap();
    let mut h = Harness::at(
        tempfile::tempdir().unwrap(),
        InstallPaths {
            bundle,
            plist: plist.clone(),
            app_support,
            app_version: FROM.into(),
        },
    );
    h.fake.data().pid = peer["pid"].as_u64().map(|pid| pid as u32);
    let daemon = Arc::new(WireDaemon::start(h.fake.clone()));
    h.coordinator.adapters.daemon = daemon.clone();
    assert_eq!(h.install().await, InstallOutcome::Relaunch);
    let mut app = h.app(TO);
    app.adapters.daemon = daemon;
    assert_eq!(
        app.reconcile(&mut |_| {}).await.unwrap(),
        Some(InstallOutcome::Updated)
    );
    assert_eq!(fs::read(plist).unwrap(), original_plist);
    assert!(h.txn().is_none());
}

impl Clock for Fake {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + self.seconds())
    }

    fn monotonic(&self) -> Instant {
        self.epoch + Duration::from_secs(self.seconds())
    }

    fn sleep(&self, duration: Duration) -> UpdateFuture<'_, ()> {
        if let Some((lock, free)) = self.sleep_probe.lock().unwrap().as_mut() {
            free.push(lock.try_lock().is_ok());
        }
        {
            let mut state = self.state.lock().unwrap();
            if state.stop_on_sleep
                && let Some(config) = state.config_dir.clone()
            {
                state.stop_on_sleep = false;
                fs::write(
                    config.join(crate::update::registration::STOP_INTENT),
                    b"{\"pid\":9}\n",
                )
                .unwrap();
            }
            if state.replace_txn_in_soft_wait && state.prepared {
                state.replace_txn_in_soft_wait = false;
                let store = TxnStore::new(self.update_lock.with_file_name("update.json"));
                let txn = store.load().unwrap().unwrap();
                store.clear(&txn).unwrap();
                store.begin(&txn).unwrap();
            }
        }
        Box::pin(async move {
            let at = self
                .elapsed
                .fetch_add(duration.as_secs(), AtomicOrdering::SeqCst);
            assert!(at < 1_000, "fake clock exceeded the test horizon");
        })
    }
}

impl ServiceManager for Fake {
    fn print(&self, label: &str) -> Result<Option<String>, GuiError> {
        assert_eq!(label, AGENT_LABEL);
        let mut state = self.data();
        self.record(&mut state, "print");
        if state.exit_unreadable {
            return Err(GuiError::launchctl_failed(
                "print",
                Some(1),
                "can't inspect",
            ));
        }
        if state.transient_print_failures > 0 {
            state.transient_print_failures -= 1;
            return Err(GuiError::launchctl_failed(
                "print",
                None,
                "temporary probe timeout",
            ));
        }
        if !state.loaded {
            return Ok(None);
        }
        let proc = state
            .pid
            .map(|pid| format!("\tpid = {pid}\n"))
            .unwrap_or_default();
        let exit = state
            .exit_report
            .map(str::to_owned)
            .unwrap_or_else(|| format!("last exit code = {}", state.last_exit));
        Ok(Some(format!(
            "gui/501/{label} = {{\n\tpath = {}\n\tprogram = {}\n{proc}\t{exit}\n\texit timeout = {}\n}}",
            self.plist.display(),
            self.program.display(),
            state.exit_timeout
        )))
    }

    fn print_disabled(&self, _: &str) -> Result<bool, GuiError> {
        let mut state = self.data();
        if state.frozen_bootout_on_enabled_check && state.loaded {
            state.frozen_bootout_on_enabled_check = false;
            state.loaded = false;
            state.pid = None;
            state.boot_at = None;
            self.record(&mut state, "frozen_bootout");
        }
        let failures = if state.disabled {
            &mut state.transient_fence_failures
        } else {
            &mut state.transient_enabled_failures
        };
        if *failures > 0 {
            *failures -= 1;
            return Err(GuiError::launchctl_failed(
                "print-disabled",
                None,
                "temporary probe timeout",
            ));
        }
        Ok(state.disabled)
    }

    fn disable(&self, _: &str) -> Result<(), GuiError> {
        let mut state = self.data();
        assert!(!state.disabled);
        if matches!(state.disable, Disable::PreflightFails) {
            self.record(&mut state, "disable_preflight");
            state.disabled = state.external_disable_during_refusal;
            return Err(GuiError::launchctl_failed("print", None, "no reply"));
        }
        self.record(&mut state, "disable");
        if let Disable::Timeout(delay) = state.disable {
            state.disable_at = Some(self.seconds() + delay);
            return Err(GuiError::launchctl_failed("disable", None, "no reply"));
        }
        state.disabled = true;
        if matches!(state.disable, Disable::JournalWriteFails) {
            self.block_journal_writes();
        }
        if state.pending_on_disable {
            state.pending_on_disable = false;
            state.pid = Some(PID + 5);
            state.started = self.seconds();
        }
        Ok(())
    }

    fn enable(&self, _: &str) -> Result<(), GuiError> {
        let mut state = self.data();
        self.assert_target_recovery(&state);
        if state.fail_enable {
            return Err(GuiError::launchctl_failed("enable", None, "no reply"));
        }
        self.record(&mut state, "enable");
        state.disabled = false;
        if self.update_lock.is_dir() {
            fs::remove_dir(&self.update_lock).unwrap();
        }
        Ok(())
    }

    fn bootout(&self, _: &str) -> Result<(), GuiError> {
        let mut state = self.data();
        assert!(
            state.disabled && state.pid.is_none() && !state.lock_busy,
            "bootout without the stop fence"
        );
        let step = if matches!(state.bootout, Bootout::PreflightFails) {
            "bootout_preflight"
        } else {
            "bootout"
        };
        self.record(&mut state, step);
        match state.bootout {
            Bootout::Unload => {
                state.loaded = false;
                state.seal_at = None;
                state.lock_busy = state.lock_busy_after_unload;
                if state.bundle_probe_error_on_bootout {
                    state.bundle_probe_error = Some("codesign");
                }
                Ok(())
            }
            Bootout::Failed => Err(GuiError::launchctl_failed(
                "bootout",
                Some(5),
                "still loaded",
            )),
            Bootout::Uncertain => Ok(()),
            Bootout::PrintFailed => {
                state.exit_unreadable = true;
                Err(GuiError::launchctl_failed(
                    "bootout",
                    Some(5),
                    "not found or cannot inspect",
                ))
            }
            Bootout::PreflightFails => Err(GuiError::launchctl_failed("print", None, "no reply")),
        }
    }

    fn kickstart(&self, _: &str) -> Result<(), GuiError> {
        let mut state = self.data();
        self.assert_target_recovery(&state);
        assert!(state.loaded && state.pid.is_none());
        self.boot(&mut state, "kickstart");
        Ok(())
    }

    fn bootstrap(&self, plist: &Path) -> Result<(), GuiError> {
        assert_eq!(plist, self.plist);
        let mut state = self.data();
        self.assert_target_recovery(&state);
        assert!(!state.loaded);
        if state.bootstrap_times_out || state.bootstrap_times_out_settled {
            // Past its deadline: launchctl reports the child's pid. With
            // `_settled`, the child has landed, a frozen CLI booted the job
            // out and the child exited before the error is classified.
            self.record(&mut state, "bootstrap");
            state.outstanding = state.bootstrap_times_out;
            let mut error = GuiError::launchctl_failed("bootstrap", None, "no answer within 15 s");
            error.detail["pid"] = json!(4343);
            return Err(error);
        }
        if state.bootstrap_fails {
            // The child exited with a failure status: nothing registered.
            self.record(&mut state, "bootstrap");
            return Err(GuiError::launchctl_failed(
                "bootstrap",
                Some(5),
                "Input/output error",
            ));
        }
        self.boot(&mut state, "bootstrap");
        if state.crash_after_bootstrap {
            drop(state);
            panic!("the app dies right after its bootstrap landed");
        }
        Ok(())
    }

    fn mutation_outstanding(&self, _: &str) -> Result<bool, GuiError> {
        let mut state = self.data();
        if state.replace_plist_on_settle && !state.loaded {
            state.replace_plist_on_settle = false;
            state.plist_replaced = true;
        }
        Ok(state.outstanding)
    }
}

impl InstallDaemon for Fake {
    fn status(&self) -> UpdateFuture<'_, Result<Value, GuiError>> {
        Box::pin(async {
            let mut state = self.data();
            if let Some(after) = state.frozen_bootout_in_status_after {
                let booted = state
                    .calls
                    .iter()
                    .rev()
                    .find(|(op, _)| *op == "bootstrap")
                    .map(|(_, at)| *at);
                if booted.is_some_and(|at| self.seconds() >= at + after) {
                    state.frozen_bootout_in_status_after = None;
                    state.loaded = false;
                    state.pid = None;
                    state.boot_at = None;
                    self.record(&mut state, "frozen_bootout");
                    return Err(problem(Code::Busy, "daemon_down", "no reply"));
                }
            }
            if state.boot_at.is_some() && matches!(state.boot, Boot::Permission(_)) {
                return Err(GuiError::new(
                    Code::Busy,
                    "store permission",
                    json!({"reason": "store_unavailable", "last_error": {"detail": {"errno": 13}}}),
                ));
            }
            if state.boot_at.is_some() && matches!(state.boot, Boot::Starting(_) | Boot::Crashes(_))
            {
                return Err(GuiError::new(
                    Code::Busy,
                    "git-stratad is starting",
                    json!({"reason": "starting", "startup_progress": {
                        "stage": "migrating_store", "label": "Migrating store schema",
                        "elapsed_ms": 0, "indeterminate": true,
                    }}),
                ));
            }
            if state.seal_at.is_some_and(|at| self.seconds() > at)
                && matches!(state.stop, Stop::Loop | Stop::RespawnExitsClean)
            {
                self.record(&mut state, "loop_probe");
                return Err(problem(Code::Busy, "daemon_down", "respawn has not served"));
            }
            let pid = state
                .pid
                .ok_or_else(|| problem(Code::Busy, "daemon_down", "daemon unavailable"))?;
            let started =
                SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + state.started);
            let busy = self.seconds() < state.drain_busy_until;
            let mut features = match (state.feature, state.hot_feature) {
                (true, true) => vec!["daemon.drain", "daemon.hold_exit"],
                (true, false) => vec!["daemon.drain"],
                _ => vec![],
            };
            if state.prepare_feature {
                features.push(strata_client::DRAIN_PREPARE_FEATURE);
            }
            if state.running_cdhash.is_some() {
                features.push(crate::update::registration::CDHASH_RUNNING_FEATURE);
            }
            let mut status = json!({
                "pid": state.answering_pid.unwrap_or(pid),
                "started": strata_types::serde_rfc3339::format(&started).unwrap(),
                "version": state.answering_version.unwrap_or(state.daemon_version),
                "store_schema": FROM_SCHEMA,
                "features": features,
                "inflight": if busy {vec![json!({"phase": "confirming"})]} else {vec![]},
                "holds": if busy {vec![json!({"origin": "background"})]} else {vec![]},
                "draining": if state.lease {
                    let sealed = state.seal_at.is_some();
                    let sealed = sealed || state.hold;
                    json!({"sealed": sealed, "lease_id": "lease",
                        "then": if state.hold { Some("hold") } else { sealed.then_some("stop") },
                        "expires_at": (!sealed).then_some("2030-01-01T00:00:00Z")})
                } else {Value::Null}
            });
            if let Some(cdhash) = state.running_cdhash {
                status["cdhash"] = json!(cdhash);
            }
            match &state.drain_status_override {
                Some(Some(value)) => status["draining"] = value.clone(),
                Some(None) => {
                    status.as_object_mut().unwrap().remove("draining");
                }
                None => {}
            }
            Ok(status)
        })
    }

    fn drain<'a>(
        &'a self,
        action: DrainAction<'a>,
    ) -> UpdateFuture<'a, Result<Option<String>, GuiError>> {
        Box::pin(async move {
            let mut state = self.data();
            assert!(state.loaded && state.pid.is_some());
            match action {
                DrainAction::Prepare { on } => {
                    assert!(state.prepare_feature, "soft phase only with the feature");
                    self.record(&mut state, if on { "soft_on" } else { "soft_off" });
                    state.prepared = on;
                    Ok(None)
                }
                DrainAction::Acquire { ttl_s, .. } => {
                    assert_eq!(ttl_s, 120);
                    self.record(&mut state, "acquire");
                    if let Some(more) = state.busy_on_acquire.take() {
                        state.drain_busy_until = self.seconds() + more;
                    }
                    state.lease = true;
                    Ok(Some("lease".into()))
                }
                DrainAction::Renew { lease_id, ttl_s } => {
                    assert_eq!(lease_id, "lease");
                    assert_eq!(ttl_s, 120);
                    self.record(&mut state, "renew");
                    Ok(Some("lease".into()))
                }
                DrainAction::Release { lease_id } => {
                    assert_eq!(lease_id, "lease");
                    assert!(state.seal_at.is_none());
                    self.record(&mut state, "release");
                    if !state.lease {
                        return Err(problem(Code::Busy, "lease_lost", "lease expired"));
                    }
                    state.lease = false;
                    state.hold = false;
                    Ok(None)
                }
                DrainAction::SealHold { lease_id } => {
                    assert_eq!(lease_id, "lease");
                    assert!(state.lease);
                    self.record(&mut state, "seal_hold");
                    if let Some(reason) = state.seal_race.take() {
                        return Err(problem(Code::Busy, reason, "try again"));
                    }
                    state.hold = true;
                    Ok(None)
                }
                DrainAction::SealRestart { lease_id } => {
                    assert_eq!(lease_id, "lease");
                    assert!(state.lease && state.hold, "restart seals a held lease");
                    self.record(&mut state, "seal_restart");
                    if let Some(reason) = state.seal_race.take() {
                        return Err(problem(Code::Busy, reason, "try again"));
                    }
                    // Exit 75, KeepAlive: a new process from the bundle on disk.
                    state.lease = false;
                    state.hold = false;
                    state.started += 1;
                    state.pid = Some(PID + 1);
                    state.daemon_version = state.bundle.unwrap_or(TO);
                    Ok(None)
                }
                DrainAction::SealStop { lease_id } => {
                    assert_eq!(lease_id, "lease");
                    assert!(state.lease);
                    self.record(&mut state, "seal");
                    if let Some(reason) = state.seal_race.take() {
                        if reason == "reply_lost_with_lease" {
                            return Err(problem(
                                Code::Unknown,
                                "client_timeout",
                                "seal reply lost",
                            ));
                        }
                        if matches!(reason, "reply_lost" | "clean_reply_lost") {
                            state.lease = false;
                            if reason == "clean_reply_lost" {
                                state.pid = None;
                                state.last_exit = 0;
                            }
                            return Err(problem(
                                Code::Unknown,
                                "client_timeout",
                                "seal reply lost",
                            ));
                        }
                        if reason == "lease_lost" {
                            state.lease = false;
                        }
                        return Err(problem(Code::Busy, reason, "try again"));
                    }
                    state.seals += 1;
                    state.seal_at = Some(self.seconds());
                    Ok(None)
                }
            }
        })
    }

    fn quiescent(&self) -> Result<bool, GuiError> {
        let state = self.data();
        Ok(state.pid.is_none() && !state.lock_busy)
    }

    fn close_error(&self, _: SystemTime) -> Option<Value> {
        self.data().close_error.clone()
    }

    fn retained_store_schema(&self) -> Option<u32> {
        self.data().retained_schema
    }

    fn config_dir(&self) -> Option<PathBuf> {
        self.data().config_dir.clone()
    }
}

impl InstallHost for Fake {
    fn hot_swap_ready(&self, _plist: &Path) -> Result<bool, GuiError> {
        Ok(self.data().hot_ready)
    }

    fn daemon_cdhash(&self) -> Option<String> {
        self.data().bundled_cdhash.map(str::to_owned)
    }

    fn refresh_plist(&self, plist: &Path) -> Result<bool, GuiError> {
        assert_eq!(plist, self.plist);
        assert!(
            !self.data().loaded,
            "the plist is only rewritten while unloaded"
        );
        self.refreshes.fetch_add(1, AtomicOrdering::SeqCst);
        Ok(false)
    }

    fn validate(&self, _: &Path, plist: &Path, program: &Path) -> Result<(), GuiError> {
        assert_eq!(plist, self.plist);
        assert_eq!(program, self.program);
        if self.data().plist_replaced {
            return Err(problem(
                Code::InvalidInput,
                "test_plist_replaced",
                "The LaunchAgent no longer names the bundled daemon",
            ));
        }
        Ok(())
    }

    fn prepare<'a>(
        &'a self,
        target: &'a str,
        _: Option<u32>,
        _: Option<u32>,
        rollback_zip: &'a Path,
        _: &'a mut Progress<'_>,
    ) -> UpdateFuture<'a, Result<PreparedUpdate, GuiError>> {
        Box::pin(async move {
            assert_eq!(rollback_zip.file_name().unwrap(), "GIT-STRATA-0.3.0.zip");
            {
                let mut state = self.data();
                self.record(&mut state, "prepare");
                if state.stop_during_prepare {
                    state.pid = None;
                    state.last_exit = 1;
                }
            }
            use super::super::source::{UpdateSource, fake::FakeUpdateSource};
            let mut update = FakeUpdateSource::default()
                .download(target, &mut |_, _| {})
                .await?;
            update.installer = Box::new(|_| panic!("test must use its fake bundle"));
            Ok(PreparedUpdate {
                update,
                info: Self::info(target),
            })
        })
    }

    fn daemon_version(&self) -> Result<String, GuiError> {
        Ok(self.data().daemon_version.into())
    }

    fn rollback_scope(&self) -> Result<(PathBuf, PathBuf), GuiError> {
        let dir = self.update_lock.parent().unwrap();
        Ok((dir.join("test-config"), dir.join("test-data")))
    }

    fn confirm_schema<'a>(
        &'a self,
        live_schema: Option<u32>,
        target: &'a BundleInfo,
    ) -> UpdateFuture<'a, Result<bool, GuiError>> {
        Box::pin(async move {
            assert_eq!(target.store_schema, TO_SCHEMA);
            let mut state = self.data();
            self.record(&mut state, "confirm_schema");
            state.confirmed_schemas.push(live_schema);
            if let Some(version) = state.replace_during_confirmation.take() {
                state.bundle = Some(version);
                state.daemon_version = version;
            }
            Ok(state.consent)
        })
    }

    fn restore_kept(&self, kept: &Path, _: &Path, _: &Txn) -> Result<(), GuiError> {
        assert!(kept.is_dir());
        let mut state = self.data();
        assert!(state.disabled);
        self.record(&mut state, "restore_kept");
        fs::rename(kept, &self.bundle).unwrap();
        state.bundle = Some(FROM);
        state.daemon_version = FROM;
        Ok(())
    }
}

impl BundleOps for Fake {
    fn extract(&self, _: &[u8], _: &Path) -> Result<PathBuf, GuiError> {
        panic!("preparation belongs to the host")
    }

    fn read_info_plist(&self, bundle: &Path) -> Result<BundleInfo, GuiError> {
        let state = self.data();
        if bundle == self.bundle && state.bundle_probe_error == Some("plist") {
            return Err(problem(
                Code::Unknown,
                "test_bundle_io",
                "cannot read Info.plist",
            ));
        }
        let version = if bundle != self.bundle && bundle.is_dir() {
            match fs::read_to_string(bundle.join("test-version")).as_deref() {
                Ok(TO) => Some(TO),
                Ok("0.3.2") => Some("0.3.2"),
                _ => Some(FROM),
            }
        } else {
            state.bundle
        };
        version.map(Self::info).ok_or_else(|| {
            let code = if bundle.exists() {
                Code::Corrupt
            } else {
                Code::NoSuchPath
            };
            problem(
                code,
                "fake_bundle_invalid",
                "The fake bundle is missing or invalid",
            )
        })
    }

    fn zip_backup(&self, _: &Path, _: &Path) -> Result<(), GuiError> {
        panic!("preparation belongs to the host")
    }

    fn bundle_identity(
        &self,
        path: &Path,
    ) -> Result<Option<crate::update::bundle::BundleIdentity>, GuiError> {
        match crate::update::bundle::BundleIdentity::at(path) {
            Ok(identity) => Ok(Some(identity)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(GuiError::internal(e.to_string())),
        }
    }

    fn restore_zip_if(
        &self,
        zip: &Path,
        path: &Path,
        guard: &dyn Fn(&BundleInfo) -> Result<crate::update::bundle::RestoreDecision, GuiError>,
    ) -> Result<(), GuiError> {
        match guard(&Self::info(FROM))? {
            crate::update::bundle::RestoreDecision::AlreadyRestored => Ok(()),
            crate::update::bundle::RestoreDecision::Swap { .. } => self.restore_zip(zip, path),
        }
    }

    fn verify_previous_archive(&self, _: &Path, txn: &Txn) -> Result<(), GuiError> {
        assert!(txn.rollback_zip.is_file());
        Ok(())
    }

    fn exchange_previous(
        &self,
        _: &Path,
        bundle: &Path,
        guard: &dyn Fn(&VerifiedBundle) -> Result<VerifiedBundle, GuiError>,
        admit: &dyn Fn(&ExchangeEvidence) -> Result<(), GuiError>,
    ) -> Result<(), ExchangeError> {
        let dir = tempfile::Builder::new()
            .prefix(".git-strata-bundle.")
            .tempdir_in(bundle.parent().unwrap())
            .unwrap();
        let staged = dir.path().join(bundle.file_name().unwrap());
        fs::create_dir(&staged).unwrap();
        let previous = probe_bundle(self, &staged)
            .map_err(|error| ExchangeError::NotActivated(error.into_error()))?;
        let target = guard(&previous).map_err(ExchangeError::NotActivated)?;
        let evidence = ExchangeEvidence {
            staged,
            previous,
            target,
        };
        let _ = dir.keep();
        admit(&evidence).map_err(ExchangeError::Uncertain)?;
        let _ = guard(&evidence.previous).map_err(ExchangeError::NotActivated)?;
        if self.data().exchange_refused {
            return Err(ExchangeError::NotActivated(unexpected()));
        }
        self.swap_previous(bundle, &evidence.staged, TO);
        Ok(())
    }

    fn discard_exchange(&self, _: &Path, evidence: &ExchangeEvidence, _: bool) {
        fs::remove_dir_all(evidence.staged.parent().unwrap()).unwrap();
    }

    fn install(&self, update: VerifiedUpdate) -> tauri_plugin_updater::Result<()> {
        let mut state = self.data();
        // A hot swap replaces the bundle under a hold: loaded, serving, not disabled.
        assert!(state.hold || (state.disabled && !state.loaded && state.pid.is_none()));
        assert_eq!(update.bytes, b"fake app archive");
        self.record(&mut state, "install");
        match state.swap {
            Swap::Replace => {
                state.bundle = Some(TO);
                if !state.hold {
                    state.daemon_version = TO;
                }
                Ok(())
            }
            Swap::Unchanged => Err(tauri_plugin_updater::Error::Io(std::io::Error::other(
                "unchanged",
            ))),
            Swap::Missing | Swap::Kept => {
                state.bundle = None;
                if matches!(state.swap, Swap::Kept) {
                    let kept = self.kept();
                    fs::rename(&self.bundle, &kept).unwrap();
                    Err(tauri_plugin_updater::Error::PreviousAppNotRestored(kept))
                } else {
                    fs::remove_dir(&self.bundle).unwrap();
                    Err(tauri_plugin_updater::Error::Io(std::io::Error::other(
                        "missing",
                    )))
                }
            }
        }
    }

    fn restore_zip(&self, _: &Path, _: &Path) -> Result<(), GuiError> {
        let mut state = self.data();
        assert!(state.disabled && !state.loaded);
        self.record(&mut state, "restore_zip");
        if !state.restore_ok {
            return Err(unexpected());
        }
        fs::create_dir_all(&self.bundle).unwrap();
        state.bundle = Some(FROM);
        state.daemon_version = FROM;
        Ok(())
    }

    fn codesign_verify(&self, bundle: &Path) -> Result<(), GuiError> {
        let state = self.data();
        if bundle == self.bundle && state.bundle_probe_error == Some("codesign") {
            return Err(problem(
                Code::Unknown,
                "test_bundle_io",
                "codesign could not inspect this app",
            ));
        }
        if (bundle == self.bundle && state.bundle.is_some())
            || (bundle != self.bundle && bundle.is_dir())
        {
            Ok(())
        } else {
            Err(problem(
                Code::CheckFailed,
                "bad_codesign",
                "invalid signature",
            ))
        }
    }
}

/// Codex l2r1 #3: a 0.3.4–0.3.6 CLI boots out the new daemon while it waits
/// on the volume prompt (no intent; the daemon records an early SIGTERM).
/// The wait saw the job loaded, so two unloaded reads are a stop: no heal,
/// and the transaction remembers it for a relaunched app.
#[tokio::test]
async fn a_frozen_stop_during_the_installs_permission_wait_is_not_healed() {
    let h = Harness::new();
    let txn = h.record(Phase::WaitingDaemon, false, Some(true));
    h.boot_behind_permission(400);
    h.fake.data().frozen_bootout_at = Some(h.fake.seconds() + 30);
    let scope = h.coordinator.hold().unwrap();
    let mut states = Vec::new();
    let error = h
        .coordinator
        .wait_ready(TO, None, Some(txn), false, None, &mut |s| states.push(s))
        .await
        .unwrap_err();
    drop(scope);
    assert_eq!(error.reason(), Some("cli_stopped"));
    assert!(h.fake.trace().contains(&"frozen_bootout"));
    assert!(!h.fake.trace().contains(&"bootstrap"));
    let txn = h.txn().expect("the txn waits for recovery Start");
    assert!(
        h.coordinator
            .store
            .install_details(&txn)
            .unwrap()
            .loaded_seen
    );
}

/// Codex l2r1 #3: the same stop seen by a relaunched app (the earlier one
/// quit during the wait): the recorded start is not repeated.
#[tokio::test]
async fn a_relaunched_app_does_not_restart_a_landed_start_that_was_stopped() {
    let h = Harness::new();
    let txn = h.record(Phase::WaitingPermission, false, Some(true));
    h.coordinator
        .store
        .edit_install(&txn, None, |details| {
            details.start_requested_ms = Some(unix_millis(h.fake.now()));
            details.loaded_seen = true;
        })
        .unwrap();
    {
        let mut f = h.fake.data();
        f.bundle = Some(TO);
        f.daemon_version = TO;
        f.loaded = false;
        f.pid = None;
    }
    let error = h.app(TO).reconcile(&mut |_| {}).await.unwrap_err();
    assert_eq!(error.reason(), Some("cli_stopped"));
    assert!(!h.fake.trace().contains(&"bootstrap"));
    assert!(h.txn().is_some());
}

fn bootstraps(h: &Harness) -> usize {
    h.fake
        .trace()
        .iter()
        .filter(|op| **op == "bootstrap")
        .count()
}

/// The verified target is installed and its job is not loaded: the next
/// reconcile bootstraps it.
fn unloaded_target(h: &Harness) {
    h.record(Phase::WaitingDaemon, false, Some(true));
    let mut f = h.fake.data();
    f.bundle = Some(TO);
    f.daemon_version = TO;
    f.loaded = false;
    f.pid = None;
}

/// Codex l2r2 #4: the forward bootstrap's child outlives its deadline (the
/// call fails, nothing loaded yet), lands later, and a 0.3.4–0.3.6 CLI boots
/// the job out before the daemon ran. The relaunched app does not start it
/// again: the dispatch was journaled before it ran, and its outcome is
/// uncertain. Recovery Start still starts it.
#[tokio::test]
async fn a_late_landing_forward_bootstrap_that_was_stopped_is_not_repeated() {
    let h = Harness::new();
    unloaded_target(&h);
    h.fake.data().bootstrap_times_out = true;
    assert!(h.app(TO).reconcile(&mut |_| {}).await.is_err());
    assert_eq!(bootstraps(&h), 1);
    {
        // The child lands, then the frozen CLI's bootout unloads the job.
        let mut f = h.fake.data();
        f.bootstrap_times_out = false;
        f.outstanding = false;
        f.loaded = false;
    }
    let error = h.app(TO).reconcile(&mut |_| {}).await.unwrap_err();
    assert_eq!(error.reason(), Some("cli_stopped"));
    assert_eq!(bootstraps(&h), 1);
    assert!(h.txn().is_some());
}

/// Codex l2r3 #2: as above, but the late landing and the frozen CLI's
/// bootout both happen before the app classifies the timed-out call (no
/// child outstanding, no job). The timeout's outcome stays uncertain: the
/// dispatch evidence is kept and the relaunched app does not start it.
#[tokio::test]
async fn a_timed_out_forward_bootstrap_stopped_before_classification_is_not_repeated() {
    let h = Harness::new();
    unloaded_target(&h);
    h.fake.data().bootstrap_times_out_settled = true;
    assert!(h.app(TO).reconcile(&mut |_| {}).await.is_err());
    assert_eq!(bootstraps(&h), 1);
    let txn = h.txn().unwrap();
    assert!(
        h.coordinator
            .store
            .install_details(&txn)
            .unwrap()
            .launch_dispatched
    );
    h.fake.data().bootstrap_times_out_settled = false;
    let error = h.app(TO).reconcile(&mut |_| {}).await.unwrap_err();
    assert_eq!(error.reason(), Some("cli_stopped"));
    assert_eq!(bootstraps(&h), 1);
    assert!(h.txn().is_some());
}

/// Codex l2r2 #4 crash point: the app dies right after the forward
/// bootstrap landed, before it recorded the outcome; a frozen CLI then
/// boots the job out. The relaunched app does not start it again.
#[tokio::test]
async fn a_crash_right_after_the_forward_bootstrap_landed_keeps_a_frozen_stop() {
    let h = Harness::new();
    unloaded_target(&h);
    h.fake.data().crash_after_bootstrap = true;
    assert!(h.app(TO).reconcile(&mut |_| {}).await.is_err());
    assert_eq!(bootstraps(&h), 1);
    {
        let mut f = h.fake.data();
        f.crash_after_bootstrap = false;
        f.loaded = false;
        f.pid = None;
        f.boot_at = None;
    }
    let error = h.app(TO).reconcile(&mut |_| {}).await.unwrap_err();
    assert_eq!(error.reason(), Some("cli_stopped"));
    assert_eq!(bootstraps(&h), 1);
    assert!(h.txn().is_some());
}

/// A forward bootstrap that failed outright (its child exited, nothing
/// loaded) landed nothing: the next reconcile bootstraps again.
#[tokio::test]
async fn a_forward_bootstrap_that_failed_outright_is_retried() {
    let h = Harness::new();
    unloaded_target(&h);
    h.fake.data().bootstrap_fails = true;
    assert!(h.app(TO).reconcile(&mut |_| {}).await.is_err());
    h.fake.data().bootstrap_fails = false;
    let _ = h.app(TO).reconcile(&mut |_| {}).await;
    assert_eq!(bootstraps(&h), 2);
}

/// Codex l2r2 #5: the plist is replaced after Install validated it, while
/// its start waits inside the launch gate. Validated again right before
/// bootstrap, it is refused: nothing loads, the txn stays.
#[tokio::test]
async fn a_plist_replaced_inside_the_gate_is_never_bootstrapped_by_install() {
    let h = Harness::new();
    unloaded_target(&h);
    let config = h._dir.path().join("cfg");
    fs::create_dir_all(&config).unwrap();
    {
        let mut f = h.fake.data();
        f.config_dir = Some(config);
        f.replace_plist_on_settle = true;
    }
    let error = h.app(TO).reconcile(&mut |_| {}).await.unwrap_err();
    assert_eq!(error.reason(), Some("test_plist_replaced"));
    assert!(h.fake.data().plist_replaced, "replaced inside the gate");
    assert_eq!(bootstraps(&h), 0);
    assert!(h.txn().is_some());
}

/// Codex l2r1 #7: the started daemon reports its running image's hash and
/// it is not the installed target's: the update is never `Updated` (the
/// txn stays for recovery). The same hash in another case is.
#[tokio::test]
async fn a_daemon_running_another_image_is_never_updated() {
    for (running, updated) in [("bbbbbbbb", false), ("AAAAAAAA", true)] {
        let h = Harness::new();
        h.record(Phase::WaitingDaemon, false, Some(true));
        {
            let mut f = h.fake.data();
            f.bundle = Some(TO);
            f.daemon_version = TO;
            f.bundled_cdhash = Some("aaaaaaaa");
            f.running_cdhash = Some(running);
        }
        let result = h.app(TO).reconcile(&mut |_| {}).await;
        if updated {
            assert_eq!(result.unwrap(), Some(InstallOutcome::Updated));
            assert!(h.txn().is_none());
        } else {
            let error = result.unwrap_err();
            assert_eq!(error.detail["reason"], "daemon_cdhash", "{error:?}");
            assert!(h.txn().is_some());
        }
    }
}

/// Slice 1b: Install's own start runs under the launch gate. A CLI stop
/// recorded while the swapped app relaunches is honored: no bootstrap, the
/// txn stays open, and it completes once the stop is withdrawn.
#[tokio::test]
async fn a_cli_stop_during_the_relaunch_holds_the_installs_start() {
    let h = Harness::new();
    let config = h._dir.path().join("cfg");
    fs::create_dir_all(&config).unwrap();
    h.fake.data().config_dir = Some(config.clone());
    assert_eq!(
        h.coordinator
            .install(TO, Some(TO_SCHEMA), &mut |_| {})
            .await
            .unwrap(),
        InstallOutcome::Relaunch
    );
    fs::write(config.join(crate::update::registration::STOP_INTENT), b"{}").unwrap();
    let app = h.app(h.fake.data().bundle.unwrap_or(FROM));
    let mut states = Vec::new();
    let error = app.reconcile(&mut |s| states.push(s)).await.unwrap_err();
    assert_eq!(error.reason(), Some("cli_stopped"));
    assert!(!h.fake.trace().contains(&"bootstrap"));
    // The dialog shows the failure, with recovery Start beside it.
    assert!(matches!(
        states.last(),
        Some(UpdateState::DaemonFailed { reason }) if reason == "cli_stopped"
    ));
    assert!(h.txn().is_some(), "the txn waits for Start");
    // Codex l2r1 #7: the target is verified and unloaded, so recovery
    // offers Start; that user action clears the intent under the gate and
    // bootstraps (no kickstart of an unloaded job), completing the update.
    let txn = h.txn().unwrap();
    let root = h.fake.bundle.clone();
    assert_eq!(
        app.recovery(&txn, &config, &root).await.unwrap()["start"],
        true
    );
    app.start_recovery(at_click(&app).await, &config, &root, &mut |_| {})
        .await
        .unwrap();
    assert!(h.txn().is_none(), "Updated");
    assert!(
        !config
            .join(crate::update::registration::STOP_INTENT)
            .exists()
    );
    let trace = h.fake.trace();
    assert!(trace.contains(&"bootstrap"), "{trace:?}");
    assert!(!trace.contains(&"kickstart"), "{trace:?}");
}

/// Codex l2r3 #1: the CLI stop is issued after the recovery Start click,
/// in its gap between the two unloaded samples. Only the stop observed at
/// the click is lifted: this one holds, nothing is bootstrapped.
#[tokio::test]
async fn a_cli_stop_after_the_recovery_start_click_holds() {
    let h = Harness::new();
    let config = h._dir.path().join("cfg");
    fs::create_dir_all(&config).unwrap();
    h.fake.data().config_dir = Some(config.clone());
    assert_eq!(
        h.coordinator
            .install(TO, Some(TO_SCHEMA), &mut |_| {})
            .await
            .unwrap(),
        InstallOutcome::Relaunch
    );
    let intent = config.join(crate::update::registration::STOP_INTENT);
    fs::write(&intent, b"{}").unwrap();
    let app = h.app(h.fake.data().bundle.unwrap_or(FROM));
    let error = app.reconcile(&mut |_| {}).await.unwrap_err();
    assert_eq!(error.reason(), Some("cli_stopped"));
    let root = h.fake.bundle.clone();
    h.fake.data().stop_on_sleep = true;
    let error = app
        .start_recovery(at_click(&app).await, &config, &root, &mut |_| {})
        .await
        .unwrap_err();
    assert!(!h.fake.data().stop_on_sleep, "the stop ran in the gap");
    assert_eq!(error.reason(), Some("cli_stopped"), "{error:?}");
    assert_eq!(fs::read(&intent).unwrap(), b"{\"pid\":9}\n");
    assert!(!h.fake.trace().contains(&"bootstrap"));
    assert!(h.txn().is_some(), "the txn still waits for Start");
}

/// Codex l3r1 #1: the click's stop sample with no preflight.
async fn at_click(c: &InstallCoordinator) -> StopAtClick {
    c.after_click(async { Ok(()) }).await.unwrap().0
}

/// Codex l3r1 #1: the CLI stop is issued while the recovery Start command
/// discovers its rollback scope, before the coordinator runs. That stop is
/// newer than the click: it holds, nothing is bootstrapped.
#[tokio::test]
async fn a_cli_stop_during_the_recovery_start_preflight_holds() {
    let h = Harness::new();
    let config = h._dir.path().join("cfg");
    fs::create_dir_all(&config).unwrap();
    h.fake.data().config_dir = Some(config.clone());
    assert_eq!(
        h.coordinator
            .install(TO, Some(TO_SCHEMA), &mut |_| {})
            .await
            .unwrap(),
        InstallOutcome::Relaunch
    );
    let intent = config.join(crate::update::registration::STOP_INTENT);
    fs::write(&intent, b"{}").unwrap();
    let app = h.app(h.fake.data().bundle.unwrap_or(FROM));
    let error = app.reconcile(&mut |_| {}).await.unwrap_err();
    assert_eq!(error.reason(), Some("cli_stopped"));
    let root = h.fake.bundle.clone();
    // The barrier is scope discovery itself: the coordinator polls the
    // preflight only after its stop sample, and the current CLI stops the
    // unloaded target (`already:true`) and records a new intent inside it.
    let preflight = async {
        fs::write(&intent, b"{\"pid\":9}\n").unwrap();
        Ok((config.clone(), root.clone()))
    };
    let (at_click, (config, root)) = app.after_click(preflight).await.unwrap();
    let error = app
        .start_recovery(at_click, &config, &root, &mut |_| {})
        .await
        .unwrap_err();
    assert_eq!(error.reason(), Some("cli_stopped"), "{error:?}");
    assert_eq!(
        fs::read(&intent).unwrap(),
        b"{\"pid\":9}\n",
        "the marker survives"
    );
    assert!(!h.fake.trace().contains(&"bootstrap"));
    assert!(!h.fake.trace().contains(&"kickstart"));
    assert!(h.txn().is_some(), "the txn still waits for Start");
}

/// Codex l2r1 #7: a frozen CLI's stop of the landed start (no intent):
/// recovery Start restarts it once the user asks.
#[tokio::test]
async fn recovery_start_restarts_a_landed_start_that_was_stopped() {
    let h = Harness::new();
    let txn = h.record(Phase::WaitingPermission, false, Some(true));
    h.coordinator
        .store
        .edit_install(&txn, None, |details| {
            details.start_requested_ms = Some(unix_millis(h.fake.now()));
            details.loaded_seen = true;
        })
        .unwrap();
    {
        let mut f = h.fake.data();
        f.bundle = Some(TO);
        f.daemon_version = TO;
        f.loaded = false;
        f.pid = None;
    }
    let app = h.app(TO);
    assert_eq!(
        app.reconcile(&mut |_| {}).await.unwrap_err().reason(),
        Some("cli_stopped")
    );
    let txn = h.txn().unwrap();
    let dir = h.fake.bundle.clone();
    assert_eq!(app.recovery(&txn, &dir, &dir).await.unwrap()["start"], true);
    app.start_recovery(at_click(&app).await, &dir, &dir, &mut |_| {})
        .await
        .unwrap();
    assert!(h.txn().is_none(), "Updated");
    assert_eq!(
        h.fake
            .trace()
            .iter()
            .filter(|op| **op == "bootstrap")
            .count(),
        1
    );
}

#[tokio::test]
async fn swaps_under_the_fence_and_only_reconcile_clears_the_txn() {
    let h = Harness::new();
    h.fake.data().close_error = Some(json!({"message": "closing a handle failed"}));
    let mut states = Vec::new();
    assert_eq!(
        h.coordinator
            .install(TO, Some(TO_SCHEMA), &mut |s| states.push(s))
            .await
            .unwrap(),
        InstallOutcome::Relaunch
    );
    assert_eq!(
        h.fake.trace(),
        [
            "prepare", "acquire", "seal", "disable", "bootout", "install", "enable",
        ]
    );
    assert!(states.iter().any(|state| matches!(
        state,
        UpdateState::StopDetail {
            close_error: Some(_),
            ..
        }
    )));
    assert_eq!(h.txn().unwrap().phase, "relaunching");
    let error = h.coordinator.reconcile(&mut |_| {}).await.unwrap_err();
    assert_eq!(error.reason(), Some("update_app_version"));
    assert_eq!(h.txn().unwrap().phase, "relaunching");
    assert_eq!(h.reconcile().await, InstallOutcome::Updated);
    assert!(h.txn().is_none());
    assert_eq!(
        h.fake
            .trace()
            .iter()
            .filter(|op| **op == "bootstrap")
            .count(),
        1
    );
}

#[tokio::test]
async fn preparation_rechecks_the_signed_schema_after_the_daemon_goes_down() {
    for consent in [false, true] {
        let h = Harness::new();
        {
            let mut f = h.fake.data();
            f.stop_during_prepare = true;
            f.retained_schema = None;
            f.consent = consent;
        }
        let outcome = h
            .coordinator
            .install(TO, Some(TO_SCHEMA), &mut |_| {})
            .await;
        assert_eq!(h.fake.data().confirmed_schemas, [None]);
        assert!(!h.fake.trace().contains(&"acquire"));
        if consent {
            assert_eq!(outcome.unwrap(), InstallOutcome::Relaunch);
            assert!(h.txn().unwrap().from_daemon.is_none());
        } else {
            assert_eq!(
                outcome.unwrap_err().reason(),
                Some("update_schema_not_confirmed")
            );
            assert_eq!(h.fake.trace(), ["prepare", "confirm_schema"]);
            assert!(h.txn().is_none());
        }
    }
}

#[tokio::test]
async fn rejects_disabled_foreign_and_version_drift_before_the_backup_or_drain() {
    for (disabled, pid, bundled, answering, feature, reason) in [
        (true, None, FROM, FROM, true, "agent_disabled"),
        (false, Some(999), FROM, FROM, true, "daemon_identity"),
        (false, None, FROM, FROM, false, "daemon_too_old"),
        (false, None, TO, FROM, true, "daemon_restart_required"),
        (false, None, FROM, TO, true, "daemon_bundle_version"),
    ] {
        let h = Harness::new();
        {
            let mut f = h.fake.data();
            f.disabled = disabled;
            f.answering_pid = pid;
            f.daemon_version = bundled;
            f.answering_version = Some(answering);
            f.feature = feature;
        }
        let e = h
            .coordinator
            .install(TO, None, &mut |_| {})
            .await
            .unwrap_err();
        assert_eq!(e.reason(), Some(reason));
        assert!(h.fake.trace().is_empty());
        assert!(h.txn().is_none());
    }
}

#[tokio::test]
async fn an_unresolved_move_refuses_install_before_preparation() {
    let h = Harness::new();
    h.coordinator
        .store
        .edit_document(|document| {
            document.insert("move".into(), json!({"phase": "bootout"}));
            Ok(())
        })
        .unwrap();
    let error = h
        .coordinator
        .install(TO, Some(TO_SCHEMA), &mut |_| {})
        .await
        .unwrap_err();
    assert_eq!(error.reason(), Some("update_move_pending"));
    assert!(h.fake.trace().is_empty());
    assert!(h.txn().is_none());
}

#[tokio::test]
async fn renews_drain_and_cancel_releases_the_lease_without_a_seal() {
    let h = Harness::new();
    h.fake.data().drain_busy_until = 90;
    let mut saw_holders = false;
    let mut requested = false;
    let result = h
        .coordinator
        .install(TO, Some(TO_SCHEMA), &mut |state| {
            if let UpdateState::Draining {
                inflight,
                background,
                ..
            } = state
            {
                saw_holders |= inflight == [json!({"phase": "confirming", "kind": "request"})]
                    && background.len() == 1;
                if h.fake.seconds() >= 35 && !requested {
                    h.coordinator.cancel().unwrap();
                    requested = true;
                }
            }
        })
        .await
        .unwrap();
    assert!(saw_holders);
    assert_eq!(result, InstallOutcome::Cancelled);
    assert_eq!(h.fake.trace(), ["prepare", "acquire", "renew", "release"]);
    assert_eq!(
        h.fake
            .data()
            .calls
            .iter()
            .find(|(op, _)| *op == "renew")
            .unwrap()
            .1,
        30
    );
    assert!(h.txn().is_none());
}

#[tokio::test]
async fn soft_phase_waits_without_a_lease_until_quiet_then_seals() {
    let h = Harness::new();
    h.fake.data().prepare_feature = true;
    h.fake.data().drain_busy_until = 5;
    assert_eq!(h.install().await, InstallOutcome::Relaunch);
    let calls = h.fake.data().calls.clone();
    let at = |op: &str| calls.iter().find(|(o, _)| *o == op).map(|(_, t)| *t);
    let soft = at("soft_on").expect("soft phase started");
    let acquire = at("acquire").expect("lease taken");
    assert!(soft < acquire && acquire >= 5, "{calls:?}");
    // The seal ends the daemon; no soft_off is sent.
    assert!(at("soft_off").is_none(), "{calls:?}");
    assert!(!h.fake.trace().contains(&"release"));
}

#[tokio::test]
async fn soft_phase_has_no_time_limit_and_shows_how_long_it_has_waited() {
    let h = Harness::new();
    h.fake.data().prepare_feature = true;
    // Far past the restart's 180 s DRAIN_WAIT: a long push is waited for.
    h.fake.data().drain_busy_until = 600;
    let mut waited = 0;
    let outcome = h
        .coordinator
        .install(TO, Some(TO_SCHEMA), &mut |state| {
            if let UpdateState::Draining { waited_s, .. } = state {
                waited = waited.max(waited_s);
            }
        })
        .await
        .unwrap();
    assert_eq!(outcome, InstallOutcome::Relaunch);
    let calls = h.fake.data().calls.clone();
    let acquire = calls.iter().find(|(o, _)| *o == "acquire").unwrap().1;
    assert!(acquire >= 600, "no lease while the work runs: {calls:?}");
    assert!(waited >= 595, "the dialog shows the wait: {waited}");
    let renewals = calls.iter().filter(|(o, _)| *o == "soft_on").count();
    assert!(
        renewals >= 20,
        "the soft phase is renewed every 30 s: {renewals}"
    );
    assert!(!h.fake.trace().contains(&"release"));
}

/// Codex r2 #4: a passive wait lets go of the lifecycle lock while the
/// transaction owns the daemon, and takes it back (revalidated) before the
/// next step; with no open transaction it never lets go.
#[tokio::test]
async fn a_passive_wait_lets_go_of_the_lifecycle_lock_only_while_a_txn_owns_it() {
    let h = Harness::new();
    let c = &h.coordinator;
    let txn = h.record(Phase::Draining, true, Some(true));
    let scope = c.hold().unwrap();
    assert!(c.lifecycle.try_lock().is_err(), "held for steps");
    let ticket = c.let_go().unwrap();
    assert!(ticket.is_some());
    assert!(c.lifecycle.try_lock().is_ok(), "free across the wait");
    c.take_back(ticket).await.unwrap();
    assert!(
        c.lifecycle.try_lock().is_err(),
        "held again before the next step"
    );
    // The transaction went away during the wait: the flow stops.
    let ticket = c.let_go().unwrap();
    c.store.clear(&txn).unwrap();
    assert_eq!(
        c.take_back(ticket).await.unwrap_err().reason(),
        Some("update_txn_unexpected")
    );
    drop(scope);
    assert!(c.lifecycle.try_lock().is_ok(), "the flow's end frees it");
    // No open transaction: it keeps the lock (nothing owns the daemon).
    let scope = c.hold().unwrap();
    assert!(c.let_go().unwrap().is_none());
    assert!(c.lifecycle.try_lock().is_err());
    drop(scope);
    // Not holding: nothing to let go of.
    h.record(Phase::Draining, true, Some(true));
    assert!(c.let_go().unwrap().is_none());
}

/// Codex r3 #4 (mythos slice 13): the lock returns only to the flow that
/// let go of it. Another transaction ID, a changed phase or a new rollback
/// attempt is refused with `update_owner_changed`; this App's own Cancel
/// moving the phase to `cancel_after_stop` is not.
#[tokio::test]
async fn take_back_refuses_another_transaction_id() {
    let h = Harness::new();
    let c = &h.coordinator;
    let txn = h.record(Phase::Draining, true, Some(true));
    let _scope = c.hold().unwrap();
    let ticket = c.let_go().unwrap();
    c.store.clear(&txn).unwrap();
    h.record(Phase::Draining, true, Some(true));
    let error = c.take_back(ticket).await.unwrap_err();
    assert_eq!(error.reason(), Some("update_owner_changed"));
    assert!(c.lifecycle.try_lock().is_err(), "held until the flow ends");
}

#[tokio::test]
async fn take_back_refuses_a_changed_phase() {
    let h = Harness::new();
    let c = &h.coordinator;
    let mut txn = h.record(Phase::WaitingPermission, false, Some(true));
    let _scope = c.hold().unwrap();
    let ticket = c.let_go().unwrap();
    txn.phase = Phase::WaitingDaemon.name().into();
    c.store.save(&txn).unwrap();
    let error = c.take_back(ticket).await.unwrap_err();
    assert_eq!(error.reason(), Some("update_owner_changed"));
    assert_eq!(error.detail["expected"]["phase"], "waiting_permission");
    assert_eq!(error.detail["found"]["phase"], "waiting_daemon");
}

#[tokio::test]
async fn take_back_accepts_this_apps_own_cancel_after_stop() {
    let h = Harness::new();
    let c = &h.coordinator;
    let mut txn = h.record(Phase::Stopping, true, Some(true));
    let _scope = c.hold().unwrap();
    let ticket = c.let_go().unwrap();
    txn.phase = Phase::CancelAfterStop.name().into();
    c.store.save(&txn).unwrap();
    // Not requested by this App: someone else changed it.
    assert_eq!(
        c.take_back(ticket.clone()).await.unwrap_err().reason(),
        Some("update_owner_changed")
    );
    c.set_cancel(CancelMode::SealedStop, true);
    c.let_go().unwrap();
    c.take_back(ticket).await.unwrap();
}

#[tokio::test]
async fn take_back_refuses_a_new_rollback_attempt() {
    let h = Harness::new();
    let c = &h.coordinator;
    let txn = h.record(Phase::WaitingDaemon, true, Some(true));
    let (config, root) = prepare_explicit_rollback(&h, &txn);
    let scope = c.hold().unwrap();
    let ticket = c.let_go().unwrap();
    assert!(ticket.as_ref().unwrap().rollback.is_none());
    // A rollback attempt appears while the lock is free.
    let parent_id = c.store.id(&txn).unwrap();
    c.store
        .begin_rollback(
            &txn,
            &parent_id,
            RollbackSubject::NoPid,
            c.rollback_scope(&config, &root),
        )
        .unwrap();
    let error = c.take_back(ticket).await.unwrap_err();
    assert_eq!(error.reason(), Some("update_owner_changed"));
    drop(scope);
}

#[tokio::test]
async fn work_admitted_just_before_the_lease_does_not_keep_writes_fenced() {
    let h = Harness::new();
    h.fake.data().prepare_feature = true;
    h.fake.data().drain_busy_until = 5;
    h.fake.data().busy_on_acquire = Some(120);
    assert_eq!(h.install().await, InstallOutcome::Relaunch);
    let calls = h.fake.data().calls.clone();
    let at = |op: &str| -> Vec<u64> {
        calls
            .iter()
            .filter(|(o, _)| *o == op)
            .map(|(_, t)| *t)
            .collect()
    };
    let (acquires, releases) = (at("acquire"), at("release"));
    assert_eq!(acquires.len(), 2, "{calls:?}");
    assert_eq!(releases.len(), 1, "{calls:?}");
    // The lease lets go after LEASE_PATIENCE, long before the work ends...
    assert!(releases[0] - acquires[0] <= 12, "{calls:?}");
    // ...the soft phase carries the wait, and the lease comes back once quiet.
    assert!(at("soft_on").iter().any(|t| *t > releases[0]), "{calls:?}");
    assert!(acquires[1] >= acquires[0] + 120, "{calls:?}");
    let seals = at("seal");
    assert!(
        !seals.is_empty() && seals.iter().all(|t| *t >= acquires[1]),
        "{calls:?}"
    );
}

/// Codex l2r1 #8: an Install that loses ownership during the soft phase's
/// wait (another transaction took over while the lock was let go) stops
/// without ending the soft phase: `prepare:false` carries no owner and would
/// clear the successor's. The whole install call path.
#[tokio::test]
async fn an_install_that_loses_ownership_leaves_the_successors_soft_phase_alone() {
    let h = Harness::new();
    h.fake.data().prepare_feature = true;
    h.fake.data().drain_busy_until = 90;
    h.fake.data().replace_txn_in_soft_wait = true;
    let error = h
        .coordinator
        .install(TO, Some(TO_SCHEMA), &mut |_| {})
        .await
        .unwrap_err();
    assert!(!h.fake.data().replace_txn_in_soft_wait, "replaced");
    assert_eq!(error.reason(), Some("update_owner_changed"));
    let trace = h.fake.trace();
    assert!(trace.contains(&"soft_on"), "{trace:?}");
    assert!(!trace.contains(&"soft_off"), "{trace:?}");
    assert!(h.fake.data().prepared, "the successor's preparation stays");
    assert!(h.txn().is_some(), "the successor's transaction stays");
}

#[tokio::test]
async fn cancel_in_the_soft_phase_ends_it_without_any_lease() {
    let h = Harness::new();
    h.fake.data().prepare_feature = true;
    h.fake.data().drain_busy_until = 90;
    let mut requested = false;
    let outcome = h
        .coordinator
        .install(TO, Some(TO_SCHEMA), &mut |state| {
            if matches!(state, UpdateState::Draining { .. }) && h.fake.seconds() >= 3 && !requested
            {
                h.coordinator.cancel().unwrap();
                requested = true;
            }
        })
        .await
        .unwrap();
    assert_eq!(outcome, InstallOutcome::Cancelled);
    let trace = h.fake.trace();
    assert!(
        trace.contains(&"soft_on") && trace.contains(&"soft_off"),
        "{trace:?}"
    );
    assert!(!trace.contains(&"acquire"), "{trace:?}");
    assert!(!h.fake.data().prepared);
    assert!(h.txn().is_none());
}

#[tokio::test]
async fn cancelling_with_an_expired_drain_lease_finishes_without_sealing() {
    let h = Harness::new();
    h.fake.data().drain_busy_until = 90;
    let outcome = h
        .coordinator
        .install(TO, Some(TO_SCHEMA), &mut |state| {
            if matches!(state, UpdateState::Draining { .. }) {
                h.fake.data().lease = false;
                h.coordinator.cancel().unwrap();
            }
        })
        .await
        .unwrap();
    assert_eq!(outcome, InstallOutcome::Cancelled);
    assert_eq!(h.fake.trace(), ["prepare", "acquire", "release"]);
    assert!(h.txn().is_none());
}

#[tokio::test]
async fn seal_not_idle_or_lost_retries_from_drain() {
    for reason in ["not_idle", "lease_lost", "reply_lost"] {
        let h = Harness::new();
        h.fake.data().seal_race = Some(reason);
        assert_eq!(h.install().await, InstallOutcome::Relaunch);
        let trace = h.fake.trace();
        assert_eq!(trace.iter().filter(|op| **op == "seal").count(), 2);
        assert_eq!(trace.iter().filter(|op| **op == "bootout").count(), 1);
    }
}

#[tokio::test]
async fn clean_exit_with_lost_seal_reply_requires_two_fenced_samples() {
    let h = Harness::new();
    h.fake.data().seal_race = Some("clean_reply_lost");
    assert_eq!(h.install().await, InstallOutcome::Relaunch);
    let f = h.fake.data();
    let disable = f.calls.iter().position(|(op, _)| *op == "disable").unwrap();
    let bootout = f.calls.iter().position(|(op, _)| *op == "bootout").unwrap();
    let samples = &f.calls[disable + 1..bootout];
    assert_eq!(samples.len(), 2);
    assert!(samples.iter().all(|(op, _)| *op == "print"));
    assert!(samples[1].1 - samples[0].1 >= NO_PID_GAP.as_secs());
}

#[tokio::test]
async fn clean_exit_of_a_respawn_after_seal_requires_two_fenced_samples() {
    let h = Harness::new();
    h.fake.data().stop = Stop::RespawnExitsClean;
    assert_eq!(h.install().await, InstallOutcome::Relaunch);
    let f = h.fake.data();
    let disable = f.calls.iter().position(|(op, _)| *op == "disable").unwrap();
    let bootout = f.calls.iter().position(|(op, _)| *op == "bootout").unwrap();
    assert!(f.calls[..disable].contains(&("loop_probe", 1)));
    let samples = &f.calls[disable + 1..bootout];
    assert_eq!(samples.len(), 2);
    assert!(samples.iter().all(|(op, _)| *op == "print"));
    assert!(samples[1].1 - samples[0].1 >= NO_PID_GAP.as_secs());
}

#[tokio::test]
async fn retries_a_transient_stop_read_without_abandoning_the_sealed_daemon() {
    let h = Harness::new();
    h.fake.data().transient_fence_failures = 1;
    let outcome = h
        .coordinator
        .install(TO, None, &mut |state| {
            if state == UpdateState::Stopping {
                h.fake.data().transient_print_failures = 1;
            }
        })
        .await
        .unwrap();
    assert_eq!(outcome, InstallOutcome::Relaunch);
    assert!(h.fake.trace().ends_with(&["bootout", "install", "enable"]));
    // The relaunched app refreshes the plist and bootstraps.
    assert_eq!(h.fake.refreshes.load(AtomicOrdering::SeqCst), 0);
    assert_eq!(h.reconcile().await, InstallOutcome::Updated);
    assert!(
        h.fake
            .trace()
            .ends_with(&["bootout", "install", "enable", "bootstrap"])
    );
    assert_eq!(h.fake.refreshes.load(AtomicOrdering::SeqCst), 1);
}

#[tokio::test]
async fn retries_the_first_fence_read_after_sealed_stop() {
    let h = Harness::new();
    h.fake.data().close_error = Some(json!("close reported a warning"));
    let outcome = h
        .coordinator
        .install(TO, None, &mut |state| {
            if matches!(
                state,
                UpdateState::StopDetail {
                    close_error: Some(_),
                    ..
                }
            ) {
                h.fake.data().transient_enabled_failures = 1;
            }
        })
        .await
        .unwrap();
    assert_eq!(outcome, InstallOutcome::Relaunch);
    assert!(
        h.fake
            .trace()
            .ends_with(&["disable", "bootout", "install", "enable"])
    );
}

#[tokio::test]
async fn busy_lock_after_unload_keeps_the_fence_until_a_quiet_reconcile() {
    let h = Harness::new();
    h.fake.data().lock_busy_after_unload = true;
    assert_eq!(h.install().await, InstallOutcome::FenceUncertain);
    let txn = h.txn().unwrap();
    assert_eq!(txn.phase, Phase::Bootout.name());
    assert_eq!(txn.was_enabled, Some(true));
    assert!(h.fake.data().disabled);

    assert_eq!(h.reconcile().await, InstallOutcome::FenceUncertain);
    assert_eq!(h.txn(), Some(txn));
    assert!(h.fake.data().disabled);
    assert!(h.fake.trace().ends_with(&["disable", "bootout"]));
    assert!(!h.fake.trace().contains(&"install"));

    h.fake.data().lock_busy = false;
    assert_eq!(
        h.reconcile().await,
        InstallOutcome::Interrupted { from: FROM.into() }
    );
    assert!(
        h.fake
            .trace()
            .ends_with(&["bootout", "enable", "bootstrap"])
    );
    assert!(h.txn().is_none());
}

async fn assert_unloaded_recovery_keeps_fence_while_lock_held(phase: Phase) {
    let h = Harness::new();
    let txn = h.record(phase, true, Some(true));
    {
        let mut f = h.fake.data();
        f.loaded = false;
        f.disabled = true;
        f.pid = None;
        f.lock_busy = true;
    }

    assert_eq!(h.reconcile().await, InstallOutcome::FenceUncertain);
    assert_eq!(h.txn(), Some(txn));
    assert!(h.fake.data().disabled);
    assert!(h.fake.trace().is_empty());

    h.fake.data().lock_busy = false;
    assert_eq!(
        h.reconcile().await,
        InstallOutcome::Interrupted { from: FROM.into() }
    );
    assert_eq!(h.fake.trace(), ["enable", "bootstrap"]);
    assert!(h.txn().is_none());
}

#[tokio::test]
async fn installing_recovery_keeps_fence_while_lock_held() {
    assert_unloaded_recovery_keeps_fence_while_lock_held(Phase::Installing).await;
}

#[tokio::test]
async fn unloaded_fencing_recovery_keeps_fence_while_lock_held() {
    assert_unloaded_recovery_keeps_fence_while_lock_held(Phase::Fencing).await;
}

#[tokio::test]
async fn interrupted_recovery_keeps_fence_while_lock_held() {
    assert_unloaded_recovery_keeps_fence_while_lock_held(Phase::Interrupted).await;
}

#[tokio::test]
async fn inconclusive_inspection_before_swap_reports_recovery_and_keeps_the_fence() {
    let h = Harness::new();
    h.fake.data().bundle_probe_error_on_bootout = true;
    let mut states = Vec::new();
    let error = h
        .coordinator
        .install(TO, None, &mut |state| states.push(state))
        .await
        .unwrap_err();
    assert_eq!(error.reason(), Some("test_bundle_io"));
    assert_eq!(states.last(), Some(&UpdateState::RestoreFailed));
    assert!(h.fake.trace().ends_with(&["disable", "bootout"]));
    assert!(h.fake.data().disabled);
    assert_eq!(h.txn().unwrap().phase, "bootout");
}

#[tokio::test]
async fn not_serving_accepts_nonzero_exit_and_cancels_by_reenabling() {
    for cancel in [false, true] {
        let h = Harness::new();
        {
            let mut f = h.fake.data();
            f.pid = None;
            f.last_exit = 17;
        }
        let result = h
            .coordinator
            .install(TO, Some(TO_SCHEMA), &mut |state| {
                if cancel && state == UpdateState::Stopping {
                    h.coordinator.cancel().unwrap();
                }
            })
            .await
            .unwrap();
        let trace = h.fake.trace();
        assert!(!trace.contains(&"acquire"));
        assert!(!trace.contains(&"kickstart"));
        assert!(!h.fake.data().disabled);
        if cancel {
            assert_eq!(result, InstallOutcome::Cancelled);
            assert_eq!(trace, ["prepare"]);
            assert!(h.txn().is_none());
        } else {
            assert_eq!(result, InstallOutcome::Relaunch);
            let f = h.fake.data();
            let at = |name| f.calls.iter().find(|(op, _)| *op == name).unwrap().1;
            assert!(at("prepare") >= 5);
            assert!(at("bootout") - at("disable") >= 5);
            assert!(h.txn().unwrap().from_daemon.is_none());
        }
    }
}

#[tokio::test]
async fn pid_appearing_after_disable_is_drained_before_any_bootout() {
    let h = Harness::new();
    {
        let mut f = h.fake.data();
        f.pid = None;
        f.last_exit = 1;
        f.pending_on_disable = true;
    }
    assert_eq!(h.install().await, InstallOutcome::Relaunch);
    assert_eq!(
        h.fake.trace(),
        [
            "prepare", "disable", "enable", "acquire", "seal", "disable", "bootout", "install",
            "enable",
        ]
    );
}

#[tokio::test]
async fn slow_sealed_cancel_is_saved_then_waits_for_exit_and_kickstarts() {
    let h = Harness::new();
    h.fake.data().stop = Stop::Clean(130);
    let mut saw_slow = false;
    let result = h
        .coordinator
        .install(TO, Some(TO_SCHEMA), &mut |state| {
            if !saw_slow && matches!(state, UpdateState::StopDetail { slow: true, .. }) {
                assert_eq!(h.fake.seconds(), 120);
                h.coordinator.cancel().unwrap();
                assert_eq!(h.txn().unwrap().phase, "cancel_after_stop");
                saw_slow = true;
            }
        })
        .await
        .unwrap();
    assert!(saw_slow);
    assert_eq!(result, InstallOutcome::Cancelled);
    assert_eq!(h.fake.trace(), ["prepare", "acquire", "seal", "kickstart"]);
    assert_eq!(h.fake.seconds(), 130);
    assert!(h.txn().is_none());
}

#[tokio::test]
async fn step_seven_never_boots_out_an_unsealed_respawn() {
    for cancel in [false, true] {
        let h = Harness::new();
        h.fake.data().stop = Stop::Respawn;
        let mut requested = false;
        let outcome = h
            .coordinator
            .install(TO, None, &mut |state| {
                if cancel && !requested && state == UpdateState::Stopping {
                    h.coordinator.cancel().unwrap();
                    requested = true;
                }
            })
            .await
            .unwrap();
        if cancel {
            assert_eq!(outcome, InstallOutcome::Cancelled);
            assert_eq!(h.fake.trace(), ["prepare", "acquire", "seal"]);
            assert!(h.txn().is_none());
        } else {
            assert_eq!(outcome, InstallOutcome::Relaunch);
            assert_eq!(
                h.fake.trace(),
                [
                    "prepare", "acquire", "seal", "acquire", "seal", "disable", "bootout",
                    "install", "enable",
                ]
            );
        }
    }
}

#[tokio::test]
async fn pre_swap_respawn_must_verify_the_bundle_before_reporting_it_unchanged() {
    let h = Harness::new();
    let txn = h.record(Phase::Stopping, true, None);
    {
        let mut f = h.fake.data();
        f.pid = Some(PID + 1);
        f.started = 10;
        f.bundle = Some(TO);
    }
    let error = h.app(FROM).reconcile(&mut |_| {}).await.unwrap_err();
    assert_eq!(error.reason(), Some("update_txn_unexpected"));
    assert_eq!(h.txn(), Some(txn));
    assert!(h.fake.trace().is_empty());
}

#[tokio::test]
async fn nonzero_crash_loop_requires_liveness_samples_and_cancel_preserves_a_changed_bundle() {
    let h = Harness::new();
    {
        let mut f = h.fake.data();
        f.stop = Stop::Loop;
        f.exit_report = Some("last exit code = 78: EX_CONFIG");
    }
    assert_eq!(h.install().await, InstallOutcome::Relaunch);
    let disabled_at = h
        .fake
        .data()
        .calls
        .iter()
        .find(|(op, _)| *op == "disable")
        .unwrap()
        .1;
    assert_eq!(disabled_at, 120);
    assert!(
        h.fake
            .data()
            .calls
            .iter()
            .any(|(op, _)| *op == "loop_probe")
    );
    assert!(h.txn().unwrap().from_daemon.is_none());

    for different in [false, true] {
        let h = Harness::new();
        {
            let mut f = h.fake.data();
            f.stop = Stop::Loop;
            f.exit_report = Some("last terminating signal = Killed: 9");
        }
        let mut requested = false;
        let outcome = h
            .coordinator
            .install(TO, None, &mut |state| {
                if !requested && state == UpdateState::Stopping {
                    h.coordinator.cancel().unwrap();
                    if different {
                        h.fake.data().bundle = Some(TO);
                    }
                    requested = true;
                }
            })
            .await;
        assert_eq!(h.fake.seconds(), 11);
        assert!(
            h.fake
                .data()
                .calls
                .iter()
                .any(|(op, _)| *op == "loop_probe")
        );
        assert_eq!(h.fake.trace(), ["prepare", "acquire", "seal"]);
        if different {
            assert_eq!(outcome.unwrap_err().reason(), Some("update_txn_unexpected"));
            assert_eq!(h.txn().unwrap().phase, "cancel_after_stop");
        } else {
            assert_eq!(outcome.unwrap(), InstallOutcome::NotStarting);
            assert!(h.txn().is_none());
        }
    }
}

#[tokio::test]
async fn cancel_rejects_older_or_unreadable_and_confirms_a_newer_migration() {
    for (installed, version, consent, expected) in [
        (Some("0.2.9"), "0.2.9", true, InstallOutcome::CancelBlocked),
        (None, FROM, true, InstallOutcome::CancelBlocked),
        (Some(TO), TO, false, InstallOutcome::CancelBlocked),
        (Some(TO), TO, true, InstallOutcome::Cancelled),
    ] {
        let h = Harness::new();
        let mut requested = false;
        let result = h
            .coordinator
            .install(TO, None, &mut |state| {
                if !requested && state == UpdateState::Stopping {
                    let mut fake = h.fake.data();
                    fake.bundle = installed;
                    fake.daemon_version = version;
                    fake.consent = consent;
                    drop(fake);
                    h.coordinator.cancel().unwrap();
                    requested = true;
                }
            })
            .await
            .unwrap();
        assert_eq!(result, expected);
        assert_eq!(h.fake.trace().contains(&"confirm_schema"), version == TO);
        assert_eq!(
            h.fake.trace().contains(&"kickstart"),
            result == InstallOutcome::Cancelled
        );
        assert_eq!(h.txn().is_none(), result == InstallOutcome::Cancelled);
    }
}

#[tokio::test]
async fn cancel_refuses_to_start_a_bundle_replaced_during_schema_confirmation() {
    let h = Harness::new();
    let txn = h.record(Phase::CancelAfterStop, true, None);
    {
        let mut f = h.fake.data();
        f.pid = None;
        f.bundle = Some(TO);
        f.daemon_version = TO;
        f.replace_during_confirmation = Some("0.2.9");
    }
    let result = h.app(FROM).reconcile(&mut |_| {}).await;
    assert_eq!(h.fake.trace(), ["confirm_schema"]);
    assert_eq!(result.unwrap(), Some(InstallOutcome::CancelBlocked));
    assert_eq!(h.txn(), Some(txn));
}

/// Codex l3r1 #5c: interrupted Install (`resume_old`) and the cancel
/// path (`resume_cancel`, here through a bootout failure's recovery; a
/// sealed cancel finds the job loaded and kickstarts it) start the
/// unloaded job themselves; a frozen CLI boots it out before the wait's
/// first read. The wait knows the registration: a stop, not healed with a
/// second bootstrap, and kept for the supervisor after the close.
#[tokio::test]
async fn a_frozen_stop_after_resume_starts_the_job_is_not_healed() {
    for (phase, outcome, was_enabled) in [
        (
            Phase::Draining,
            InstallOutcome::Interrupted { from: FROM.into() },
            None,
        ),
        (
            Phase::BootoutFailed,
            InstallOutcome::BootoutFailed,
            Some(true),
        ),
    ] {
        let h = Harness::new();
        h.record(phase, true, was_enabled);
        let config = h._dir.path().join("cfg");
        fs::create_dir_all(&config).unwrap();
        {
            let mut f = h.fake.data();
            f.pid = None;
            f.disabled = false;
            f.loaded = false;
            f.config_dir = Some(config.clone());
            f.frozen_bootout_after_bootstrap = true;
        }
        assert_eq!(h.reconcile().await, outcome, "phase {}", phase.name());
        assert_eq!(bootstraps(&h), 1, "{} {:?}", phase.name(), h.fake.trace());
        assert!(h.txn().is_none());
        assert!(
            crate::update::reregister_journal::external_unload(&h.coordinator.store, &config),
            "phase {}",
            phase.name()
        );
    }
}

/// Codex l3r2 #3b: interrupted Install (`resume_old`) and the cancel path
/// (`resume_cancel`) start the job (bootstrap, or kickstart of a loaded
/// pidless job), and it never serves: the wait times out with the job still
/// registered and the transaction kept. A frozen CLI then stops it. The
/// next app's recovery knows that start landed: it closes with the stop
/// kept instead of bootstrapping again.
#[tokio::test]
async fn a_frozen_stop_after_a_timed_out_resume_is_not_restarted_by_the_next_app() {
    for loaded in [false, true] {
        for (phase, outcome, was_enabled) in [
            (
                Phase::Draining,
                InstallOutcome::Interrupted { from: FROM.into() },
                None,
            ),
            (
                Phase::BootoutFailed,
                InstallOutcome::BootoutFailed,
                Some(true),
            ),
        ] {
            let case = format!("{} loaded={loaded}", phase.name());
            let h = Harness::new();
            h.record(phase, true, was_enabled);
            let config = h._dir.path().join("cfg");
            fs::create_dir_all(&config).unwrap();
            {
                let mut f = h.fake.data();
                f.pid = None;
                f.disabled = false;
                f.loaded = loaded;
                f.boot = Boot::Never;
                f.config_dir = Some(config.clone());
            }
            let error = h.app(FROM).reconcile(&mut |_| {}).await.unwrap_err();
            assert_eq!(error.reason(), Some("start_timeout"), "{case}");
            assert_eq!(h.txn().unwrap().phase, phase.name(), "{case}");
            assert!(h.fake.data().loaded, "{case}");
            let first = h.fake.trace();
            assert_eq!(bootstraps(&h), usize::from(!loaded), "{case} {first:?}");
            assert_eq!(first.contains(&"kickstart"), loaded, "{case} {first:?}");

            // A 0.3.4-0.3.6 CLI stops the registered, never-serving job.
            {
                let mut f = h.fake.data();
                f.loaded = false;
                f.pid = None;
                f.boot_at = None;
            }
            assert_eq!(h.reconcile().await, outcome, "{case}");
            assert_eq!(
                bootstraps(&h),
                usize::from(!loaded),
                "{case} {:?}",
                h.fake.trace()
            );
            assert_eq!(
                h.fake.trace().len(),
                first.len(),
                "{case} {:?}",
                h.fake.trace()
            );
            assert!(!h.fake.data().loaded, "{case}");
            assert!(h.txn().is_none(), "{case}");
            assert!(
                crate::update::reregister_journal::external_unload(&h.coordinator.store, &config),
                "{case}"
            );
        }
    }
}

#[tokio::test]
async fn only_definite_bootout_failure_restores_enabled_state_and_restarts() {
    for failure in [Bootout::Failed, Bootout::Uncertain, Bootout::PrintFailed] {
        let h = Harness::new();
        h.fake.data().bootout = failure;
        let outcome = h.install().await;
        let trace = h.fake.trace();
        if matches!(failure, Bootout::Failed) {
            assert_eq!(outcome, InstallOutcome::BootoutFailed);
            assert!(trace.ends_with(&["bootout", "enable", "kickstart"]));
            let fake = h.fake.data();
            let bootout = fake
                .calls
                .iter()
                .find(|(op, _)| *op == "bootout")
                .unwrap()
                .1;
            let enable = fake.calls.iter().find(|(op, _)| *op == "enable").unwrap().1;
            assert!(enable - bootout >= 8);
            assert!(h.txn().is_none());
        } else {
            assert_eq!(outcome, InstallOutcome::FenceUncertain);
            assert!(trace.ends_with(&["disable", "bootout"]));
            assert!(h.fake.data().disabled);
            assert_eq!(h.txn().unwrap().phase, "bootout");
        }
    }
}

#[tokio::test]
async fn failed_bootout_preflight_restores_label_and_relaunch_verifies_daemon() {
    let h = Harness::new();
    {
        let mut f = h.fake.data();
        f.bootout = Bootout::PreflightFails;
        f.boot = Boot::Never;
    }
    let error = h
        .coordinator
        .install(TO, Some(TO_SCHEMA), &mut |_| {})
        .await
        .unwrap_err();
    assert_eq!(error.reason(), Some("start_timeout"));
    assert_eq!(h.txn().unwrap().phase, Phase::BootoutFailed.name());
    assert!(!h.fake.data().disabled);
    let trace = h.fake.trace();
    assert!(trace.ends_with(&["bootout_preflight", "enable", "kickstart"]));
    assert!(!trace.contains(&"bootout"));
    {
        let f = h.fake.data();
        let at = |step| f.calls.iter().find(|(op, _)| *op == step).unwrap().1;
        assert_eq!(at("enable"), at("bootout_preflight"));
    }

    h.fake.data().boot = Boot::Ready;
    let elapsed = h.fake.seconds();
    assert_eq!(h.reconcile().await, InstallOutcome::BootoutFailed);
    assert_eq!(h.fake.seconds(), elapsed);
    assert_eq!(h.fake.trace(), trace);
    assert!(h.txn().is_none());
}

#[tokio::test]
async fn outcome_comes_from_verified_files_and_failed_restore_keeps_the_fence() {
    for (swap, restore, outcome, suffix) in [
        (
            Swap::Unchanged,
            true,
            InstallOutcome::Unchanged,
            vec!["install", "enable", "bootstrap"],
        ),
        (
            Swap::Missing,
            true,
            InstallOutcome::Restored,
            vec!["install", "restore_zip", "enable", "bootstrap"],
        ),
        (
            Swap::Kept,
            true,
            InstallOutcome::Restored,
            vec!["install", "restore_kept", "enable", "bootstrap"],
        ),
        (
            Swap::Missing,
            false,
            InstallOutcome::RestoreFailed,
            vec!["install", "restore_zip"],
        ),
    ] {
        let h = Harness::new();
        {
            let mut f = h.fake.data();
            f.swap = swap;
            f.restore_ok = restore;
        }
        let result = h
            .coordinator
            .install(TO, Some(TO_SCHEMA), &mut |_| {})
            .await;
        if restore {
            assert_eq!(result.unwrap(), outcome);
        } else {
            assert_eq!(result.unwrap_err().reason(), Some("update_txn_unexpected"));
        }
        assert!(h.fake.trace().ends_with(&suffix));
        assert_eq!(h.txn().is_some(), !restore);
        assert_eq!(h.fake.data().disabled, !restore);
    }
}

#[tokio::test]
async fn inconclusive_recovery_only_reports_the_error_and_keeps_the_fence() {
    for phase in [Phase::Installing, Phase::Restoring] {
        for probe in ["codesign", "plist"] {
            let h = Harness::new();
            let txn = h.record(phase, true, Some(true));
            let kept = h.fake.kept();
            fs::create_dir(&kept).unwrap();
            h.coordinator
                .store
                .edit_install(&txn, None, |details| {
                    details.kept_bundle = Some(kept.clone());
                })
                .unwrap();
            {
                let mut f = h.fake.data();
                f.bundle_probe_error = Some(probe);
                f.disabled = true;
                f.loaded = false;
                f.pid = None;
            }
            let mut states = Vec::new();
            let error = h
                .app(FROM)
                .reconcile(&mut |state| states.push(state))
                .await
                .unwrap_err();
            assert_eq!(error.reason(), Some("test_bundle_io"));
            assert_eq!(states.last(), Some(&UpdateState::RestoreFailed));
            assert!(h.fake.bundle.is_dir() && kept.is_dir());
            assert!(h.fake.trace().is_empty());
            assert!(h.fake.data().disabled);
            assert_eq!(h.txn(), Some(txn));
        }
    }
}

#[tokio::test]
async fn crash_recovery_uses_the_verified_kept_bundle_without_a_zip() {
    for phase in [Phase::Installing, Phase::Restoring] {
        let h = Harness::new();
        let txn = h.record(phase, true, Some(true));
        let kept = if phase == Phase::Installing {
            h.fake.kept()
        } else {
            let parent = h.fake.bundle.with_file_name("tauri_current_app-test");
            fs::create_dir(&parent).unwrap();
            parent.join("current_app")
        };
        h.coordinator
            .store
            .edit_install(&txn, None, |details| {
                if phase == Phase::Installing {
                    details.kept_candidates = vec![kept.clone()];
                } else {
                    details.kept_bundle = Some(kept.clone());
                }
            })
            .unwrap();
        fs::rename(&h.fake.bundle, &kept).unwrap();
        {
            let mut f = h.fake.data();
            f.bundle = None;
            f.restore_ok = false;
            f.pid = None;
            f.disabled = true;
            f.loaded = false;
        }
        assert_eq!(h.reconcile().await, InstallOutcome::Restored);
        assert_eq!(h.fake.trace(), ["restore_kept", "enable", "bootstrap"]);
        assert!(h.txn().is_none());
    }
}

/// Codex l3r1 #5b: after the close, a frozen CLI stop unloads the
/// registered (never running) job: no daemon records a SIGTERM, so the
/// landing evidence must outlive the transaction for the supervisor's
/// pass to leave it stopped.
#[tokio::test]
async fn unchanged_not_serving_finishes_after_verified_bootstrap() {
    let h = Harness::new();
    let config = h._dir.path().join("cfg");
    fs::create_dir_all(&config).unwrap();
    {
        let mut f = h.fake.data();
        f.pid = None;
        f.last_exit = 12;
        f.swap = Swap::Unchanged;
        f.boot = Boot::Never;
        f.config_dir = Some(config.clone());
    }
    assert_eq!(h.install().await, InstallOutcome::Unchanged);
    assert!(
        h.fake
            .trace()
            .ends_with(&["install", "enable", "bootstrap"])
    );
    assert!(h.txn().is_none());
    assert_frozen_stop_stays_stopped(&h, &config);
}

/// Codex l3r1 #5b: `finish_old` confirms an already registered job with no
/// PID (nothing to bootstrap) and closes `Unchanged`.
#[tokio::test]
async fn unchanged_with_a_registered_pidless_job_keeps_its_landing_evidence() {
    let h = Harness::new();
    h.record(Phase::Unchanged, false, Some(true));
    let config = h._dir.path().join("cfg");
    fs::create_dir_all(&config).unwrap();
    {
        let mut f = h.fake.data();
        f.pid = None;
        f.loaded = true;
        f.disabled = false;
        f.boot = Boot::Never;
        f.config_dir = Some(config.clone());
    }
    assert_eq!(h.reconcile().await, InstallOutcome::Unchanged);
    assert_eq!(bootstraps(&h), 0, "{:?}", h.fake.trace());
    assert!(h.txn().is_none());
    assert_frozen_stop_stays_stopped(&h, &config);
}

/// Codex l3r2 #3a: `needs_bootstrap` reads the registered pidless job,
/// then checks the enabled state, then reads the job again. A frozen CLI
/// stop between those reads is a stop of a job this recovery saw loaded:
/// it closes `Unchanged` without a bootstrap and keeps the stop for the
/// supervisor.
#[tokio::test]
async fn a_frozen_stop_between_the_recovery_reads_is_not_bootstrapped() {
    let h = Harness::new();
    h.record(Phase::Unchanged, false, Some(true));
    let config = h._dir.path().join("cfg");
    fs::create_dir_all(&config).unwrap();
    {
        let mut f = h.fake.data();
        f.pid = None;
        f.loaded = true;
        f.disabled = false;
        f.boot = Boot::Never;
        f.config_dir = Some(config.clone());
        f.frozen_bootout_on_enabled_check = true;
    }
    assert_eq!(h.reconcile().await, InstallOutcome::Unchanged);
    let trace = h.fake.trace();
    assert!(trace.contains(&"frozen_bootout"), "{trace:?}");
    assert_eq!(bootstraps(&h), 0, "{trace:?}");
    assert!(!h.fake.data().loaded);
    assert!(h.txn().is_none());
    assert!(crate::update::reregister_journal::external_unload(
        &h.coordinator.store,
        &config
    ));
}

/// Codex l3r3 #5: interrupted Install (`resume_old`) and the cancel path
/// (`resume_cancel`, through a bootout failure's recovery) read the owned,
/// registered pidless job, but the daemon lock is held, so the resume is
/// refused `update_not_quiescent` before it starts anything. A frozen CLI
/// then stops that registration and the lock is released. The next app's
/// recovery knows the job was registered: it closes with the stop kept,
/// with no bootstrap or kickstart.
#[tokio::test]
async fn a_frozen_stop_after_a_refused_resume_is_not_started_by_the_next_app() {
    for (phase, outcome, was_enabled) in [
        (
            Phase::Draining,
            InstallOutcome::Interrupted { from: FROM.into() },
            None,
        ),
        (
            Phase::BootoutFailed,
            InstallOutcome::BootoutFailed,
            Some(true),
        ),
    ] {
        let case = phase.name();
        let h = Harness::new();
        h.record(phase, true, was_enabled);
        let config = h._dir.path().join("cfg");
        fs::create_dir_all(&config).unwrap();
        {
            let mut f = h.fake.data();
            f.pid = None;
            f.disabled = false;
            f.loaded = true;
            f.lock_busy = true;
            f.boot = Boot::Never;
            f.config_dir = Some(config.clone());
        }
        let first = h.app(FROM).reconcile(&mut |_| {}).await;
        assert!(
            matches!(&first, Err(e) if e.reason() == Some("update_not_quiescent")),
            "{case}: {first:?}"
        );
        assert_eq!(h.txn().unwrap().phase, phase.name(), "{case}");
        let before = h.fake.trace();

        // A 0.3.4-0.3.6 CLI stops the registered job; the lock is free again.
        {
            let mut f = h.fake.data();
            f.loaded = false;
            f.pid = None;
            f.lock_busy = false;
        }
        assert_eq!(h.reconcile().await, outcome, "{case}");
        let trace = h.fake.trace();
        assert_eq!(bootstraps(&h), 0, "{case} {trace:?}");
        assert!(!trace.contains(&"kickstart"), "{case} {trace:?}");
        assert_eq!(trace.len(), before.len(), "{case} {trace:?}");
        assert!(!h.fake.data().loaded, "{case}");
        assert!(h.txn().is_none(), "{case}");
        assert!(
            crate::update::reregister_journal::external_unload(&h.coordinator.store, &config),
            "{case}"
        );
    }
}

/// Codex l3r2 #3b, sealed cancel (`CancelAfterStop` -> `cancel_stopped`
/// -> `resume_cancel`): the recovery kickstarts the loaded, stopped job
/// and the wait times out with the transaction kept. A frozen CLI then
/// boots the job out. The next app's recovery never starts it again (no
/// bootstrap, no second kickstart); the sealed wait refuses an unloaded
/// job before `resume_cancel` runs, so the transaction stays open.
#[tokio::test]
async fn a_frozen_stop_after_a_timed_out_sealed_cancel_is_not_restarted() {
    let h = Harness::new();
    h.record(Phase::CancelAfterStop, true, None);
    let config = h._dir.path().join("cfg");
    fs::create_dir_all(&config).unwrap();
    {
        let mut f = h.fake.data();
        f.pid = None;
        f.disabled = false;
        f.loaded = true;
        f.boot = Boot::Never;
        f.config_dir = Some(config.clone());
    }
    let error = h.app(FROM).reconcile(&mut |_| {}).await.unwrap_err();
    assert_eq!(error.reason(), Some("start_timeout"));
    assert_eq!(h.txn().unwrap().phase, Phase::CancelAfterStop.name());
    let first = h.fake.trace();
    assert_eq!(bootstraps(&h), 0, "{first:?}");
    assert_eq!(
        first.iter().filter(|op| **op == "kickstart").count(),
        1,
        "{first:?}"
    );

    {
        let mut f = h.fake.data();
        f.loaded = false;
        f.pid = None;
        f.boot_at = None;
    }
    let again = h.app(FROM).reconcile(&mut |_| {}).await;
    let trace = h.fake.trace();
    assert_eq!(bootstraps(&h), 0, "{again:?} {trace:?}");
    assert_eq!(
        trace.iter().filter(|op| **op == "kickstart").count(),
        1,
        "{again:?} {trace:?}"
    );
    assert!(!h.fake.data().loaded, "{again:?}");
    assert_eq!(
        again.unwrap_err().reason(),
        Some("update_agent_unloaded"),
        "{trace:?}"
    );
    assert!(h.txn().is_some());
}

/// Codex l3r2 #3a, forward start (`start_new`): the same frozen stop
/// between `needs_bootstrap`'s reads of the installed target's registered
/// job. The start refuses `cli_stopped` without a bootstrap and journals
/// `loaded_seen`, so the next recovery keeps the stop too.
#[tokio::test]
async fn a_frozen_stop_between_the_start_reads_is_not_bootstrapped() {
    let h = Harness::new();
    let txn = h.record(Phase::StartingDaemon, true, Some(true));
    let config = h._dir.path().join("cfg");
    fs::create_dir_all(&config).unwrap();
    {
        let mut f = h.fake.data();
        f.pid = None;
        f.loaded = true;
        f.disabled = false;
        f.boot = Boot::Never;
        f.bundle = Some(TO);
        f.daemon_version = TO;
        f.config_dir = Some(config.clone());
        f.frozen_bootout_on_enabled_check = true;
    }
    let mut states = Vec::new();
    let error = h
        .app(TO)
        .reconcile(&mut |state| states.push(state))
        .await
        .unwrap_err();
    assert_eq!(error.reason(), Some("cli_stopped"), "{error:?}");
    let first = h.fake.trace();
    assert!(first.contains(&"frozen_bootout"), "{first:?}");
    assert_eq!(bootstraps(&h), 0, "{first:?}");
    assert!(!h.fake.data().loaded);
    assert!(
        states.contains(&UpdateState::DaemonFailed {
            reason: "cli_stopped".into()
        }),
        "{states:?}"
    );
    assert!(
        h.coordinator
            .store
            .install_details(&txn)
            .unwrap()
            .loaded_seen
    );

    // The next app's recovery finds the job unloaded: still no bootstrap.
    let _ = h.app(TO).reconcile(&mut |_| {}).await;
    assert_eq!(bootstraps(&h), 0, "{:?}", h.fake.trace());
    assert!(!h.fake.data().loaded);
}

/// A frozen CLI stop unloads the job after the transaction closed; the
/// supervisor's pass ([`crate::update::registration`]: an unloaded job with
/// `external_unload` is `StayStopped`) must not start it again.
fn assert_frozen_stop_stays_stopped(h: &Harness, config: &Path) {
    {
        let mut f = h.fake.data();
        f.loaded = false;
        f.pid = None;
        f.boot_at = None;
    }
    assert!(crate::update::reregister_journal::external_unload(
        &h.coordinator.store,
        config
    ));
}

#[tokio::test]
async fn startup_reconciles_every_written_phase() {
    for (phase, outcome) in [
        (
            Phase::Draining,
            InstallOutcome::Interrupted { from: FROM.into() },
        ),
        (
            Phase::Stopping,
            InstallOutcome::Interrupted { from: FROM.into() },
        ),
        (Phase::CancelAfterStop, InstallOutcome::Cancelled),
        (
            Phase::Fencing,
            InstallOutcome::Interrupted { from: FROM.into() },
        ),
        (
            Phase::Disabling,
            InstallOutcome::Interrupted { from: FROM.into() },
        ),
        (
            Phase::Bootout,
            InstallOutcome::Interrupted { from: FROM.into() },
        ),
        (
            Phase::Installing,
            InstallOutcome::Interrupted { from: FROM.into() },
        ),
        (Phase::Restoring, InstallOutcome::Restored),
        (Phase::StartingDaemon, InstallOutcome::Updated),
        (Phase::Relaunching, InstallOutcome::Updated),
        (Phase::WaitingDaemon, InstallOutcome::Updated),
        (Phase::WaitingPermission, InstallOutcome::Updated),
        (
            Phase::Interrupted,
            InstallOutcome::Interrupted { from: FROM.into() },
        ),
        (Phase::Unchanged, InstallOutcome::Unchanged),
        (Phase::Restored, InstallOutcome::Restored),
        (Phase::BootoutFailed, InstallOutcome::BootoutFailed),
    ] {
        let h = Harness::new();
        let fenced = !matches!(
            phase,
            Phase::Draining | Phase::Stopping | Phase::CancelAfterStop
        );
        h.record(phase, true, fenced.then_some(true));
        {
            let mut f = h.fake.data();
            if phase != Phase::Draining {
                f.pid = None;
            }
            f.disabled = fenced;
            f.loaded = !fenced
                || matches!(
                    phase,
                    Phase::Fencing | Phase::Disabling | Phase::BootoutFailed
                );
            if outcome == InstallOutcome::Updated {
                f.bundle = Some(TO);
                f.daemon_version = TO;
            }
            if phase == Phase::Restoring {
                f.bundle = None;
            }
        }
        assert_eq!(h.reconcile().await, outcome, "phase {}", phase.name());
        assert!(h.txn().is_none(), "phase {}", phase.name());
        assert!(!h.fake.data().disabled);
        let trace = h.fake.trace();
        assert!(!trace.contains(&"prepare"));
        assert!(!trace.contains(&"install"));
        if phase == Phase::Bootout {
            assert_eq!(trace, ["enable", "bootstrap"]);
        }
    }
}

#[tokio::test]
async fn startup_keeps_unknown_phases_and_does_not_enable_an_originally_disabled_label() {
    let h = Harness::new();
    let mut txn = h.record(Phase::Relaunching, false, Some(false));
    {
        let mut f = h.fake.data();
        f.disabled = true;
        f.pid = None;
        f.loaded = false;
        f.bundle = Some(TO);
        f.daemon_version = TO;
    }
    let e = h.app(TO).reconcile(&mut |_| {}).await.unwrap_err();
    assert_eq!(e.reason(), Some("agent_disabled"));
    assert!(h.fake.trace().is_empty());
    assert!(h.fake.data().disabled);

    txn.phase = "future_phase".into();
    h.coordinator.store.save(&txn).unwrap();
    let e = h.coordinator.reconcile(&mut |_| {}).await.unwrap_err();
    assert_eq!(e.reason(), Some("update_phase_unknown"));
    assert_eq!(h.txn(), Some(txn));
    let e = h
        .coordinator
        .install(TO, None, &mut |_| {})
        .await
        .unwrap_err();
    assert_eq!(e.reason(), Some("update_txn_pending"));
    assert!(h.fake.trace().is_empty());
}

#[tokio::test]
async fn restart_tolerates_one_codesign_exit_and_pauses_the_budget_for_tcc() {
    for (boot, seconds, permission) in [
        (Boot::Codesign(70), 70, false),
        (Boot::Permission(225), 225, true),
    ] {
        let h = Harness::new();
        h.fake.data().boot = boot;
        assert_eq!(h.install().await, InstallOutcome::Relaunch);
        let installed_at = h.fake.seconds();
        let mut states = Vec::new();
        assert_eq!(
            h.app(TO).reconcile(&mut |s| states.push(s)).await.unwrap(),
            Some(InstallOutcome::Updated)
        );
        assert_eq!(h.fake.seconds() - installed_at, seconds);
        assert_eq!(states.contains(&UpdateState::WaitingPermission), permission);
        assert_eq!(states.last(), Some(&UpdateState::Done));
        assert!(h.txn().is_none());
    }
}

/// The first start of v0.3.15 migrates the store and answers `starting`
/// until it has finished. However long that takes, the update is not failed
/// for it.
#[tokio::test]
async fn time_spent_starting_does_not_use_up_the_update_start_budget() {
    let h = Harness::new();
    h.fake.data().boot = Boot::Starting(300);
    assert_eq!(h.install().await, InstallOutcome::Relaunch);
    let installed_at = h.fake.seconds();
    let mut states = Vec::new();
    assert_eq!(
        h.app(TO).reconcile(&mut |s| states.push(s)).await.unwrap(),
        Some(InstallOutcome::Updated)
    );
    assert_eq!(h.fake.seconds() - installed_at, 300);
    assert_eq!(states.last(), Some(&UpdateState::Done));
    assert!(h.txn().is_none());
}

/// The app was quit during the migration and opened again once the start was
/// older than the whole budget: the daemon's first answer decides.
#[tokio::test]
async fn an_app_reopened_while_the_daemon_is_still_starting_keeps_waiting() {
    let h = Harness::new();
    let txn = h.record(Phase::WaitingDaemon, false, Some(true));
    h.coordinator
        .store
        .edit_install(&txn, None, |details| {
            details.start_requested_ms = Some(unix_millis(h.fake.now()));
            details.loaded_seen = true;
        })
        .unwrap();
    h.boot_as(Boot::Starting(500));
    h.fake.sleep(Duration::from_secs(400)).await;
    assert_eq!(h.reconcile().await, InstallOutcome::Updated);
    assert_eq!(h.fake.seconds(), 500);
    assert!(h.txn().is_none());
}

/// The app was opened again while macOS still asked about the volume. The
/// migration that follows the user's answer is not charged for that time.
#[tokio::test]
async fn an_app_reopened_on_the_permission_prompt_waits_for_the_migration_after_it() {
    let h = Harness::new();
    let txn = h.record(Phase::WaitingDaemon, false, Some(true));
    h.coordinator
        .store
        .edit_install(&txn, None, |details| {
            details.start_requested_ms = Some(unix_millis(h.fake.now()));
            details.loaded_seen = true;
        })
        .unwrap();
    h.boot_as(Boot::Permission(900));
    h.fake.sleep(Duration::from_secs(400)).await;
    let mut states = Vec::new();
    let outcome = h
        .app(TO)
        .reconcile(&mut |state| {
            if state == UpdateState::WaitingPermission {
                h.fake.data().boot = Boot::Starting(500);
            }
            states.push(state);
        })
        .await
        .unwrap();
    assert!(states.contains(&UpdateState::WaitingPermission));
    assert_eq!(outcome, Some(InstallOutcome::Updated));
    assert_eq!(h.fake.seconds(), 500);
}

/// Only the `starting` answers are free: a daemon that is gone after them
/// still fails the update, with the same way back as before.
#[tokio::test]
async fn a_daemon_that_dies_after_starting_fails_the_update() {
    let h = Harness::new();
    h.fake.data().boot = Boot::Crashes(200);
    assert_eq!(h.install().await, InstallOutcome::Relaunch);
    let installed_at = h.fake.seconds();
    let mut failed_at = None;
    let error = h
        .app(TO)
        .reconcile(&mut |state| {
            if matches!(state, UpdateState::DaemonFailed { .. }) {
                failed_at = Some(h.fake.seconds());
            }
        })
        .await
        .unwrap_err();
    // Its last answer came one second before it was gone.
    assert_eq!(failed_at, Some(installed_at + 199 + START_BUDGET.as_secs()));
    assert_eq!(error.detail["reason"], "start_timeout");
    assert_eq!(error.detail["rollback_path"], "not_serving");
    assert!(h.txn().is_some());
}

#[tokio::test]
async fn restart_timeout_starts_at_bootstrap_and_checks_version_and_launchd_pid() {
    for (boot, pid, version, predecessor, expected) in [
        (Boot::Never, None, None, true, "start_timeout"),
        (Boot::Ready, Some(999), None, false, "daemon_identity"),
        (Boot::Ready, None, Some(FROM), true, "daemon_version"),
    ] {
        let h = Harness::new();
        {
            let mut f = h.fake.data();
            f.boot = boot;
            if !predecessor {
                f.pid = None;
            }
        }
        assert_eq!(h.install().await, InstallOutcome::Relaunch);
        {
            let mut f = h.fake.data();
            f.answering_pid = pid;
            f.answering_version = version;
        }
        // Relaunch delay must not consume the start budget: bootstrap
        // happens in the relaunched app.
        h.fake.sleep(Duration::from_secs(20)).await;
        let at = h.fake.seconds();
        let mut states = Vec::new();
        let e = h
            .app(TO)
            .reconcile(&mut |s| states.push(s))
            .await
            .unwrap_err();
        assert_eq!(e.reason(), Some(expected));
        let after = if matches!(boot, Boot::Never) {
            155
        } else {
            150
        };
        assert_eq!(h.fake.seconds() - at, after);
        assert_eq!(
            states.last(),
            Some(&UpdateState::DaemonFailed {
                reason: expected.into()
            })
        );
        assert!(h.txn().is_some());
    }
}

#[test]
fn shutdown_probe_distinguishes_refused_listening_and_held_lock() {
    use std::os::unix::net::UnixListener;

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let socket = dir.path().join("daemon.sock");
    let lock = dir.path().join("daemon.lock");
    let idle = || socket_refusing_and_lock_free(&socket, &lock).unwrap();
    assert!(idle());

    let listener = UnixListener::bind(&socket).unwrap();
    assert!(!idle());
    drop(listener);
    assert!(socket.exists());
    assert!(idle());

    let holder = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&lock)
        .unwrap();
    holder.lock().unwrap();
    assert!(!idle());
    holder.unlock().unwrap();
    assert!(idle());

    fs::remove_file(&socket).unwrap();
    fs::write(&socket, b"not a socket").unwrap();
    assert!(!socket_refusing_and_lock_free(&socket, &lock).unwrap_or(false));
}

#[tokio::test]
async fn a_timed_out_disable_stays_pending_until_the_late_effect_is_observed() {
    let h = Harness::new();
    h.fake.data().disable = Disable::Timeout(130);
    assert_eq!(h.install().await, InstallOutcome::FenceUncertain);
    assert!(h.fake.trace().ends_with(&["disable"]));
    assert!(!h.fake.data().disabled);
    let txn = h.txn().unwrap();
    assert_eq!(txn.was_enabled, Some(true));
    assert_eq!(txn.phase, "disabling");
    assert_eq!(
        h.reconcile().await,
        InstallOutcome::Interrupted { from: FROM.into() }
    );
    assert!(h.fake.trace().ends_with(&[
        "disable",
        "disable_effect",
        "bootout",
        "enable",
        "bootstrap"
    ]));
    assert!(!h.fake.data().disabled);
    assert!(h.txn().is_none());
}

#[tokio::test]
async fn failed_fencing_write_after_disable_restores_the_label_and_leaves_a_recoverable_txn() {
    for recovering in [false, true] {
        let h = Harness::new();
        let error = if recovering {
            h.record(Phase::Disabling, true, Some(true));
            {
                let mut f = h.fake.data();
                f.pid = None;
                f.disabled = true;
            }
            h.fake.block_journal_writes();
            h.app(FROM).reconcile(&mut |_| {}).await.unwrap_err()
        } else {
            h.fake.data().disable = Disable::JournalWriteFails;
            h.coordinator
                .install(TO, Some(TO_SCHEMA), &mut |_| {})
                .await
                .unwrap_err()
        };
        assert_eq!(error.reason(), Some("update_txn_io"));
        assert!(!h.fake.data().disabled, "recovering: {recovering}");
        let txn = h.txn().unwrap();
        assert_eq!(txn.phase, Phase::Fencing.name());
        assert_eq!(txn.was_enabled, Some(true));
        let trace = h.fake.trace();
        assert_eq!(trace.last(), Some(&"enable"));
        assert!(!trace.contains(&"bootout"));
        assert!(!trace.contains(&"install"));

        assert_eq!(
            h.reconcile().await,
            InstallOutcome::Interrupted { from: FROM.into() }
        );
        assert!(h.fake.trace().ends_with(&["enable", "kickstart"]));
        assert!(h.txn().is_none());
    }
}

#[tokio::test]
async fn failed_disable_preflight_unwinds_without_waiting_for_a_disable() {
    let h = Harness::new();
    h.fake.data().disable = Disable::PreflightFails;
    assert_eq!(
        h.install().await,
        InstallOutcome::Interrupted { from: FROM.into() }
    );
    assert_eq!(
        h.fake.trace(),
        [
            "prepare",
            "acquire",
            "seal",
            "disable_preflight",
            "kickstart"
        ]
    );
    assert!(!h.fake.data().disabled);
    assert!(h.fake.seconds() < STOP_BUDGET.as_secs());
    assert!(h.txn().is_none());
}

#[tokio::test]
async fn startup_honors_not_serving_cancel_before_or_after_disable_settles() {
    for phase in [Phase::Fencing, Phase::Disabling] {
        let h = Harness::new();
        let txn = h.record(phase, false, Some(true));
        {
            let mut f = h.fake.data();
            f.pid = None;
            f.disabled = phase == Phase::Fencing;
            f.disable_at = (phase == Phase::Disabling).then_some(10);
        }
        let closing_app = h.app(FROM);
        closing_app.set_cancel(CancelMode::NotServing, false);
        closing_app.cancel().unwrap();
        assert!(
            closing_app
                .store
                .install_details(&txn)
                .unwrap()
                .cancel_not_serving
        );
        drop(closing_app);
        assert_eq!(h.reconcile().await, InstallOutcome::Cancelled);
        let expected = if phase == Phase::Disabling {
            vec!["disable_effect", "enable"]
        } else {
            vec!["enable"]
        };
        assert_eq!(h.fake.trace(), expected);
        assert!(!h.fake.data().disabled);
        assert!(h.txn().is_none());
    }
}

#[tokio::test]
async fn permission_pause_survives_relaunch_and_stopped_path_is_proven_at_timeout() {
    let h = Harness::new();
    let txn = h.record(Phase::WaitingPermission, false, Some(true));
    h.coordinator
        .store
        .edit_install(&txn, None, |details| {
            details.start_requested_ms = Some(unix_millis(h.fake.now()));
            details.permission_wait_elapsed_ms = Some(40_000);
        })
        .unwrap();
    {
        let mut f = h.fake.data();
        f.bundle = Some(TO);
        f.daemon_version = TO;
        f.pid = None;
        f.last_exit = 1;
    }
    h.fake.sleep(Duration::from_secs(300)).await;
    let mut states = Vec::new();
    let error = h
        .app(TO)
        .reconcile(&mut |s| states.push(s))
        .await
        .unwrap_err();
    assert_eq!(h.fake.seconds(), 415);
    assert_eq!(error.detail["rollback_path"], "not_serving");
    assert!(states.contains(&UpdateState::WaitingPermission));
    let txn = h.txn().unwrap();
    assert_eq!(txn.phase, "waiting_daemon");
    assert_eq!(
        h.coordinator
            .store
            .install_details(&txn)
            .unwrap()
            .permission_wait_elapsed_ms,
        None
    );
}

#[tokio::test]
async fn expired_budget_on_first_relaunch_still_checks_the_not_serving_path() {
    let h = Harness::new();
    h.fake.data().boot = Boot::Never;
    assert_eq!(h.install().await, InstallOutcome::Relaunch);
    h.fake.sleep(START_BUDGET + POLL).await;
    let at = h.fake.seconds();
    let mut failed_at = None;
    let error = h
        .app(TO)
        .reconcile(&mut |state| {
            if matches!(state, UpdateState::DaemonFailed { .. }) {
                failed_at = Some(h.fake.seconds());
            }
        })
        .await
        .unwrap_err();
    // Bootstrap runs after relaunch, so the start budget is re-anchored
    // even when the previous process's clock already expired.
    assert_eq!(failed_at, Some(at + START_BUDGET.as_secs()));
    assert_eq!(h.fake.seconds(), failed_at.unwrap() + NO_PID_GAP.as_secs());
    assert_eq!(error.detail["rollback_path"], "not_serving");
    assert!(h.txn().is_some());
}

#[tokio::test]
async fn startup_uses_a_fresh_budget_if_the_app_died_before_bootstrap() {
    let h = Harness::new();
    let txn = h.record(Phase::StartingDaemon, true, Some(true));
    h.coordinator
        .store
        .edit_install(&txn, None, |details| {
            details.start_requested_ms = Some(unix_millis(h.fake.now()));
        })
        .unwrap();
    {
        let mut f = h.fake.data();
        f.bundle = Some(TO);
        f.daemon_version = TO;
        f.loaded = false;
        f.pid = None;
        f.boot = Boot::Codesign(70);
    }
    h.fake.sleep(Duration::from_secs(300)).await;
    assert_eq!(h.reconcile().await, InstallOutcome::Updated);
    assert_eq!(h.fake.seconds(), 370);
    assert_eq!(h.fake.trace(), ["bootstrap"]);
}

#[tokio::test]
async fn a_busy_daemon_holding_its_lock_cannot_use_the_not_serving_path() {
    let h = Harness::new();
    h.fake.data().boot = Boot::Never;
    assert_eq!(h.install().await, InstallOutcome::Relaunch);
    h.fake.data().lock_busy = true;
    let error = h.app(TO).reconcile(&mut |_| {}).await.unwrap_err();
    assert_eq!(error.reason(), Some("start_timeout"));
    assert!(error.detail["rollback_path"].is_null());
    assert!(h.txn().is_some());
}

#[tokio::test]
async fn startup_waits_for_unload_without_repeating_bootout() {
    let h = Harness::new();
    let txn = h.record(Phase::Bootout, true, Some(true));
    {
        let mut f = h.fake.data();
        f.pid = None;
        f.disabled = true;
    }
    assert_eq!(h.reconcile().await, InstallOutcome::FenceUncertain);
    assert_eq!(h.txn(), Some(txn));
    assert!(h.fake.trace().is_empty());
    assert!(h.fake.data().disabled);
}

#[cfg(target_os = "macos")]
struct WireDaemon {
    fake: Arc<Fake>,
    path: PathBuf,
    _directory: tempfile::TempDir,
    closed: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(target_os = "macos")]
impl WireDaemon {
    fn start(fake: Arc<Fake>) -> Self {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let directory = tempfile::tempdir_in("/tmp").unwrap();
        let path = directory.path().join("daemon.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let running = closed.clone();
        let handler = fake.clone();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            for stream in listener.incoming() {
                if running.load(AtomicOrdering::SeqCst) {
                    break;
                }
                let stream = stream.unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(&stream);
                let mut writer = &stream;
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() != 0 {
                    let request: Value = serde_json::from_str(&line).unwrap();
                    line.clear();
                    let params = &request["params"];
                    let result = match request["method"].as_str().unwrap() {
                        "daemon_status" => {
                            assert_eq!(*params, json!({"verify":false}));
                            runtime.block_on(InstallDaemon::status(handler.as_ref()))
                        }
                        "drain" => {
                            let lease_id = params["lease_id"].as_str();
                            let snapshot = runtime
                                .block_on(InstallDaemon::status(handler.as_ref()))
                                .unwrap();
                            let expected = identity(&snapshot).unwrap();
                            let action = match (
                                params["seal"].as_bool(),
                                params["on"].as_bool(),
                                lease_id,
                            ) {
                                (Some(true), None, Some(lease_id)) => {
                                    assert_eq!(
                                        *params,
                                        strata_client::drain_seal_params(lease_id, "stop")
                                    );
                                    DrainAction::SealStop { lease_id }
                                }
                                (_, Some(true), None) => {
                                    assert_eq!(*params, strata_client::drain_on_params(None));
                                    DrainAction::Acquire {
                                        ttl_s: 120,
                                        expected: &expected,
                                    }
                                }
                                (_, Some(true), Some(lease_id)) => {
                                    assert_eq!(
                                        *params,
                                        strata_client::drain_on_params(Some(lease_id))
                                    );
                                    DrainAction::Renew {
                                        lease_id,
                                        ttl_s: 120,
                                    }
                                }
                                (_, Some(false), Some(lease_id)) => {
                                    assert_eq!(
                                        *params,
                                        strata_client::drain_cancel_params(lease_id)
                                    );
                                    DrainAction::Release { lease_id }
                                }
                                _ => panic!("unexpected drain request shape"),
                            };
                            runtime
                                .block_on(handler.drain(action))
                                .map(|id| id.map_or_else(|| json!({}), |id| json!({"lease_id":id})))
                        }
                        method => panic!("unexpected method {method}"),
                    };
                    let reply = match result {
                        Ok(data) => {
                            json!({"id":request["id"], "ok":true, "data":data, "error":null})
                        }
                        Err(error) => {
                            json!({"id":request["id"], "ok":false, "data":{}, "error":error})
                        }
                    };
                    writeln!(writer, "{reply}").unwrap();
                }
            }
        });
        Self {
            fake,
            path,
            _directory: directory,
            closed,
            thread: Some(thread),
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for WireDaemon {
    fn drop(&mut self) {
        self.closed.store(true, AtomicOrdering::SeqCst);
        let _ = UnixStream::connect(&self.path);
        if let Some(thread) = self.thread.take()
            && !std::thread::panicking()
        {
            thread.join().unwrap();
        }
    }
}

#[cfg(target_os = "macos")]
impl InstallDaemon for WireDaemon {
    fn status(&self) -> UpdateFuture<'_, Result<Value, GuiError>> {
        Box::pin(super::super::status_at(&self.path))
    }
    fn drain<'a>(
        &'a self,
        action: DrainAction<'a>,
    ) -> UpdateFuture<'a, Result<Option<String>, GuiError>> {
        Box::pin(super::super::drain_at(&self.path, action))
    }
    fn quiescent(&self) -> Result<bool, GuiError> {
        self.fake.quiescent()
    }
    fn close_error(&self, after: SystemTime) -> Option<Value> {
        self.fake.close_error(after)
    }
    fn retained_store_schema(&self) -> Option<u32> {
        self.fake.retained_store_schema()
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn signed_fake_update_drains_over_the_socket_and_finishes_after_relaunch() {
    let mut h = Harness::new();
    let daemon = Arc::new(WireDaemon::start(h.fake.clone()));
    h.coordinator.adapters.daemon = daemon.clone();
    assert_eq!(h.install().await, InstallOutcome::Relaunch);
    assert!(h.txn().is_some());
    let mut app = h.app(TO);
    app.adapters.daemon = daemon;
    assert_eq!(
        app.reconcile(&mut |_| {}).await.unwrap().unwrap(),
        InstallOutcome::Updated
    );
    assert!(h.txn().is_none());
    assert_eq!(
        h.fake.trace(),
        [
            "prepare",
            "acquire",
            "seal",
            "disable",
            "bootout",
            "install",
            "enable",
            "bootstrap"
        ]
    );
}

#[tokio::test]
async fn explicit_rollback_restores_only_with_verified_store_schema() {
    for schema in [FROM_SCHEMA, TO_SCHEMA] {
        let h = Harness::new();
        let txn = h.record(Phase::WaitingDaemon, false, Some(true));
        {
            let mut state = h.fake.data();
            state.bundle = Some(TO);
            state.daemon_version = TO;
            state.pid = None;
            state.last_exit = 1;
        }
        let (config, root) = h.fake.rollback_scope().unwrap();
        fs::create_dir_all(&config).unwrap();
        fs::write(
            config.join("store_state.json"),
            json!({"root":root,"user_version":schema,"migrated_from":null,"at":"2026-01-01T00:00:00Z"}).to_string(),
        ).unwrap();
        fs::create_dir_all(txn.rollback_zip.parent().unwrap()).unwrap();
        fs::write(&txn.rollback_zip, b"verified old archive fixture").unwrap();
        let app = h.app(TO);
        let result = app.rollback_to_previous(&config, &root, &mut |_| {}).await;
        if schema == FROM_SCHEMA {
            assert!(result.unwrap());
            assert_eq!(
                h.fake.trace(),
                ["disable", "bootout", "restore_zip", "enable", "bootstrap"]
            );
            assert_restored_handoff(&h, &txn).await;
        } else {
            assert_eq!(result.unwrap_err().reason(), Some("rollback_unavailable"));
            assert!(h.fake.trace().is_empty());
            assert_eq!(h.txn(), Some(txn));
        }
    }
}

fn prepare_explicit_rollback(h: &Harness, txn: &Txn) -> (PathBuf, PathBuf) {
    {
        let mut state = h.fake.data();
        state.bundle = Some(TO);
        state.daemon_version = TO;
    }
    let (config, root) = h.fake.rollback_scope().unwrap();
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("store_state.json"),
        json!({
            "root": root, "user_version": FROM_SCHEMA, "migrated_from": null, "at": "2026-01-01T00:00:00Z"
        })
        .to_string(),
    )
    .unwrap();
    fs::create_dir_all(txn.rollback_zip.parent().unwrap()).unwrap();
    fs::write(&txn.rollback_zip, b"verified old archive fixture").unwrap();
    (config, root)
}

fn persist_draining_rollback(h: &Harness) -> (Txn, PathBuf, PathBuf) {
    let txn = h.record(Phase::WaitingDaemon, false, Some(true));
    let (config, root) = prepare_explicit_rollback(h, &txn);
    h.begin_rollback(&txn, target_peer(h), &config, &root);
    assert!(h.fake.trace().is_empty());
    (txn, config, root)
}

fn target_peer(h: &Harness) -> RollbackSubject {
    let state = h.fake.data();
    RollbackSubject::Serving(DaemonIdentity {
        pid: state.pid.unwrap(),
        started: SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + state.started),
        version: TO.into(),
    })
}

impl Harness {
    fn begin_rollback(&self, txn: &Txn, subject: RollbackSubject, config: &Path, root: &Path) {
        let coordinator = &self.coordinator;
        coordinator
            .store
            .begin_rollback(
                txn,
                &coordinator.store.id(txn).unwrap(),
                subject,
                coordinator.rollback_scope(config, root),
            )
            .unwrap();
    }

    fn rollback(&self, txn: &Txn) -> RollbackAttempt {
        self.coordinator.store.rollback(txn).unwrap().unwrap()
    }

    fn edit_rollback(&self, txn: &Txn, edit: impl FnOnce(&mut RollbackAttempt)) {
        self.coordinator
            .store
            .advance_rollback(txn, &self.rollback(txn), edit)
            .unwrap()
            .unwrap();
    }

    fn seed_stopping(&self, txn: &Txn, uncertain: bool) {
        self.edit_rollback(txn, |attempt| {
            attempt.phase = RollbackPhase::Stopping;
            attempt.seal_accepted = !uncertain;
            attempt.stop_requested_ms = Some(unix_millis(self.fake.now()));
            if uncertain {
                attempt.admit(RollbackAction::Seal);
            }
        });
    }
}

async fn assert_restored_handoff(h: &Harness, txn: &Txn) {
    // Codex l3r1 #4: the outgoing App closed the verified handoff and left
    // the previous bundle's stamp in the shipped app's format.
    assert!(h.txn().is_none(), "{txn:?}");
    let stamp = fs::read(
        h.coordinator
            .paths
            .app_support
            .join("daemon-registration.json"),
    )
    .unwrap();
    let stamp: Value = serde_json::from_slice(&stamp).unwrap();
    assert_eq!(stamp["version"], FROM);
    assert_eq!(stamp["format"], 0);
    let trace = h.fake.trace();
    assert_eq!(h.app(FROM).reconcile(&mut |_| {}).await.unwrap(), None);
    assert_eq!(h.fake.trace(), trace);
}

#[tokio::test]
async fn explicit_rollback_cancel_during_drain_does_not_replay_on_startup() {
    let h = Harness::new();
    let txn = h.record(Phase::WaitingDaemon, true, Some(true));
    let (config, root) = prepare_explicit_rollback(&h, &txn);
    {
        let mut fake = h.fake.data();
        fake.drain_busy_until = 90;
        fake.pid = Some(PID + 1);
        fake.started = 1;
    }
    let app = h.app(TO);
    let mut last = None;
    let mut requested = false;
    let cancelled = app
        .rollback_to_previous(&config, &root, &mut |state| {
            if !requested && matches!(state, UpdateState::Draining { .. }) && h.fake.data().lease {
                app.cancel().unwrap();
                requested = true;
            }
            last = Some(state);
        })
        .await;
    assert_eq!(h.fake.trace(), ["acquire", "release"]);
    assert!(!h.fake.data().lease);
    let pending = h.txn().unwrap();
    assert_eq!(pending, txn);
    assert!(app.store.rollback(&pending).unwrap().is_none());

    drop(app);
    h.fake.data().drain_busy_until = 0;
    let relaunched = h.app(TO).reconcile(&mut |_| {}).await;
    assert_eq!(h.fake.trace(), ["acquire", "release"]);
    assert_eq!(h.fake.data().bundle, Some(TO));
    assert_eq!(pending.phase, Phase::WaitingDaemon.name());
    assert!(!cancelled.unwrap());
    assert_eq!(last, Some(UpdateState::Cancelled));
    assert_eq!(relaunched.unwrap(), Some(InstallOutcome::Updated));
    assert!(h.txn().is_none());
}

#[tokio::test]
async fn explicit_rollback_cancel_after_stop_restarts_target_on_startup() {
    let h = Harness::new();
    let (txn, _, _) = persist_draining_rollback(&h);
    h.seed_stopping(&txn, true);
    h.app(TO).cancel().unwrap();
    h.fake.data().pid = None;

    let mut last = None;
    let result = h.app(TO).reconcile(&mut |state| last = Some(state)).await;
    assert_eq!(h.fake.trace(), ["kickstart"]);
    assert_eq!(h.fake.data().bundle, Some(TO));
    assert_eq!(result.unwrap(), Some(InstallOutcome::Cancelled));
    assert_eq!(last, Some(UpdateState::Cancelled));
    assert_eq!(h.txn(), Some(txn.clone()));
    assert!(h.coordinator.store.rollback(&txn).unwrap().is_none());
}

#[tokio::test]
async fn explicit_rollback_cancel_during_slow_stop_restarts_target() {
    let h = Harness::new();
    let txn = h.record(Phase::WaitingDaemon, false, Some(true));
    let (config, root) = prepare_explicit_rollback(&h, &txn);
    h.fake.data().stop = Stop::Clean(130);
    let app = h.app(TO);
    let mut last = None;
    let result = app
        .rollback_to_previous(&config, &root, &mut |state| {
            if matches!(state, UpdateState::StopDetail { slow: true, .. }) {
                app.cancel().unwrap();
                assert_eq!(h.rollback(&txn).phase, RollbackPhase::CancelAfterStop);
            }
            last = Some(state);
        })
        .await;
    assert_eq!(h.fake.trace(), ["acquire", "seal", "kickstart"]);
    assert_eq!(h.fake.data().bundle, Some(TO));
    assert!(!result.unwrap());
    assert_eq!(last, Some(UpdateState::Cancelled));
    assert_eq!(h.txn(), Some(txn.clone()));
    assert!(h.coordinator.store.rollback(&txn).unwrap().is_none());
}

#[tokio::test]
async fn explicit_rollback_resumes_draining_before_first_rpc_on_startup_and_retry() {
    for startup in [true, false] {
        let h = Harness::new();
        let (txn, config, root) = persist_draining_rollback(&h);
        let relaunched = h.app(TO);
        if startup {
            assert_eq!(
                relaunched.reconcile(&mut |_| {}).await.unwrap(),
                Some(InstallOutcome::Restored)
            );
        } else {
            assert!(
                relaunched
                    .rollback_to_previous(&config, &root, &mut |_| {})
                    .await
                    .unwrap()
            );
        }
        assert_eq!(
            h.fake.trace(),
            [
                "acquire",
                "seal",
                "disable",
                "bootout",
                "restore_zip",
                "enable",
                "bootstrap"
            ]
        );
        assert_restored_handoff(&h, &txn).await;
    }
}

#[tokio::test]
async fn explicit_rollback_resume_checks_live_identity_and_lease() {
    let h = Harness::new();
    let (txn, config, root) = persist_draining_rollback(&h);
    h.fake.data().answering_pid = Some(PID + 1);
    let error = h.app(TO).reconcile(&mut |_| {}).await.unwrap_err();
    assert_eq!(error.reason(), Some("daemon_identity"));
    assert_eq!(h.txn().as_ref(), Some(&txn));
    assert!(h.fake.trace().is_empty());

    h.fake.data().answering_pid = None;
    h.fake.data().lease = true;
    let error = h
        .app(TO)
        .rollback_to_previous(&config, &root, &mut |_| {})
        .await
        .unwrap_err();
    assert_eq!(error.reason(), Some("draining"));
    assert_eq!(h.txn().as_ref(), Some(&txn));
    assert!(h.fake.data().lease);
    assert!(h.fake.trace().is_empty());
}

#[tokio::test]
async fn explicit_rollback_restores_enabled_label_before_redrain_across_relaunch() {
    for crash_before_recheck in [true, false] {
        let h = Harness::new();
        let app = h.app(TO);
        let txn = h.record(Phase::WaitingDaemon, false, Some(true));
        let (config, root) = prepare_explicit_rollback(&h, &txn);
        {
            let mut state = h.fake.data();
            state.pid = None;
            state.pending_on_disable = true;
        }

        if crash_before_recheck {
            h.begin_rollback(&txn, RollbackSubject::NoPid, &config, &root);
            h.edit_rollback(&txn, |attempt| {
                attempt.was_enabled = true;
                attempt.phase = RollbackPhase::Disabling;
                attempt.admit(RollbackAction::Disable);
            });
            h.fake.disable(AGENT_LABEL).unwrap();
        } else {
            h.fake.data().fail_enable = true;
            let error = app
                .rollback_to_previous(&config, &root, &mut |_| {})
                .await
                .unwrap_err();
            assert_eq!(error.reason(), Some("launchctl_failed"));
            assert_eq!(error.detail["step"], "enable");
            assert_eq!(h.rollback(&txn).phase, RollbackPhase::RollbackEnabling);
            h.fake.data().fail_enable = false;
        }
        assert!(h.fake.data().disabled);
        assert_eq!(h.fake.data().pid, Some(PID + 5));
        assert_eq!(h.fake.trace(), ["disable"]);

        assert_eq!(
            h.app(TO).reconcile(&mut |_| {}).await.unwrap(),
            Some(InstallOutcome::Restored)
        );
        assert_eq!(
            h.fake.trace(),
            [
                "disable",
                "enable",
                "acquire",
                "seal",
                "disable",
                "bootout",
                "restore_zip",
                "enable",
                "bootstrap"
            ]
        );
        assert_restored_handoff(&h, &txn).await;
    }
}

#[derive(Clone, Copy)]
enum DrainGate {
    Status,
    StatusAfterAcquire,
    StatusBeforeRenew,
    AcquireReply,
    AcquireBeforeLostReply,
    SealReply,
}

struct ParkedDaemon {
    fake: Arc<Fake>,
    point: DrainGate,
    triggered: std::sync::atomic::AtomicBool,
    parked: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

impl ParkedDaemon {
    fn attach(h: &Harness, app: &mut InstallCoordinator, point: DrainGate) -> Arc<Self> {
        let gate = Arc::new(Self {
            fake: h.fake.clone(),
            point,
            triggered: std::sync::atomic::AtomicBool::new(false),
            parked: tokio::sync::Notify::new(),
            resume: tokio::sync::Notify::new(),
        });
        app.adapters.daemon = gate.clone();
        gate
    }

    async fn park_once(&self) {
        if !self.triggered.swap(true, AtomicOrdering::SeqCst) {
            self.parked.notify_one();
            self.resume.notified().await;
        }
    }

    async fn wait_until_parked(
        &self,
        worker: std::pin::Pin<&mut impl std::future::Future<Output = Result<bool, GuiError>>>,
    ) {
        tokio::select! {
            biased;
            () = self.parked.notified() => {}
            result = worker => panic!("rollback reached {result:?} before the RPC gate"),
        }
    }
}

impl InstallDaemon for ParkedDaemon {
    fn status(&self) -> UpdateFuture<'_, Result<Value, GuiError>> {
        Box::pin(async {
            let park = match self.point {
                DrainGate::Status => true,
                DrainGate::StatusAfterAcquire => self.fake.data().lease,
                DrainGate::StatusBeforeRenew => self.fake.seconds() >= 30 && self.fake.data().lease,
                _ => false,
            };
            if park {
                self.park_once().await;
            }
            self.fake.status().await
        })
    }

    fn drain<'a>(
        &'a self,
        action: DrainAction<'a>,
    ) -> UpdateFuture<'a, Result<Option<String>, GuiError>> {
        Box::pin(async move {
            let acquire = matches!(action, DrainAction::Acquire { .. });
            let seal = matches!(action, DrainAction::SealStop { .. });
            if acquire && matches!(self.point, DrainGate::AcquireBeforeLostReply) {
                self.park_once().await;
                self.fake.drain(action).await?;
                return Err(problem(
                    Code::Unknown,
                    "socket_closed",
                    "lost acquire reply",
                ));
            }
            let result = self.fake.drain(action).await;
            if acquire && matches!(self.point, DrainGate::AcquireReply)
                || seal && matches!(self.point, DrainGate::SealReply)
            {
                self.park_once().await;
            }
            result
        })
    }

    fn quiescent(&self) -> Result<bool, GuiError> {
        self.fake.quiescent()
    }

    fn close_error(&self, after: SystemTime) -> Option<Value> {
        self.fake.close_error(after)
    }

    fn retained_store_schema(&self) -> Option<u32> {
        self.fake.retained_store_schema()
    }
}

fn journal(h: &Harness) -> PathBuf {
    h.fake.update_lock.with_extension("json")
}

#[tokio::test]
async fn rollback_cancel_ack_survives_exit_and_lease_expiry() {
    let h = Harness::new();
    let txn = h.record(Phase::WaitingPermission, true, Some(true));
    let (config, root) = prepare_explicit_rollback(&h, &txn);
    h.coordinator
        .store
        .edit_install(&txn, None, |details| {
            details.start_requested_ms = Some(unix_millis(h.fake.now()) - 10_000);
            details.permission_wait_elapsed_ms = Some(10_000);
        })
        .unwrap();
    let parent: Value =
        serde_json::from_slice::<Value>(&fs::read(journal(&h)).unwrap()).unwrap()["txn"].clone();
    {
        let mut fake = h.fake.data();
        fake.pid = Some(PID + 20);
        fake.started = 1;
        fake.lease_expires = Some(120);
        fake.drain_busy_until = 90;
    }
    let mut app = h.app(TO);
    let gate = ParkedDaemon::attach(&h, &mut app, DrainGate::StatusAfterAcquire);
    let mut progress = |_| {};
    let mut worker = Box::pin(app.rollback_to_previous(&config, &root, &mut progress));
    gate.wait_until_parked(worker.as_mut()).await;
    assert_eq!(h.fake.trace(), ["acquire"]);
    assert!(h.fake.data().lease);

    app.cancel().unwrap();
    let acknowledged = fs::read(journal(&h)).unwrap();
    drop(worker);
    drop(app);
    assert!(h.rollback(&txn).withdrawn());
    fs::write(journal(&h), &acknowledged).unwrap();

    let mut observed = Vec::new();
    assert_eq!(
        h.app(TO)
            .reconcile(&mut |state| {
                let seconds = h.fake.seconds();
                if seconds < 120 {
                    assert!(matches!(state, UpdateState::Draining { .. }));
                    assert_eq!(fs::read(journal(&h)).unwrap(), acknowledged);
                    assert_eq!(h.fake.trace(), ["acquire"]);
                    observed.push(seconds);
                }
            })
            .await
            .unwrap(),
        Some(InstallOutcome::Cancelled)
    );
    assert_eq!(observed.first(), Some(&0));
    assert_eq!(observed.last(), Some(&119));
    let saved: Value = serde_json::from_slice(&fs::read(journal(&h)).unwrap()).unwrap();
    assert_eq!(saved["txn"], parent);
    assert_eq!(h.fake.data().bundle, Some(TO));
    assert_eq!(h.fake.trace(), ["acquire"]);
    assert_eq!(
        h.app(TO).reconcile(&mut |_| {}).await.unwrap(),
        Some(InstallOutcome::Updated)
    );
    assert!(h.txn().is_none());
}

#[tokio::test]
async fn rollback_saved_stop_redrains_or_retains_target() {
    for lost_seal in [false, true] {
        let h = Harness::new();
        let (txn, config, root) = persist_draining_rollback(&h);
        {
            let mut state = h.fake.data();
            if lost_seal {
                state.seal_race = Some("reply_lost_with_lease");
                state.lease_expires = Some(15);
            } else {
                state.stop = Stop::Respawn;
            }
        }
        assert!(
            h.app(TO)
                .rollback_to_previous(&config, &root, &mut |_| {})
                .await
                .unwrap()
        );
        assert_eq!(
            h.fake.trace(),
            [
                "acquire",
                "seal",
                "acquire",
                "seal",
                "disable",
                "bootout",
                "restore_zip",
                "enable",
                "bootstrap"
            ]
        );
        if lost_seal {
            let spans: Vec<_> = h
                .fake
                .data()
                .calls
                .iter()
                .filter_map(|(op, at)| (*op == "acquire").then_some(*at))
                .collect();
            assert!(spans[1] >= 15);
        }
        assert_restored_handoff(&h, &txn).await;
    }

    for startup in [false, true] {
        for withdrawn in [false, true] {
            for replacement in [false, true] {
                let h = Harness::new();
                let (txn, config, root) = persist_draining_rollback(&h);
                h.seed_stopping(&txn, true);
                if withdrawn {
                    h.app(TO).cancel().unwrap();
                    assert_eq!(h.rollback(&txn).phase, RollbackPhase::CancelAfterStop);
                }
                let app = h.app(TO);
                assert_eq!(
                    app.recovery(&txn, &config, &root).await.unwrap()["rollback_version"],
                    FROM
                );
                {
                    let mut state = h.fake.data();
                    if replacement {
                        state.pid = Some(PID + 2);
                        state.started = 1;
                    } else {
                        state.lease = true;
                        state.lease_expires = Some(7);
                    }
                }
                let mut last = None;
                if startup {
                    let outcome = app
                        .reconcile(&mut |state| last = Some(state))
                        .await
                        .unwrap();
                    assert_eq!(
                        outcome,
                        Some(if withdrawn {
                            InstallOutcome::Cancelled
                        } else {
                            InstallOutcome::Restored
                        })
                    );
                } else {
                    assert_eq!(
                        app.rollback_to_previous(&config, &root, &mut |state| last = Some(state))
                            .await
                            .unwrap(),
                        !withdrawn
                    );
                }
                if withdrawn {
                    assert_eq!(last, Some(UpdateState::Cancelled));
                    assert!(h.fake.trace().is_empty());
                    assert_eq!(h.fake.data().bundle, Some(TO));
                    assert_eq!(h.txn().as_ref(), Some(&txn));
                    assert!(app.store.rollback(&txn).unwrap().is_none());
                } else {
                    assert_eq!(
                        h.fake.trace(),
                        [
                            "acquire",
                            "seal",
                            "disable",
                            "bootout",
                            "restore_zip",
                            "enable",
                            "bootstrap"
                        ]
                    );
                    assert_restored_handoff(&h, &txn).await;
                }
            }
        }
    }

    let h = Harness::new();
    let (txn, _, _) = persist_draining_rollback(&h);
    h.seed_stopping(&txn, true);
    h.app(TO).cancel().unwrap();
    {
        let mut state = h.fake.data();
        state.stop = Stop::Loop;
        state.seal_at = Some(0);
        state.lease = true;
    }
    assert_eq!(
        h.app(TO).reconcile(&mut |_| {}).await.unwrap(),
        Some(InstallOutcome::NotStarting)
    );
    assert!(h.fake.seconds() >= 10);
    assert!(h.fake.trace().is_empty());
    assert_eq!(h.txn().as_ref(), Some(&txn));

    let h = Harness::new();
    let (txn, config, root) = persist_draining_rollback(&h);
    h.fake.data().seal_race = Some("clean_reply_lost");
    assert!(
        h.app(TO)
            .rollback_to_previous(&config, &root, &mut |_| {})
            .await
            .unwrap()
    );
    assert_eq!(
        h.fake.trace(),
        [
            "acquire",
            "seal",
            "disable",
            "bootout",
            "restore_zip",
            "enable",
            "bootstrap"
        ]
    );
    assert_restored_handoff(&h, &txn).await;
}

#[tokio::test]
async fn rollback_late_rpc_reply_preserves_withdrawal() {
    for (point, refusal, expected) in [
        (DrainGate::Status, None, &[][..]),
        (
            DrainGate::StatusBeforeRenew,
            None,
            &["acquire", "release"][..],
        ),
        (DrainGate::AcquireReply, None, &["acquire", "release"][..]),
        (
            DrainGate::SealReply,
            Some("not_idle"),
            &["acquire", "seal", "release"][..],
        ),
        (
            DrainGate::SealReply,
            Some("lease_lost"),
            &["acquire", "seal"][..],
        ),
    ] {
        let h = Harness::new();
        let (txn, config, root) = persist_draining_rollback(&h);
        {
            let mut state = h.fake.data();
            state.seal_race = refusal;
            if matches!(point, DrainGate::StatusBeforeRenew) {
                state.drain_busy_until = 90;
            }
        }
        let mut app = h.app(TO);
        let gate = ParkedDaemon::attach(&h, &mut app, point);
        let mut observed_cancel_after_stop = false;
        let mut progress = |state| {
            if state == UpdateState::Stopping && matches!(point, DrainGate::SealReply) {
                observed_cancel_after_stop = true;
                let snapshot = h.rollback(&txn);
                assert!(snapshot.withdrawn());
                assert_eq!(snapshot.phase, RollbackPhase::CancelAfterStop);
            }
        };
        let mut worker = Box::pin(app.rollback_to_previous(&config, &root, &mut progress));
        gate.wait_until_parked(worker.as_mut()).await;
        app.cancel().unwrap();
        assert!(h.rollback(&txn).withdrawn());
        gate.resume.notify_one();
        assert!(!worker.await.unwrap());
        assert_eq!(
            observed_cancel_after_stop,
            matches!(point, DrainGate::SealReply)
        );
        assert_eq!(h.fake.trace(), expected);
        assert_eq!(h.txn().as_ref(), Some(&txn));
        assert!(app.store.rollback(&txn).unwrap().is_none());
    }

    let h = Harness::new();
    let (txn, config, root) = persist_draining_rollback(&h);
    let mut app = h.app(TO);
    let gate = ParkedDaemon::attach(&h, &mut app, DrainGate::AcquireBeforeLostReply);
    let mut progress = |_| {};
    let mut worker = Box::pin(app.rollback_to_previous(&config, &root, &mut progress));
    gate.wait_until_parked(worker.as_mut()).await;
    app.cancel().unwrap();
    assert!(!h.fake.data().lease);
    let check_pending = async |expected| {
        let mut last = None;
        let error = h
            .app(TO)
            .reconcile(&mut |state| last = Some(state))
            .await
            .unwrap_err();
        assert_eq!(error.reason(), Some("drain_release_unconfirmed"));
        assert!(matches!(last, Some(UpdateState::Draining { .. })));
        assert_eq!(h.rollback(&txn).action(), Some(RollbackAction::Acquire));
        assert!(h.rollback(&txn).withdrawn());
        assert_eq!(h.fake.trace(), expected);
    };
    check_pending(&[][..]).await;
    h.fake.data().lease_expires = Some(120);
    gate.resume.notify_one();
    assert_eq!(
        worker.await.unwrap_err().reason(),
        Some("drain_release_unconfirmed")
    );
    check_pending(&["acquire"][..]).await;
    h.fake.elapsed.store(240, AtomicOrdering::SeqCst);
    assert!(!h.fake.data().lease);
    check_pending(&["acquire"][..]).await;

    {
        let mut state = h.fake.data();
        state.pid = Some(PID + 22);
        state.started = 241;
    }
    assert_eq!(
        h.app(TO).reconcile(&mut |_| {}).await.unwrap(),
        Some(InstallOutcome::Cancelled)
    );
    assert_eq!(h.fake.trace(), ["acquire"]);

    let h = Harness::new();
    let (txn, _, _) = persist_draining_rollback(&h);
    let app = h.app(TO);
    let before = fs::read(journal(&h)).unwrap();
    h.fake.block_journal_writes();
    assert_eq!(app.cancel().unwrap_err().reason(), Some("update_txn_io"));
    assert_eq!(fs::read(journal(&h)).unwrap(), before);
    fs::remove_dir(&h.fake.update_lock).unwrap();
    app.store.fail_next_cancel_sync();
    assert_eq!(app.cancel().unwrap_err().reason(), Some("update_txn_io"));
    assert!(h.rollback(&txn).withdrawn());
    assert!(h.fake.trace().is_empty());

    let h = Harness::new();
    let (txn, _, _) = persist_draining_rollback(&h);
    h.edit_rollback(&txn, |attempt| {
        attempt.was_enabled = true;
        attempt.phase = RollbackPhase::Bootout;
        attempt.bootout_admitted = true;
        attempt.admit(RollbackAction::Bootout);
    });
    let before = fs::read(journal(&h)).unwrap();
    assert_eq!(
        h.app(TO).cancel().unwrap_err().reason(),
        Some("update_not_cancellable")
    );
    assert_eq!(fs::read(journal(&h)).unwrap(), before);
    assert!(h.fake.trace().is_empty());
}

fn seed_exchange(h: &Harness, txn: &Txn, displaced: &str) -> ExchangeEvidence {
    let installed = &h.fake.bundle;
    let staged = installed
        .parent()
        .unwrap()
        .join(".git-strata-bundle.saved")
        .join(installed.file_name().unwrap());
    fs::create_dir_all(&staged).unwrap();
    let previous = probe_bundle(h.fake.as_ref(), &staged)
        .map_err(super::super::bundle::ProbeError::into_error)
        .unwrap();
    let target = probe_bundle(h.fake.as_ref(), installed)
        .map_err(super::super::bundle::ProbeError::into_error)
        .unwrap();
    let evidence = ExchangeEvidence {
        staged,
        previous,
        target,
    };
    h.edit_rollback(txn, |attempt| {
        attempt.was_enabled = true;
        attempt.owns_fence = true;
        attempt.bootout_admitted = true;
        attempt.unloaded = true;
        attempt.phase = RollbackPhase::Restoring;
        attempt.exchange = Some(evidence.clone());
        attempt.admit(RollbackAction::Exchange);
    });
    h.fake.swap_previous(installed, &evidence.staged, displaced);
    h.fake.data().calls.clear();
    evidence
}

#[tokio::test]
async fn rollback_fence_and_exchange_relaunch_respect_saved_results() {
    for loaded in [true, false] {
        let h = Harness::new();
        let (txn, config, root) = persist_draining_rollback(&h);
        h.edit_rollback(&txn, |attempt| attempt.phase = RollbackPhase::Fencing);
        {
            let mut state = h.fake.data();
            state.pid = None;
            state.disabled = true;
            state.loaded = loaded;
        }
        let before = fs::read(journal(&h)).unwrap();
        let error = h
            .app(TO)
            .rollback_to_previous(&config, &root, &mut |_| {})
            .await
            .unwrap_err();
        assert_eq!(error.reason(), Some("agent_disabled"));
        assert!(h.fake.trace().is_empty());
        assert_eq!(fs::read(journal(&h)).unwrap(), before);
    }

    let h = Harness::new();
    let (txn, config, root) = persist_draining_rollback(&h);
    {
        let mut state = h.fake.data();
        state.pid = None;
        state.disable = Disable::PreflightFails;
        state.external_disable_during_refusal = true;
    }
    assert_eq!(
        h.app(TO)
            .rollback_to_previous(&config, &root, &mut |_| {})
            .await
            .unwrap_err()
            .reason(),
        Some("agent_disabled")
    );
    assert_eq!(
        h.rollback(&txn).target_recovery,
        Some(TargetRecovery::DisableRefused)
    );
    assert!(!h.rollback(&txn).owns_fence);
    assert_eq!(h.fake.trace(), ["disable_preflight"]);

    let h = Harness::new();
    let (txn, _, _) = persist_draining_rollback(&h);
    h.edit_rollback(&txn, |attempt| {
        attempt.phase = RollbackPhase::Disabling;
        attempt.was_enabled = true;
        attempt.admit(RollbackAction::Disable);
    });
    h.fake.data().pid = None;
    let before = fs::read(journal(&h)).unwrap();
    assert_eq!(
        h.app(TO).reconcile(&mut |_| {}).await.unwrap_err().reason(),
        Some("update_not_quiescent")
    );
    assert_eq!(fs::read(journal(&h)).unwrap(), before);
    assert!(h.fake.trace().is_empty());
    h.fake.data().disabled = true;
    assert_eq!(
        h.app(TO).reconcile(&mut |_| {}).await.unwrap(),
        Some(InstallOutcome::Restored)
    );
    assert_eq!(
        h.fake.trace(),
        ["bootout", "restore_zip", "enable", "bootstrap"]
    );
    assert_restored_handoff(&h, &txn).await;

    for (disable, bootout, exchange_refused, continuation, trace) in [
        (
            Disable::PreflightFails,
            Bootout::Unload,
            false,
            TargetRecovery::DisableRefused,
            &["disable_preflight", "kickstart"][..],
        ),
        (
            Disable::Ready,
            Bootout::Failed,
            false,
            TargetRecovery::BootoutFailed,
            &["disable", "bootout", "enable", "kickstart"][..],
        ),
        (
            Disable::Ready,
            Bootout::PreflightFails,
            false,
            TargetRecovery::BootoutFailed,
            &["disable", "bootout_preflight", "enable", "kickstart"][..],
        ),
        (
            Disable::Ready,
            Bootout::Unload,
            true,
            TargetRecovery::ExchangeRefused,
            &["disable", "bootout", "enable", "bootstrap"][..],
        ),
    ] {
        let h = Harness::new();
        let (txn, config, root) = persist_draining_rollback(&h);
        {
            let mut state = h.fake.data();
            state.pid = None;
            state.disable = disable;
            state.bootout = bootout;
            state.exchange_refused = exchange_refused;
            state.expected_target_recovery = Some(continuation);
        }
        assert!(
            !h.app(TO)
                .rollback_to_previous(&config, &root, &mut |_| {})
                .await
                .unwrap()
        );
        assert_eq!(h.fake.trace(), trace);
        assert_eq!(h.fake.data().bundle, Some(TO));
        assert!(!h.fake.data().disabled);
        assert_eq!(h.txn().as_ref(), Some(&txn));
        assert!(h.coordinator.store.rollback(&txn).unwrap().is_none());
    }

    let h = Harness::new();
    let (txn, _, _) = persist_draining_rollback(&h);
    h.edit_rollback(&txn, |attempt| {
        attempt.phase = RollbackPhase::Bootout;
        attempt.was_enabled = true;
        attempt.owns_fence = true;
        attempt.bootout_admitted = true;
        attempt.admit(RollbackAction::Bootout);
    });
    {
        let mut state = h.fake.data();
        state.pid = None;
        state.disabled = true;
    }
    let before = fs::read(journal(&h)).unwrap();
    assert_eq!(
        h.app(TO).reconcile(&mut |_| {}).await.unwrap(),
        Some(InstallOutcome::FenceUncertain)
    );
    assert_eq!(fs::read(journal(&h)).unwrap(), before);
    assert!(h.fake.trace().is_empty());
    h.fake.data().loaded = false;
    assert_eq!(
        h.app(TO).reconcile(&mut |_| {}).await.unwrap(),
        Some(InstallOutcome::Restored)
    );
    assert_eq!(h.fake.trace(), ["restore_zip", "enable", "bootstrap"]);
    assert_restored_handoff(&h, &txn).await;

    for displaced in ["0.3.2", TO] {
        let h = Harness::new();
        let (txn, _, _) = persist_draining_rollback(&h);
        {
            let mut state = h.fake.data();
            state.pid = None;
            state.disabled = true;
            state.loaded = false;
        }
        let evidence = seed_exchange(&h, &txn, displaced);
        let before = fs::read(journal(&h)).unwrap();
        if displaced == TO {
            // Startup in the predecessor consumes a verified exchange without a new swap.
            assert_eq!(
                h.app(FROM).reconcile(&mut |_| {}).await.unwrap(),
                Some(InstallOutcome::Restored)
            );
            assert_eq!(h.fake.trace(), ["enable", "bootstrap"]);
            assert!(!evidence.staged.exists());
            assert!(h.txn().is_none());
        } else {
            assert_eq!(
                h.app(FROM)
                    .reconcile(&mut |_| {})
                    .await
                    .unwrap_err()
                    .reason(),
                Some("restore_destination_changed")
            );
            assert!(h.fake.data().disabled);
            assert!(evidence.staged.exists());
            assert!(h.fake.trace().is_empty());
            assert_eq!(fs::read(journal(&h)).unwrap(), before);
        }
    }

    for malformed in [None, Some(json!({"sealed": false}))] {
        for stopping in [true, false] {
            let h = Harness::new();
            let (txn, _, _) = persist_draining_rollback(&h);
            if stopping {
                h.seed_stopping(&txn, true);
            } else {
                h.edit_rollback(&txn, |attempt| {
                    retain_target(attempt, TargetRecovery::Cancelled)
                });
            }
            h.app(TO).cancel().unwrap();
            {
                let mut state = h.fake.data();
                state.drain_status_override = Some(malformed.clone());
                state.drain_status_override_until = Some(6);
            }
            assert_eq!(
                h.app(TO).reconcile(&mut |_| {}).await.unwrap(),
                Some(InstallOutcome::Cancelled)
            );
            assert!(h.fake.seconds() >= 6);
            assert!(h.fake.trace().is_empty());
        }
    }
}

/// Codex l2r2 #4: the rollback's bootstrap of the previous daemon outlives
/// its deadline, lands later, and a 0.3.4–0.3.6 CLI boots it out. Startup
/// reconciliation keeps it down (the dispatch was journaled with the
/// admission); the explicit Roll Back resumes and starts it.
#[tokio::test]
async fn a_rollback_launch_that_was_stopped_is_resumed_only_on_request() {
    let h = Harness::new();
    let (txn, config, root) = persist_draining_rollback(&h);
    {
        let mut state = h.fake.data();
        state.pid = None;
        state.disabled = true;
        state.loaded = false;
    }
    seed_exchange(&h, &txn, TO);
    h.fake.data().bootstrap_times_out = true;
    assert!(h.app(FROM).reconcile(&mut |_| {}).await.is_err());
    assert_eq!(bootstraps(&h), 1);
    {
        // The child lands, then the frozen CLI's bootout unloads the job.
        let mut f = h.fake.data();
        f.bootstrap_times_out = false;
        f.outstanding = false;
        f.loaded = false;
    }
    let error = h.app(FROM).reconcile(&mut |_| {}).await.unwrap_err();
    assert_eq!(error.reason(), Some("cli_stopped"));
    assert_eq!(bootstraps(&h), 1);
    assert!(h.txn().is_some());
    // The user asks: Roll Back resumes the saved attempt and starts it.
    h.app(FROM)
        .rollback_to_previous(&config, &root, &mut |_| {})
        .await
        .unwrap();
    assert_eq!(bootstraps(&h), 2);
}

/// Codex l3r1 #5a: the rollback verified its bootstrap of the previous
/// daemon and settled the admission, then the app exited before the phase
/// left `StartingPrevious`, and a frozen CLI unloaded the job. The saved
/// launch alone (no pending admission) is a stop: startup reconciliation
/// keeps it down for the explicit Roll Back.
#[tokio::test]
async fn a_settled_rollback_launch_that_was_stopped_is_not_bootstrapped_again() {
    let h = Harness::new();
    let (txn, _, _) = persist_draining_rollback(&h);
    {
        let mut state = h.fake.data();
        state.pid = None;
        state.disabled = true;
        state.loaded = false;
    }
    seed_exchange(&h, &txn, TO);
    h.fake.data().bootstrap_times_out = true;
    assert!(h.app(FROM).reconcile(&mut |_| {}).await.is_err());
    assert_eq!(bootstraps(&h), 1);
    {
        let mut f = h.fake.data();
        f.bootstrap_times_out = false;
        f.outstanding = false;
        f.loaded = false;
        f.pid = None;
    }
    // The settlement as it was saved: no admission, the launch kept.
    h.edit_rollback(&txn, |attempt| attempt.pending = None);
    let attempt = h.rollback(&txn);
    assert_eq!(attempt.phase, RollbackPhase::StartingPrevious);
    assert!(attempt.launch_dispatched && attempt.pending.is_none());
    let error = h.app(FROM).reconcile(&mut |_| {}).await.unwrap_err();
    assert_eq!(error.reason(), Some("cli_stopped"));
    assert_eq!(bootstraps(&h), 1, "{:?}", h.fake.trace());
    assert!(h.txn().is_some());
}

// Hot swap (hold, swap, restart): crash recovery of a held daemon. A held
// lease has no TTL, so recovery must release or restart it.

impl Harness {
    fn record_hot(&self, phase: Phase, held: bool) -> Txn {
        let txn = self.record(phase, true, Some(true));
        self.coordinator
            .store
            .edit_install(&txn, None, |details| details.hot = true)
            .unwrap();
        if held {
            let mut f = self.fake.data();
            f.lease = true;
            f.hold = true;
        }
        txn
    }
}

#[tokio::test]
async fn an_orphaned_hold_is_released_when_the_swap_never_happened() {
    for phase in [Phase::Holding, Phase::Installing] {
        let h = Harness::new();
        h.record_hot(phase, true);
        assert_eq!(
            h.reconcile().await,
            InstallOutcome::Interrupted { from: FROM.into() }
        );
        assert_eq!(h.fake.trace(), ["release"]);
        let f = h.fake.data();
        assert!(!f.hold && !f.lease);
        drop(f);
        assert!(h.txn().is_none());
    }
}

#[tokio::test]
async fn a_hold_that_already_ended_needs_no_release() {
    let h = Harness::new();
    h.record_hot(Phase::Holding, false);
    assert_eq!(
        h.reconcile().await,
        InstallOutcome::Interrupted { from: FROM.into() }
    );
    assert!(h.fake.trace().is_empty());
    assert!(h.txn().is_none());
}

#[tokio::test]
async fn a_swapped_bundle_with_a_held_old_daemon_is_restarted_and_verified() {
    let h = Harness::new();
    h.record_hot(Phase::Installing, true);
    h.fake.data().bundle = Some(TO);
    assert_eq!(h.reconcile().await, InstallOutcome::Updated);
    assert_eq!(h.fake.trace(), ["seal_restart"]);
    let f = h.fake.data();
    assert_eq!((f.daemon_version, f.pid), (TO, Some(PID + 1)));
    assert!(!f.hold && !f.lease && f.loaded && !f.disabled);
    drop(f);
    assert!(h.txn().is_none());
}

#[tokio::test]
async fn a_missing_bundle_releases_the_hold_and_reports_it() {
    let h = Harness::new();
    let txn = h.record_hot(Phase::Installing, true);
    h.fake.data().bundle = None;
    let mut states = Vec::new();
    let error = h
        .app(FROM)
        .reconcile(&mut |state| states.push(state))
        .await
        .unwrap_err();
    assert_eq!(error.reason(), Some("hold_bundle_invalid"));
    assert_eq!(states.last(), Some(&UpdateState::RestoreFailed));
    assert_eq!(h.fake.trace(), ["release"]);
    assert!(!h.fake.data().hold);
    // The journal stays: the restore flow still has what it needs.
    assert_eq!(h.txn().map(|t| t.phase), Some(txn.phase));
}

#[tokio::test]
async fn holding_without_the_hot_flag_is_not_a_phase_this_app_wrote() {
    let h = Harness::new();
    h.record(Phase::Holding, true, Some(true));
    let error = h.app(FROM).reconcile(&mut |_| {}).await.unwrap_err();
    assert_eq!(error.reason(), Some("update_txn_unexpected"));
}

#[tokio::test]
async fn a_hot_drain_journals_holding_before_it_seals_hold() {
    let h = Harness::new();
    let mut txn = h.record(Phase::Draining, true, Some(true));
    let seal = h
        .coordinator
        .drain_and_seal(&mut txn, true, &mut |_| {})
        .await
        .unwrap();
    assert!(seal == Seal::Held);
    assert_eq!(h.fake.trace(), ["acquire", "seal_hold"]);
    assert_eq!(txn.phase, Phase::Holding.name());
    assert!(h.coordinator.store.install_details(&txn).unwrap().hot);
    assert_eq!(h.txn().map(|t| t.phase), Some(Phase::Holding.name().into()));
    {
        let f = h.fake.data();
        assert!(f.hold && f.lease && f.pid == Some(PID));
    }
    // Recovery from exactly here releases the hold.
    assert_eq!(
        h.reconcile().await,
        InstallOutcome::Interrupted { from: FROM.into() }
    );
    assert!(!h.fake.data().hold);
}

#[tokio::test]
async fn a_refused_hold_seal_returns_to_draining_without_the_hot_flag() {
    let h = Harness::new();
    let mut txn = h.record(Phase::Draining, true, Some(true));
    h.fake.data().seal_race = Some("not_idle");
    let seal = h
        .coordinator
        .drain_and_seal(&mut txn, true, &mut |_| {})
        .await
        .unwrap();
    assert!(seal == Seal::Held);
    // The refusal went back to draining (not hot) and the lease was renewed;
    // the retry journaled `holding` with the hot flag again.
    assert_eq!(
        h.fake.trace(),
        ["acquire", "seal_hold", "renew", "seal_hold"]
    );
    assert!(h.coordinator.store.install_details(&txn).unwrap().hot);
    // A cold seal never sets the flag.
    let h = Harness::new();
    let mut txn = h.record(Phase::Draining, true, Some(true));
    h.coordinator
        .drain_and_seal(&mut txn, false, &mut |_| {})
        .await
        .unwrap();
    assert_eq!(txn.phase, Phase::Stopping.name());
    assert!(!h.coordinator.store.install_details(&txn).unwrap().hot);
}

impl Harness {
    /// A hot install from the start: drain, hold, then everything after.
    async fn hot_install(&self) -> Result<InstallOutcome, GuiError> {
        let coordinator = &self.coordinator;
        let zip = coordinator.rollback_zip(FROM);
        let prepared = coordinator
            .adapters
            .host
            .prepare(TO, Some(TO_SCHEMA), Some(FROM_SCHEMA), &zip, &mut |_| {})
            .await?;
        let mut txn = self.record(Phase::Draining, true, None);
        assert!(
            coordinator
                .drain_and_seal(&mut txn, true, &mut |_| {})
                .await?
                == Seal::Held
        );
        coordinator
            .hot_swap(&mut txn, prepared.update, &mut |_| {})
            .await
    }
}

#[tokio::test]
async fn a_hot_swap_replaces_the_bundle_under_a_hold_and_restarts_without_bootout() {
    let h = Harness::new();
    assert_eq!(h.hot_install().await.unwrap(), InstallOutcome::Relaunch);
    let trace = h.fake.trace();
    assert!(
        trace.ends_with(&["acquire", "seal_hold", "install", "seal_restart"]),
        "{trace:?}"
    );
    assert!(
        !trace
            .iter()
            .any(|op| ["bootout", "bootstrap", "disable", "enable"].contains(op))
    );
    {
        let f = h.fake.data();
        assert!(f.loaded && !f.disabled && !f.hold && !f.lease);
        assert_eq!(
            (f.bundle, f.daemon_version, f.pid),
            (Some(TO), TO, Some(PID + 1))
        );
    }
    assert_eq!(
        h.txn().map(|t| t.phase),
        Some(Phase::Relaunching.name().into())
    );
    // The relaunched app finishes: the respawned daemon answers as the new version.
    assert_eq!(
        h.app(TO).reconcile(&mut |_| {}).await.unwrap(),
        Some(InstallOutcome::Updated)
    );
    assert!(h.txn().is_none());
}

#[tokio::test]
async fn a_restart_seal_refused_as_not_idle_is_retried() {
    let h = Harness::new();
    let zip = h.coordinator.rollback_zip(FROM);
    let prepared = h
        .coordinator
        .adapters
        .host
        .prepare(TO, Some(TO_SCHEMA), Some(FROM_SCHEMA), &zip, &mut |_| {})
        .await
        .unwrap();
    let mut txn = h.record(Phase::Draining, true, None);
    h.coordinator
        .drain_and_seal(&mut txn, true, &mut |_| {})
        .await
        .unwrap();
    h.fake.data().seal_race = Some("not_idle");
    assert_eq!(
        h.coordinator
            .hot_swap(&mut txn, prepared.update, &mut |_| {})
            .await
            .unwrap(),
        InstallOutcome::Relaunch
    );
    let trace = h.fake.trace();
    assert_eq!(
        trace.iter().filter(|op| **op == "seal_restart").count(),
        2,
        "{trace:?}"
    );
}

#[tokio::test]
async fn a_refused_hot_swap_releases_the_hold_and_ends_unchanged() {
    let h = Harness::new();
    h.fake.data().swap = Swap::Unchanged;
    assert_eq!(h.hot_install().await.unwrap(), InstallOutcome::Unchanged);
    let trace = h.fake.trace();
    assert!(
        trace.ends_with(&["seal_hold", "install", "release"]),
        "{trace:?}"
    );
    assert!(
        !trace
            .iter()
            .any(|op| ["bootout", "bootstrap", "seal_restart"].contains(op))
    );
    let f = h.fake.data();
    assert!(!f.hold && !f.lease && f.loaded && f.pid == Some(PID));
    drop(f);
    assert!(h.txn().is_none());
}

#[tokio::test]
async fn a_hot_swap_that_loses_the_bundle_never_leaves_the_daemon_held() {
    let h = Harness::new();
    h.fake.data().swap = Swap::Missing;
    let error = h.hot_install().await.unwrap_err();
    assert!(error.reason().is_some());
    let f = h.fake.data();
    assert!(!f.hold && !f.lease, "the hold was released");
    assert!(f.loaded && !f.disabled && f.pid == Some(PID));
    drop(f);
    // The journal remains for the restore flow.
    assert!(h.txn().is_some());
}

#[tokio::test]
async fn install_takes_the_hot_path_only_when_daemon_and_host_both_allow_it() {
    for (feature, ready, hot) in [
        (true, true, true),
        (true, false, false),
        (false, true, false),
    ] {
        let h = Harness::new();
        {
            let mut f = h.fake.data();
            f.hot_feature = feature;
            f.hot_ready = ready;
        }
        assert_eq!(h.install().await, InstallOutcome::Relaunch);
        let trace = h.fake.trace();
        assert_eq!(trace.contains(&"seal_hold"), hot, "{trace:?}");
        assert_eq!(trace.contains(&"bootout"), !hot, "{trace:?}");
        assert_eq!(trace.contains(&"seal_restart"), hot, "{trace:?}");
        assert_eq!(trace.contains(&"seal"), !hot, "{trace:?}");
        // Either way the relaunched app finishes on the new daemon.
        assert_eq!(
            h.app(TO).reconcile(&mut |_| {}).await.unwrap(),
            Some(InstallOutcome::Updated)
        );
        assert!(h.txn().is_none());
    }
}

impl Harness {
    /// Record, at every fake sleep from now on, whether the lifecycle lock
    /// was free.
    fn probe_sleeps(&self) {
        *self.fake.sleep_probe.lock().unwrap() =
            Some((self.coordinator.lifecycle.clone(), Vec::new()));
    }

    fn sleeps(&self) -> Vec<bool> {
        self.fake
            .sleep_probe
            .lock()
            .unwrap()
            .as_ref()
            .map(|(_, free)| free.clone())
            .unwrap_or_default()
    }

    /// A loaded job whose daemon process waits on the volume-permission
    /// prompt for `seconds`, then serves `TO`.
    fn boot_behind_permission(&self, seconds: u64) {
        self.boot_as(Boot::Permission(seconds));
    }

    /// A loaded job whose daemon process, started now, boots as `boot` and
    /// then serves `TO`.
    fn boot_as(&self, boot: Boot) {
        let mut f = self.fake.data();
        f.bundle = Some(TO);
        f.daemon_version = TO;
        f.loaded = true;
        f.boot = boot;
        f.pid = Some(PID + 10);
        f.boot_at = Some(self.fake.seconds());
    }
}

/// Codex r3 #4 (mythos slice 12): the permission wait lets go of the
/// lifecycle lock whenever an open transaction owns the daemon, also for the
/// callers that do not journal the phase (recovery start, rollback start,
/// resume of a cancel, finish of the old daemon). The wait itself is not
/// limited.
#[tokio::test]
async fn a_permission_wait_lets_go_whenever_a_transaction_is_open_even_without_a_journal() {
    let h = Harness::new();
    let c = &h.coordinator;
    h.record(Phase::WaitingDaemon, false, Some(true));
    h.boot_behind_permission(400);
    let scope = c.hold().unwrap();
    h.probe_sleeps();
    let mut states = Vec::new();
    c.wait_ready(TO, None, None, false, None, &mut |s| states.push(s))
        .await
        .unwrap();
    let sleeps = h.sleeps();
    assert!(
        sleeps.len() >= 300,
        "longer than the start budget: {}",
        sleeps.len()
    );
    assert!(
        sleeps.iter().all(|free| *free),
        "the lock is free across every permission sleep"
    );
    assert!(
        c.lifecycle.try_lock().is_err(),
        "held again for the next step"
    );
    assert!(states.contains(&UpdateState::WaitingPermission));
    drop(scope);
}

/// Without an open transaction nothing may let go of the lock, so the
/// permission wait is not paused: the start budget bounds it.
#[tokio::test]
async fn a_permission_wait_without_an_open_transaction_is_bounded() {
    let h = Harness::new();
    let c = &h.coordinator;
    h.boot_behind_permission(900);
    let scope = c.hold().unwrap();
    h.probe_sleeps();
    let start = h.fake.seconds();
    let mut states = Vec::new();
    let error = c
        .wait_ready(TO, None, None, false, None, &mut |s| states.push(s))
        .await
        .unwrap_err();
    assert_eq!(error.detail["reason"], "waiting_permission");
    assert_eq!(h.fake.seconds() - start, START_BUDGET.as_secs());
    assert!(h.sleeps().iter().all(|free| !free), "never let go");
    assert!(states.contains(&UpdateState::WaitingPermission));
    assert!(matches!(
        states.last(),
        Some(UpdateState::DaemonFailed { reason }) if reason == "waiting_permission"
    ));
    drop(scope);
}

/// The app holds the lifecycle lock for a starting daemon for ten minutes at
/// most. After that it lets go across every sleep, as on the permission
/// prompt, but goes on: nothing else would close the update once the daemon
/// serves.
#[tokio::test]
async fn a_starting_wait_lets_go_of_the_lock_at_the_cap_and_goes_on() {
    let h = Harness::new();
    let c = &h.coordinator;
    h.record(Phase::WaitingDaemon, false, Some(true));
    h.boot_as(Boot::Starting(700));
    let scope = c.hold().unwrap();
    h.probe_sleeps();
    let start = h.fake.seconds();
    let mut states = Vec::new();
    c.wait_ready(TO, None, None, false, None, &mut |s| states.push(s))
        .await
        .unwrap();
    assert_eq!(h.fake.seconds() - start, 700);
    let sleeps = h.sleeps();
    let held = sleeps.iter().take_while(|free| !**free).count();
    assert_eq!(held as u64, STARTING_CAP.as_secs());
    assert!(sleeps[held..].iter().all(|free| *free));
    assert!(
        c.lifecycle.try_lock().is_err(),
        "held again for the next step"
    );
    // Said once, not every second.
    assert_eq!(
        states[1..],
        [UpdateState::WaitingStartup {
            stage: Some("Migrating store schema".into())
        }]
    );
    drop(scope);
}

/// Without an open transaction nothing may let go of the lock, so the cap
/// ends the wait. The daemon goes on: that is not a failure.
#[tokio::test]
async fn a_starting_wait_without_an_open_transaction_ends_at_the_cap() {
    let h = Harness::new();
    let c = &h.coordinator;
    h.boot_as(Boot::Starting(900));
    let scope = c.hold().unwrap();
    h.probe_sleeps();
    let start = h.fake.seconds();
    let mut states = Vec::new();
    let error = c
        .wait_ready(TO, None, None, false, None, &mut |s| states.push(s))
        .await
        .unwrap_err();
    assert_eq!(error.reason(), Some("still_starting"));
    assert_eq!(h.fake.seconds() - start, STARTING_CAP.as_secs());
    assert!(h.sleeps().iter().all(|free| !free), "never let go");
    assert_eq!(
        states.last(),
        Some(&UpdateState::StartupPending {
            stage: Some("Migrating store schema".into())
        })
    );
    drop(scope);
}

/// Recovery start and rollback take the lock through `hold()`, so their
/// waits can let go of it; and while either runs, another flow is refused.
#[tokio::test]
async fn recovery_start_and_rollback_take_the_lifecycle_lock_through_hold() {
    let h = Harness::new();
    let c = &h.coordinator;
    h.record(Phase::WaitingDaemon, false, Some(true));
    let scope = c.hold().unwrap();
    let (config, root) = (h.fake.bundle.clone(), h.fake.bundle.clone());
    for error in [
        c.start_recovery(at_click(c).await, &config, &root, &mut |_| {})
            .await
            .unwrap_err(),
        c.rollback_to_previous(&config, &root, &mut |_| {})
            .await
            .unwrap_err(),
    ] {
        assert_eq!(error.reason(), lifecycle_busy().reason());
    }
    drop(scope);
    let source = include_str!("../install.rs");
    let code = source.split("\n#[cfg(test)]\nmod tests").next().unwrap();
    let direct: Vec<&str> = code
        .lines()
        .filter(|l| l.contains("lifecycle.try_lock") || l.contains("lifecycle.lock"))
        .collect();
    assert!(
        direct.is_empty(),
        "take the lock only through hold(): {direct:#?}"
    );
}

/// The rollback of the 4160 test, up to its verified handoff: the previous
/// daemon serves and the attempt is `Relaunching`.
async fn rollback_to_handoff(h: &Harness) -> Txn {
    let (txn, _, _) = persist_draining_rollback(h);
    h.edit_rollback(&txn, |attempt| {
        attempt.phase = RollbackPhase::Bootout;
        attempt.was_enabled = true;
        attempt.owns_fence = true;
        attempt.bootout_admitted = true;
        attempt.admit(RollbackAction::Bootout);
    });
    {
        let mut state = h.fake.data();
        state.pid = None;
        state.disabled = true;
        state.loaded = false;
    }
    // An outgoing App that could not close the handoff (Codex l3r1 #4).
    HOLD_HANDOFF.with(|hold| hold.set(true));
    let outcome = h.app(TO).reconcile(&mut |_| {}).await;
    HOLD_HANDOFF.with(|hold| hold.set(false));
    assert_eq!(outcome.unwrap(), Some(InstallOutcome::Restored));
    assert_eq!(h.rollback(&txn).phase, RollbackPhase::Relaunching);
    txn
}

/// Codex l2r3 #3 (rollback handoff): after the rollback verified the
/// previous daemon and recorded `Relaunching`, a frozen CLI unloads it
/// before the previous app opens. That app's wait knows the job was
/// verified running: two unloaded reads are a stop, never healed. The
/// rollback closes with the stop recorded for the supervisor; Start
/// restarts it.
#[tokio::test]
async fn a_frozen_stop_during_the_rollback_handoff_is_not_restarted() {
    let h = Harness::new();
    let txn = rollback_to_handoff(&h).await;
    let before = bootstraps(&h);
    {
        let mut state = h.fake.data();
        state.loaded = false;
        state.pid = None;
        state.boot_at = None;
    }
    let config = h._dir.path().join("cfg");
    fs::create_dir_all(&config).unwrap();
    h.fake.data().config_dir = Some(config.clone());
    let outcome = h.app(FROM).reconcile(&mut |_| {}).await;
    assert_eq!(bootstraps(&h), before, "{:?}", h.fake.trace());
    assert_eq!(outcome.unwrap(), Some(InstallOutcome::Restored));
    assert!(h.txn().is_none());
    let _ = txn;
    assert!(crate::update::reregister_journal::external_unload(
        &h.coordinator.store,
        &config
    ));
}

/// The rollback up to the previous bundle's installation, with a frozen
/// CLI booting out the rollback's own bootstrap of the previous daemon
/// before the wait's first read.
fn rollback_with_frozen_stop_at_start(h: &Harness, cdhash: &'static str) -> Txn {
    let (txn, _, _) = persist_draining_rollback(h);
    h.edit_rollback(&txn, |attempt| {
        attempt.phase = RollbackPhase::Bootout;
        attempt.was_enabled = true;
        attempt.owns_fence = true;
        attempt.bootout_admitted = true;
        attempt.admit(RollbackAction::Bootout);
    });
    let mut state = h.fake.data();
    state.pid = None;
    state.disabled = true;
    state.loaded = false;
    state.frozen_bootout_after_bootstrap = true;
    state.bundled_cdhash = Some(cdhash);
    txn
}

/// The update journal and registration stamp a restored app finds.
fn handoff_on_disk(h: &Harness) -> (Value, Option<String>) {
    let update_json = h.coordinator.paths.app_support.join("update.json");
    let document: Value = fs::read(&update_json)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_else(|| json!({}));
    let stamp = fs::read_to_string(update_json.with_file_name("daemon-registration.json")).ok();
    (document, stamp)
}

/// Codex l2r3 #3 (rollback live wait): the rollback's own bootstrap of the
/// previous daemon lands and a frozen CLI boots it out before the wait's
/// first read. The admission is the evidence: no heal. A stop-aware
/// restored app (held handoff) waits for Roll Back.
#[tokio::test]
async fn a_frozen_stop_right_after_the_rollback_bootstrap_is_not_healed() {
    let h = Harness::new();
    rollback_with_frozen_stop_at_start(&h, "1A554A3D");
    HOLD_HANDOFF.with(|hold| hold.set(true));
    let error = h.app(TO).reconcile(&mut |_| {}).await.unwrap_err();
    assert_eq!(error.reason(), Some("cli_stopped"), "{error:?}");
    assert_eq!(bootstraps(&h), 1, "{:?}", h.fake.trace());
    assert!(h.txn().is_some());
    // The relaunched app leaves it stopped too.
    let error = h.app(TO).reconcile(&mut |_| {}).await.unwrap_err();
    HOLD_HANDOFF.with(|hold| hold.set(false));
    assert_eq!(error.reason(), Some("cli_stopped"), "{error:?}");
    assert_eq!(bootstraps(&h), 1, "{:?}", h.fake.trace());
}

/// Codex l3r2 #2a: the same stop before readiness, with a shipped release
/// to restore. The user quits the outgoing app and opens the restored one:
/// the journal and stamp it finds make no shipped release launch again.
#[tokio::test]
async fn a_frozen_stop_before_rollback_readiness_is_kept_by_shipped_apps() {
    const CDHASH: &str = "1A554A3D";
    let h = Harness::new();
    rollback_with_frozen_stop_at_start(&h, CDHASH);
    let config = h._dir.path().join("cfg");
    fs::create_dir_all(&config).unwrap();
    h.fake.data().config_dir = Some(config.clone());
    let outgoing = h.app(TO);
    assert!(outgoing.rollback_relaunch_pending().unwrap());
    assert_eq!(
        outgoing.reconcile(&mut |_| {}).await.unwrap(),
        Some(InstallOutcome::Restored)
    );
    assert_eq!(bootstraps(&h), 1, "{:?}", h.fake.trace());
    assert!(!h.fake.data().loaded);
    let (document, stamp) = handoff_on_disk(&h);
    let lower = CDHASH.to_ascii_lowercase();
    assert_eq!(
        shipped_v036_startup(&document, stamp.as_deref(), FROM, Some(&lower)),
        ShippedStartup::LeavesStopped("v0.3.6 registration.rs:70-83 stamp matches"),
        "{document:#} {stamp:?}"
    );
    assert_eq!(
        shipped_v035_startup(&document),
        ShippedStartup::LeavesStopped("v0.3.5 update/mod.rs:730-735"),
        "{document:#}"
    );
    // The stop is kept for this version's supervisor too.
    assert!(crate::update::reregister_journal::external_unload(
        &h.coordinator.store,
        &config
    ));
}

/// Codex l3r3 #3: the rollback's bootstrap of the previous daemon lands
/// but never serves; on the readiness wait's final poll the job read sees
/// it and a frozen CLI boots it out inside the status RPC, so the deadline
/// comes with no absent read. The wait confirms the registration (two
/// absent reads) and the outgoing app closes the handoff with the stop
/// kept: no shipped release launches it again.
#[tokio::test]
async fn a_frozen_stop_inside_the_final_rollback_readiness_rpc_is_kept_by_shipped_apps() {
    const CDHASH: &str = "1A554A3D";
    let h = Harness::new();
    rollback_with_frozen_stop_at_start(&h, CDHASH);
    let config = h._dir.path().join("cfg");
    fs::create_dir_all(&config).unwrap();
    {
        let mut state = h.fake.data();
        state.frozen_bootout_after_bootstrap = false;
        state.boot = Boot::Never;
        state.frozen_bootout_in_status_after = Some(START_BUDGET.as_secs());
        state.config_dir = Some(config.clone());
    }
    let outgoing = h.app(TO);
    assert!(outgoing.rollback_relaunch_pending().unwrap());
    let outcome = outgoing.reconcile(&mut |_| {}).await;
    assert!(
        h.fake.trace().contains(&"frozen_bootout"),
        "{:?}",
        h.fake.trace()
    );
    assert_eq!(
        outcome.unwrap(),
        Some(InstallOutcome::Restored),
        "{:?}",
        h.fake.trace()
    );
    assert_eq!(bootstraps(&h), 1, "{:?}", h.fake.trace());
    assert!(!h.fake.data().loaded);
    let (document, stamp) = handoff_on_disk(&h);
    let lower = CDHASH.to_ascii_lowercase();
    assert_eq!(
        shipped_v036_startup(&document, stamp.as_deref(), FROM, Some(&lower)),
        ShippedStartup::LeavesStopped("v0.3.6 registration.rs:70-83 stamp matches"),
        "{document:#} {stamp:?}"
    );
    assert_eq!(
        shipped_v035_startup(&document),
        ShippedStartup::LeavesStopped("v0.3.5 update/mod.rs:730-735"),
        "{document:#}"
    );
    assert!(crate::update::reregister_journal::external_unload(
        &h.coordinator.store,
        &config
    ));
}

/// Codex l3r2 #2b: the outgoing app cannot write the registration stamp
/// (a directory at its path; `update.json` stays writable), both at the
/// verified handoff and after a stop before readiness. v0.3.4/v0.3.5 never
/// read the stamp: their transaction closes and the app relaunches them. A
/// v0.3.6 restore fails before any relaunch (startup: update/mod.rs needs
/// `Ok(Restored)`; Roll Back: update_cmds.rs returns the error first) with
/// the attempt kept, and Roll Back after the fix closes it with the stamp.
#[tokio::test]
async fn a_handoff_stamp_that_cannot_be_written_is_never_relaunched_into() {
    const CDHASH: &str = "1A554A3D";
    let lower = CDHASH.to_ascii_lowercase();
    for before_readiness in [false, true] {
        for reader in [false, true] {
            let case = format!("before_readiness={before_readiness} reader={reader}");
            let h = Harness::new();
            let txn = rollback_with_frozen_stop_at_start(&h, CDHASH);
            h.fake.data().frozen_bootout_after_bootstrap = before_readiness;
            let stamp_path = h
                .coordinator
                .paths
                .app_support
                .join("daemon-registration.json");
            fs::create_dir_all(&stamp_path).unwrap();
            FROM_READS_STAMP.with(|forced| forced.set(Some(reader)));
            let outgoing = h.app(TO);
            let pending = outgoing.rollback_relaunch_pending().unwrap();
            let result = outgoing.reconcile(&mut |_| {}).await;
            FROM_READS_STAMP.with(|forced| forced.set(None));
            let relaunch = pending && matches!(result, Ok(Some(InstallOutcome::Restored)));
            assert_eq!(bootstraps(&h), 1, "{case} {:?}", h.fake.trace());
            if before_readiness {
                assert!(!h.fake.data().loaded, "{case}");
            }
            let (document, stamp) = handoff_on_disk(&h);
            assert!(stamp.is_none() && stamp_path.is_dir(), "{case}");
            if !reader {
                assert_eq!(result.unwrap(), Some(InstallOutcome::Restored), "{case}");
                assert!(relaunch, "{case}");
                assert_eq!(
                    shipped_v035_startup(&document),
                    ShippedStartup::LeavesStopped("v0.3.5 update/mod.rs:730-735"),
                    "{case} {document:#}"
                );
                continue;
            }
            let error = result.unwrap_err();
            assert_eq!(
                error.reason(),
                Some("update_handoff_unrecorded"),
                "{case} {error:?}"
            );
            assert!(!relaunch, "{case}");
            let phase = if before_readiness {
                RollbackPhase::StartingPrevious
            } else {
                RollbackPhase::Relaunching
            };
            assert_eq!(h.rollback(&txn).phase, phase, "{case}");
            // Only a hand-opened v0.3.6, with the daemon stopped by a
            // frozen CLI, still finds the open attempt (DEFERRED).
            {
                let mut state = h.fake.data();
                state.loaded = false;
                state.pid = None;
                state.boot_at = None;
            }
            assert!(matches!(
                shipped_v036_startup(&document, None, FROM, Some(&lower)),
                ShippedStartup::Bootstraps(_)
            ));
            // The user fixes the path. The app's next automatic recovery
            // (reconcile) finishes the handoff; the Roll Back button's
            // explicit path is not exercised here.
            fs::remove_dir(&stamp_path).unwrap();
            FROM_READS_STAMP.with(|forced| forced.set(Some(true)));
            let again = h.app(TO).reconcile(&mut |_| {}).await;
            FROM_READS_STAMP.with(|forced| forced.set(None));
            assert_eq!(again.unwrap(), Some(InstallOutcome::Restored), "{case}");
            assert_eq!(bootstraps(&h), 1, "{case} {:?}", h.fake.trace());
            let (document, stamp) = handoff_on_disk(&h);
            assert_eq!(
                shipped_v036_startup(&document, stamp.as_deref(), FROM, Some(&lower)),
                ShippedStartup::LeavesStopped("v0.3.6 registration.rs:70-83 stamp matches"),
                "{case} {document:#} {stamp:?}"
            );
        }
    }
}

/// Codex l2r3 #3 (finish_old): the old app restores its own unloaded job
/// (`Restored`), and a frozen CLI boots the new registration out before the
/// wait reads launchd. The dispatch is journaled and the wait knows its own
/// bootstrap loaded the job: no heal. The txn closes with the stop
/// recorded for the supervisor; a relaunch starts nothing.
#[tokio::test]
async fn a_frozen_stop_after_finish_olds_bootstrap_is_not_healed() {
    let h = Harness::new();
    h.record(Phase::Restored, true, Some(true));
    let config = h._dir.path().join("cfg");
    fs::create_dir_all(&config).unwrap();
    {
        let mut f = h.fake.data();
        f.pid = None;
        f.disabled = true;
        f.loaded = false;
        f.config_dir = Some(config.clone());
        f.frozen_bootout_after_bootstrap = true;
    }
    assert_eq!(h.reconcile().await, InstallOutcome::Restored);
    assert_eq!(bootstraps(&h), 1, "{:?}", h.fake.trace());
    assert!(h.txn().is_none());
    assert!(crate::update::reregister_journal::external_unload(
        &h.coordinator.store,
        &config
    ));
}

/// What a shipped app does at startup with the journal and stamp left on
/// disk, while the job is unloaded (a frozen CLI's bootout), no daemon
/// answers, the plist exists and the label is enabled. Encoded from the
/// tagged sources, not from today's coordinator (Codex l3r1 #4).
#[derive(Debug, PartialEq, Eq)]
enum ShippedStartup {
    /// It bootstraps the stopped job.
    Bootstraps(&'static str),
    /// It leaves the job unloaded.
    LeavesStopped(&'static str),
    /// It waits out its start budget and leaves the transaction open.
    TimesOutTxnOpen(&'static str),
}

/// v0.3.6's `RegistrationStamp` (v0.3.6 update/registration.rs:21-26):
/// no `deny_unknown_fields`, so a `format` field is ignored.
#[derive(serde::Deserialize)]
struct V036Stamp {
    version: String,
    #[serde(default)]
    cdhash: Option<String>,
}

/// Shipped v0.3.6 (b096ba2).
/// - No `txn` (update/mod.rs:751-752 `matches!(pending, Ok(None))`):
///   `registration::recover_sync` (registration.rs:189-222). With the
///   daemon down, the plist present, the label enabled and no PID it
///   starts unless `read_stamp` (registration.rs:45-48, `from_str`)
///   `matches` the bundle (registration.rs:36-38: version and cdhash
///   equal, two `None`s included) — should_start (registration.rs:70-83).
/// - A `txn` with `rollback` (install.rs:1764): `resume_rollback`;
///   `StartingPrevious` bootstraps an absent job (install.rs:1638-1650 via
///   `rollback_start_job`, `None => Bootstrap`, install.rs:1728), `Relaunching` in the
///   previous app waits (install.rs:1662) and bootstraps after two absent
///   reads (install.rs:3636-3650).
fn shipped_v036_startup(
    document: &Value,
    stamp: Option<&str>,
    bundle_version: &str,
    bundle_cdhash: Option<&str>,
) -> ShippedStartup {
    let Some(txn) = document.get("txn") else {
        let matches = stamp
            .and_then(|text| serde_json::from_str::<V036Stamp>(text).ok())
            .is_some_and(|stamp| {
                stamp.version == bundle_version
                    && stamp.cdhash.as_deref() == bundle_cdhash.map(str::to_owned).as_deref()
            });
        return if matches {
            ShippedStartup::LeavesStopped("v0.3.6 registration.rs:70-83 stamp matches")
        } else {
            ShippedStartup::Bootstraps("v0.3.6 registration.rs:219 reregister_down_daemon")
        };
    };
    match txn.get("rollback").map(|attempt| attempt["phase"].clone()) {
        Some(phase) if phase == "relaunching" => {
            ShippedStartup::Bootstraps("v0.3.6 install.rs:3650 after two absent reads")
        }
        Some(phase) if phase == "starting_previous" => {
            ShippedStartup::Bootstraps("v0.3.6 install.rs:1728 rollback_start_job")
        }
        other => panic!("not encoded: rollback phase {other:?}"),
    }
}

/// Shipped v0.3.5 (and v0.3.4, whose install.rs has the same lines).
/// - No `txn`: update/mod.rs:730-735 returns before reconciliation; v0.3.5
///   has no registration recovery (no update/registration.rs).
/// - `StartingPrevious`: `rollback_start_job` bootstraps an absent job
///   (install.rs:1709; also with this attempt's own admitted Bootstrap).
/// - `Relaunching` in the previous app: `wait_ready` (install.rs:1643)
///   never heals an unloaded job and fails at the budget
///   (install.rs:3606), leaving the transaction.
fn shipped_v035_startup(document: &Value) -> ShippedStartup {
    let Some(txn) = document.get("txn") else {
        return ShippedStartup::LeavesStopped("v0.3.5 update/mod.rs:730-735");
    };
    match txn.get("rollback").map(|attempt| attempt["phase"].clone()) {
        Some(phase) if phase == "relaunching" => {
            ShippedStartup::TimesOutTxnOpen("v0.3.5 install.rs:3606")
        }
        Some(phase) if phase == "starting_previous" => {
            ShippedStartup::Bootstraps("v0.3.5 install.rs:1709 rollback_start_job")
        }
        other => panic!("not encoded: rollback phase {other:?}"),
    }
}

/// Codex l3r1 #4: the rollback verified the previous daemon; a frozen CLI
/// then unloads it before the restored (shipped) app opens. The outgoing
/// app closes the verified handoff itself, with the previous bundle's
/// registration stamp in the format the shipped app reads, so neither the
/// shipped 0.3.6 nor 0.3.5 app restarts the stopped daemon.
#[tokio::test]
async fn a_frozen_stop_before_the_shipped_app_opens_is_not_restarted() {
    const CDHASH: &str = "1A554A3D";
    let h = Harness::new();
    let (txn, _, _) = persist_draining_rollback(&h);
    h.edit_rollback(&txn, |attempt| {
        attempt.phase = RollbackPhase::Bootout;
        attempt.was_enabled = true;
        attempt.owns_fence = true;
        attempt.bootout_admitted = true;
        attempt.admit(RollbackAction::Bootout);
    });
    {
        let mut state = h.fake.data();
        state.pid = None;
        state.disabled = true;
        state.loaded = false;
        state.bundled_cdhash = Some(CDHASH);
    }
    let outgoing = h.app(TO);
    assert!(outgoing.rollback_relaunch_pending().unwrap());
    assert_eq!(
        outgoing.reconcile(&mut |_| {}).await.unwrap(),
        Some(InstallOutcome::Restored)
    );
    // The frozen CLI's bootout, after the outgoing app is done.
    {
        let mut state = h.fake.data();
        state.loaded = false;
        state.pid = None;
        state.boot_at = None;
    }
    let update_json = h.coordinator.paths.app_support.join("update.json");
    let document: Value = fs::read(&update_json)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_else(|| json!({}));
    let stamp = fs::read_to_string(update_json.with_file_name("daemon-registration.json")).ok();
    // The shipped app computes the bundle's hash itself (lowercase,
    // v0.3.6 registration.rs:29-34).
    let lower = CDHASH.to_ascii_lowercase();
    assert_eq!(
        shipped_v036_startup(&document, stamp.as_deref(), FROM, Some(&lower)),
        ShippedStartup::LeavesStopped("v0.3.6 registration.rs:70-83 stamp matches"),
        "{document:#} {stamp:?}"
    );
    assert_eq!(
        shipped_v035_startup(&document),
        ShippedStartup::LeavesStopped("v0.3.5 update/mod.rs:730-735"),
    );
    // The stamp is never evidence for this version's reader.
    assert!(
        stamp
            .as_deref()
            .and_then(|text| serde_json::from_str::<Value>(text).ok())
            .is_some_and(
                |value| value["format"] != json!(crate::update::registration::STAMP_FORMAT)
            )
    );
}

/// Codex l3r1 #4: every shipped release closes the handoff on the outgoing
/// side; the first stop-aware release and later keep `Relaunching`.
#[test]
fn shipped_releases_get_the_handoff_closed_by_the_outgoing_app() {
    for shipped in ["0.3.4", "0.3.5", "0.3.6", FROM] {
        assert_eq!(
            release_cmp(shipped, STOP_AWARE_HANDOFF),
            Some(Ordering::Less)
        );
    }
    assert_eq!(
        release_cmp(STOP_AWARE_HANDOFF, "0.3.7"),
        Some(Ordering::Equal)
    );
}

// Stale transaction after an outside swap (2026-12-09 incident on
// dsgnmac2): `brew upgrade --cask` quit the old app mid-drain and replaced
// the bundle; the daemon kept serving the old build.

/// The bundle (and its daemon) is `version`; the running daemon is still
/// the old build.
fn swap_outside(h: &Harness, version: &'static str) {
    let mut state = h.fake.data();
    state.bundle = Some(version);
    state.daemon_version = version;
    state.answering_version = Some(FROM);
}

fn no_daemon_side_effects(h: &Harness) {
    // Any traced call (acquire, renew, soft_off, seal_*, launchctl writes…)
    // would be a side effect; reads are filtered out of the trace.
    let trace = h.fake.trace();
    assert!(trace.is_empty(), "unexpected daemon calls: {trace:?}");
}

async fn reconcile_as(h: &Harness, version: &str) -> Result<InstallOutcome, GuiError> {
    h.app(version)
        .reconcile(&mut |_| {})
        .await
        .map(|outcome| outcome.unwrap())
}

#[tokio::test]
async fn a_draining_txn_after_an_outside_swap_to_the_target_is_cleared() {
    let h = Harness::new();
    let txn = h.record(Phase::Draining, true, None);
    fs::create_dir_all(txn.rollback_zip.parent().unwrap()).unwrap();
    fs::write(&txn.rollback_zip, b"zip").unwrap();
    swap_outside(&h, TO);
    let mut states = Vec::new();
    let outcome = h
        .app(TO)
        .reconcile(&mut |s| states.push(s))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        outcome,
        InstallOutcome::ExternallyUpdated {
            from: FROM.into(),
            to: TO.into()
        }
    );
    assert!(h.txn().is_none());
    assert!(h.fake.trace().is_empty(), "{:?}", h.fake.trace());
    assert_eq!(states.last(), Some(&UpdateState::Idle));
    assert!(txn.rollback_zip.exists());
    let state = h.fake.data();
    assert!(state.loaded && !state.disabled && state.pid == Some(PID));
    drop(state);
    h.app(TO).require_idle().unwrap();
}

#[tokio::test]
async fn a_draining_txn_after_an_outside_swap_past_the_target_is_cleared() {
    let h = Harness::new();
    h.record(Phase::Draining, true, None);
    swap_outside(&h, "0.3.2");
    assert_eq!(
        reconcile_as(&h, "0.3.2").await.unwrap(),
        InstallOutcome::ExternallyUpdated {
            from: FROM.into(),
            to: "0.3.2".into()
        }
    );
    assert!(h.txn().is_none());
    assert!(h.fake.trace().is_empty());
}

#[tokio::test]
async fn an_outside_swap_waits_out_an_unsealed_lease_without_releasing_it() {
    let h = Harness::new();
    h.record(Phase::Draining, true, None);
    swap_outside(&h, TO);
    {
        let mut state = h.fake.data();
        state.lease = true;
        state.lease_expires = Some(90);
    }
    assert!(matches!(
        reconcile_as(&h, TO).await.unwrap(),
        InstallOutcome::ExternallyUpdated { .. }
    ));
    assert!(h.txn().is_none());
    assert!(h.fake.seconds() >= 90);
    no_daemon_side_effects(&h);
}

#[tokio::test]
async fn an_outside_swap_gives_up_on_a_lease_that_never_lapses() {
    let h = Harness::new();
    h.record(Phase::Draining, true, None);
    swap_outside(&h, TO);
    h.fake.data().lease = true;
    let error = reconcile_as(&h, TO).await.unwrap_err();
    assert_eq!(error.reason(), Some("update_app_version"));
    assert!(h.txn().is_some());
    assert!(h.fake.seconds() >= u64::from(LEASE_TTL_S));
    no_daemon_side_effects(&h);
}

#[tokio::test]
async fn an_outside_swap_keeps_the_txn_when_a_waited_lease_turns_sealed() {
    for phase in [Phase::Draining, Phase::Stopping, Phase::CancelAfterStop] {
        let h = Harness::new();
        h.record(phase, true, None);
        swap_outside(&h, TO);
        {
            // Unsealed for the first 30 s, then a sealed stop; the daemon
            // exits at 60 s.
            let mut state = h.fake.data();
            state.lease = true;
            state.seal_at = Some(0);
            state.stop = Stop::Clean(60);
            state.drain_status_override = Some(Some(json!({
                "sealed": false, "lease_id": "lease", "then": null,
                "expires_at": "2030-01-01T00:00:00Z"
            })));
            state.drain_status_override_until = Some(30);
        }
        let result = reconcile_as(&h, TO).await;
        assert!(
            !matches!(result, Ok(InstallOutcome::ExternallyUpdated { .. })),
            "{phase:?}: {result:?}"
        );
        // The old app's own path takes over from here; a stopped daemon in
        // cancel_after_stop is started again by the ordinary cancel recovery.
        if phase == Phase::CancelAfterStop {
            let trace = h.fake.trace();
            for op in ["seal", "release", "disable", "bootout"] {
                assert!(!trace.contains(&op), "{phase:?}: {op} in {trace:?}");
            }
        } else {
            // Handed off to resume_old, which needs the previous app.
            assert_eq!(
                result.unwrap_err().reason(),
                Some("update_app_version"),
                "{phase:?}"
            );
            assert!(h.txn().is_some(), "{phase:?}");
            no_daemon_side_effects(&h);
        }
        assert!(h.fake.seconds() >= 30, "{phase:?}");
        if phase == Phase::Draining {
            // The first sealed sample ends the wait.
            assert!(h.fake.seconds() < 60, "{phase:?}");
        }
    }
}

#[tokio::test]
async fn a_draining_outside_swap_accepts_a_daemon_already_on_the_new_build() {
    let h = Harness::new();
    h.record(Phase::Draining, true, None);
    swap_outside(&h, TO);
    {
        let mut state = h.fake.data();
        state.answering_version = None;
        state.pid = Some(PID + 1);
    }
    assert!(matches!(
        reconcile_as(&h, TO).await.unwrap(),
        InstallOutcome::ExternallyUpdated { .. }
    ));
    assert!(h.txn().is_none());
    no_daemon_side_effects(&h);
}

#[tokio::test]
async fn stopping_phases_after_an_outside_swap_clear_with_the_old_daemon_serving() {
    for phase in [Phase::Stopping, Phase::CancelAfterStop] {
        let h = Harness::new();
        h.record(phase, true, None);
        swap_outside(&h, TO);
        assert!(
            matches!(
                reconcile_as(&h, TO).await.unwrap(),
                InstallOutcome::ExternallyUpdated { .. }
            ),
            "{phase:?}"
        );
        assert!(h.txn().is_none());
        no_daemon_side_effects(&h);
    }
}

#[tokio::test]
async fn a_fencing_txn_after_an_outside_swap_restores_the_label_first() {
    let h = Harness::new();
    h.record(Phase::Fencing, true, Some(true));
    swap_outside(&h, TO);
    h.fake.data().disabled = true;
    assert!(matches!(
        reconcile_as(&h, TO).await.unwrap(),
        InstallOutcome::ExternallyUpdated { .. }
    ));
    assert!(h.txn().is_none());
    assert_eq!(h.fake.trace(), ["enable"]);
    assert!(!h.fake.data().disabled);
}

#[tokio::test]
async fn an_outside_swap_is_not_assumed_when_the_daemon_side_is_not_clear() {
    // (label, setup, phase): each keeps the transaction and touches nothing.
    type Case = (&'static str, fn(&mut FakeState), Phase);
    let cases: [Case; 7] = [
        (
            "sealed hold",
            |s| {
                s.lease = true;
                s.hold = true;
            },
            Phase::Draining,
        ),
        (
            "daemon down",
            |s| {
                s.pid = None;
            },
            Phase::Draining,
        ),
        (
            "reply from a pid launchd does not run",
            |s| s.answering_pid = Some(999),
            Phase::Draining,
        ),
        ("label disabled", |s| s.disabled = true, Phase::Draining),
        (
            "fencing, label disabled but not by this txn",
            |s| s.disabled = true,
            Phase::Fencing,
        ),
        (
            "stopping, new build respawned",
            |s| {
                s.answering_version = None;
                s.pid = Some(PID + 1);
            },
            Phase::Stopping,
        ),
        ("no daemon.drain", |s| s.feature = false, Phase::Draining),
    ];
    for (label, setup, phase) in cases {
        let h = Harness::new();
        h.record(phase, true, None);
        swap_outside(&h, TO);
        setup(&mut h.fake.data());
        let result = reconcile_as(&h, TO).await;
        assert!(
            !matches!(result, Ok(InstallOutcome::ExternallyUpdated { .. })),
            "{label}: {result:?}"
        );
        assert!(h.txn().is_some(), "{label}");
        let trace = h.fake.trace();
        for op in ["seal", "release", "disable", "bootout", "kickstart"] {
            assert!(!trace.contains(&op), "{label}: {op} in {trace:?}");
        }
    }
}

#[tokio::test]
async fn an_outside_swap_needs_the_bundle_to_match_the_running_app() {
    // The running app is newer than the bundle it was launched from.
    let h = Harness::new();
    h.record(Phase::Draining, true, None);
    swap_outside(&h, TO);
    let error = reconcile_as(&h, "0.3.2").await.unwrap_err();
    assert_eq!(error.reason(), Some("update_app_version"));
    assert!(h.txn().is_some());

    // The bundle's daemon reports another version.
    let h = Harness::new();
    h.record(Phase::Draining, true, None);
    swap_outside(&h, TO);
    h.fake.data().daemon_version = FROM;
    assert!(reconcile_as(&h, TO).await.is_err());
    assert!(h.txn().is_some());

    // codesign could not inspect the bundle.
    let h = Harness::new();
    h.record(Phase::Draining, true, None);
    swap_outside(&h, TO);
    h.fake.data().bundle_probe_error = Some("codesign");
    assert!(reconcile_as(&h, TO).await.is_err());
    assert!(h.txn().is_some());
}

#[tokio::test]
async fn an_outside_swap_waits_for_a_journaled_move_or_reregister() {
    for key in ["move", crate::update::reregister_journal::KEY] {
        let h = Harness::new();
        h.record(Phase::Draining, true, None);
        swap_outside(&h, TO);
        h.coordinator
            .store
            .edit_document(|document| {
                document.insert(key.into(), json!({"phase": "drain"}));
                Ok(())
            })
            .unwrap();
        let result = reconcile_as(&h, TO).await;
        assert!(
            !matches!(result, Ok(InstallOutcome::ExternallyUpdated { .. })),
            "{key}"
        );
        assert!(h.txn().is_some(), "{key}");
    }
}

#[tokio::test]
async fn an_unswapped_draining_txn_still_resumes_the_old_daemon() {
    let h = Harness::new();
    h.record(Phase::Draining, true, None);
    assert_eq!(
        h.reconcile().await,
        InstallOutcome::Interrupted { from: FROM.into() }
    );
    assert!(h.txn().is_none());
}

#[tokio::test]
async fn later_phases_are_left_to_their_own_recovery_after_an_outside_swap() {
    for phase in [Phase::Disabling, Phase::Bootout, Phase::Installing] {
        let h = Harness::new();
        h.record(phase, true, Some(true));
        swap_outside(&h, "0.3.2");
        let result = reconcile_as(&h, "0.3.2").await;
        assert!(
            !matches!(result, Ok(InstallOutcome::ExternallyUpdated { .. })),
            "{phase:?}: {result:?}"
        );
    }
}

#[tokio::test]
async fn discard_clears_a_stale_txn_when_nothing_is_in_flight() {
    let h = Harness::new();
    let txn = h.record(Phase::Draining, true, None);
    fs::create_dir_all(txn.rollback_zip.parent().unwrap()).unwrap();
    fs::write(&txn.rollback_zip, b"zip").unwrap();
    swap_outside(&h, TO);
    let app = h.app(TO);
    let offer = app.discard_offer(&txn).await.unwrap();
    assert_eq!(offer, json!({"from": FROM, "to": TO, "running": TO}));
    app.discard_stale().await.unwrap();
    assert!(h.txn().is_none());
    assert!(txn.rollback_zip.exists());
    assert!(h.fake.trace().is_empty(), "{:?}", h.fake.trace());
    // Nothing left: a second discard is a no-op.
    app.discard_stale().await.unwrap();
}

#[tokio::test]
async fn discard_accepts_a_daemon_already_on_the_new_build() {
    let h = Harness::new();
    h.record(Phase::Draining, true, None);
    swap_outside(&h, TO);
    {
        let mut state = h.fake.data();
        state.answering_version = None;
        state.pid = Some(PID + 1);
    }
    h.app(TO).discard_stale().await.unwrap();
    assert!(h.txn().is_none());
}

#[tokio::test]
async fn discard_refuses_while_anything_is_in_flight() {
    type Setup = fn(&Harness);
    let cases: [(&str, Phase, &str, Setup); 9] = [
        ("daemon_down", Phase::Draining, TO, |h| {
            h.fake.data().pid = None
        }),
        ("draining", Phase::Draining, TO, |h| {
            h.fake.data().lease = true
        }),
        ("draining", Phase::Draining, TO, |h| {
            let mut state = h.fake.data();
            state.lease = true;
            state.hold = true;
        }),
        ("label_disabled", Phase::Draining, TO, |h| {
            h.fake.data().disabled = true
        }),
        ("job_unloaded", Phase::Draining, TO, |h| {
            let mut state = h.fake.data();
            state.loaded = false;
            state.pid = None;
        }),
        ("phase", Phase::Disabling, TO, |_| {}),
        ("phase", Phase::Bootout, TO, |_| {}),
        ("not_stale", Phase::WaitingDaemon, TO, |_| {}),
        ("move", Phase::Draining, TO, |h| {
            h.coordinator
                .store
                .edit_document(|document| {
                    document.insert("move".into(), json!({"phase": "drain"}));
                    Ok(())
                })
                .unwrap();
        }),
    ];
    for (blocker, phase, app, setup) in cases {
        let h = Harness::new();
        let txn = h.record(phase, true, None);
        swap_outside(&h, TO);
        setup(&h);
        let coordinator = h.app(app);
        assert!(coordinator.discard_offer(&txn).await.is_none(), "{blocker}");
        let error = coordinator.discard_stale().await.unwrap_err();
        assert_eq!(error.reason(), Some("update_discard_blocked"), "{blocker}");
        assert_eq!(error.detail["blocker"], blocker, "{blocker}: {error:?}");
        assert!(h.txn().is_some(), "{blocker}");
        let trace = h.fake.trace();
        for op in [
            "seal",
            "release",
            "disable",
            "bootout",
            "kickstart",
            "enable",
        ] {
            assert!(!trace.contains(&op), "{blocker}: {op} in {trace:?}");
        }
    }
}

#[tokio::test]
async fn discard_refuses_for_the_app_that_started_the_update() {
    let h = Harness::new();
    let txn = h.record(Phase::Draining, true, None);
    // Same app, bundle unchanged: its own flow may be draining right now.
    let error = h.app(FROM).discard_stale().await.unwrap_err();
    assert_eq!(error.detail["blocker"], "not_stale");
    assert!(h.app(FROM).discard_offer(&txn).await.is_none());
    assert!(h.txn().is_some());
}

#[tokio::test]
async fn discard_checks_the_bundle_under_the_lock() {
    let h = Harness::new();
    let txn = h.record(Phase::Draining, true, None);
    swap_outside(&h, TO);
    // The running app is not the installed bundle (replaced again).
    let app = h.app("0.3.2");
    assert!(app.discard_offer(&txn).await.is_some());
    let error = app.discard_stale().await.unwrap_err();
    assert_eq!(error.detail["blocker"], "bundle");
    assert!(h.txn().is_some());
}

#[tokio::test]
async fn discard_refuses_while_another_lifecycle_operation_runs() {
    let h = Harness::new();
    h.record(Phase::Draining, true, None);
    swap_outside(&h, TO);
    let app = h.app(TO);
    let _held = app.lifecycle.clone().try_lock_owned().unwrap();
    let error = app.discard_stale().await.unwrap_err();
    assert_eq!(error.reason(), Some("update_in_flight"));
    assert!(h.txn().is_some());
}
