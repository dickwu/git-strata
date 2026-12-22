//! Update installation and crash recovery (design §4.2, steps 4–12).

use std::cmp::Ordering;
use std::fs::{self, OpenOptions, TryLockError};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
#[cfg(test)]
use std::time::Instant;
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use strata_types::{Code, STORE_SCHEMA};

use super::bundle::{BundleInfo, BundleOps, ExchangeError, ExchangeEvidence};
use super::source::VerifiedUpdate;
use super::state::{RollbackPhase, TxnPhase as Phase, UpdateState};
use super::txn::{
    Admission, DaemonIdentity, InstallDetails, RollbackAction, RollbackAttempt, RollbackScope,
    RollbackSubject, TargetRecovery, Txn, TxnStore, not_cancellable, stale_rollback,
};
use super::{Clock, UpdateFuture};
use crate::error::GuiError;
use crate::service::start_wait::{STARTING_CAP, StartWait};
use crate::service::{AGENT_LABEL, Landing, ServiceManager, scope};

const POLL: Duration = Duration::from_secs(1);
const NO_PID_GAP: Duration = Duration::from_secs(5);
const CRASH_LOOP_GAP: Duration = Duration::from_secs(10);
const STOP_BUDGET: Duration = Duration::from_secs(120);
const START_BUDGET: Duration = Duration::from_secs(150);
const LEASE_TTL_S: u32 = 120;
const RENEW_INTERVAL: Duration = Duration::from_secs(30);
/// How long the install keeps a lease while the daemon is still busy (a
/// request admitted just before it, say) before it lets go and goes back to
/// the soft phase. A lease fences new writes; long work must not keep them
/// waiting behind it. Only with `daemon.drain_prepare`: without a soft phase
/// the lease is the only way to wait.
const LEASE_PATIENCE: Duration = Duration::from_secs(10);
/// The first release whose restored App waits out a rollback handoff and
/// keeps a stop it observes there (Codex l2r3 #3). Older restored Apps get
/// the handoff closed by the outgoing App (Codex l3r1 #4).
const STOP_AWARE_HANDOFF: &str = "0.3.7";
/// How long a hot swap retries a `not_idle` restart seal after the swap.
const RESTART_SEAL_BUDGET: Duration = Duration::from_secs(60);

pub type Progress<'a> = dyn FnMut(UpdateState) + Send + 'a;

pub enum DrainAction<'a> {
    Acquire {
        ttl_s: u32,
        expected: &'a DaemonIdentity,
    },
    Renew {
        lease_id: &'a str,
        ttl_s: u32,
    },
    Release {
        lease_id: &'a str,
    },
    SealStop {
        lease_id: &'a str,
    },
    /// Seal `then: hold`: keep serving reads, refuse writes, no exit.
    SealHold {
        lease_id: &'a str,
    },
    /// Turn a held lease into a restart (`daemon.hold_exit`): exit 75.
    SealRestart {
        lease_id: &'a str,
    },
    /// Start or renew (`on`) or end the soft phase (`daemon.drain_prepare`):
    /// background passes yield, writes still run, no lease.
    Prepare {
        on: bool,
    },
}

/// Fresh, bounded RPCs to the daemon at this login home's socket. The drain
/// adapter uses the same feature-gated client as the restart command.
pub trait InstallDaemon: Send + Sync {
    fn status(&self) -> UpdateFuture<'_, Result<Value, GuiError>>;
    /// Acquire and renew return the daemon's lease ID.
    fn drain<'a>(
        &'a self,
        action: DrainAction<'a>,
    ) -> UpdateFuture<'a, Result<Option<String>, GuiError>>;
    /// True only for an absent/refusing socket and a takeable daemon.lock.
    /// A local adapter can use [`socket_refusing_and_lock_free`].
    fn quiescent(&self) -> Result<bool, GuiError>;
    /// The close_error of the stop just observed, from last_shutdown.json.
    fn close_error(&self, after: SystemTime) -> Option<Value>;
    /// The last verified schema for the current config's store root, if known.
    fn retained_store_schema(&self) -> Option<u32>;
    /// The daemon's config dir (launch gate, stop intent). `None` skips the
    /// gate (adapters without a CLI to race).
    fn config_dir(&self) -> Option<PathBuf> {
        None
    }
}

/// Inspect the two files in the daemon's config directory. A stale Unix
/// socket is fine. Access errors and a pending connect never prove a stop.
pub fn socket_refusing_and_lock_free(socket: &Path, lock: &Path) -> Result<bool, GuiError> {
    let probe = || -> io::Result<bool> {
        if !socket_refusing(socket)? {
            return Ok(false);
        }
        let lock = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(lock)
        {
            Ok(lock) => lock,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(e) => return Err(e),
        };
        if !lock.metadata()?.is_file() {
            return Ok(false);
        }
        match lock.try_lock() {
            Ok(()) => Ok(true),
            Err(TryLockError::WouldBlock) => Ok(false),
            Err(TryLockError::Error(e)) => Err(e),
        }
    };
    probe().map_err(|e| {
        GuiError::new(
            Code::Unknown,
            format!("Cannot verify the daemon is stopped: {e}"),
            json!({"reason": "update_daemon_probe", "errno": e.raw_os_error()}),
        )
    })
}

fn socket_refusing(path: &Path) -> io::Result<bool> {
    // Use a nonblocking connect so a full backlog cannot stall the stop poll.
    // This probe sends no request and accepts only definite refusal or absence.
    // SAFETY: All-zero is valid before the address fields are populated.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= addr.sun_path.len() || bytes.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid daemon socket path",
        ));
    }
    addr.sun_family = libc::AF_UNIX as _;
    for (to, from) in addr.sun_path.iter_mut().zip(bytes) {
        *to = *from as _;
    }
    let len =
        (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
    #[cfg(target_os = "macos")]
    {
        addr.sun_len = len as _;
    }

    // SAFETY: socket takes no pointers and returns an owned descriptor.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: ownership transfers from the newly opened descriptor.
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    // SAFETY: fcntl operates on the descriptor owned by stream.
    if unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    stream.set_nonblocking(true)?;
    // SAFETY: addr is initialized and len covers the populated address.
    if unsafe {
        libc::connect(
            stream.as_raw_fd(),
            (&addr as *const libc::sockaddr_un).cast(),
            len,
        )
    } == 0
    {
        return Ok(false);
    }
    let error = io::Error::last_os_error();
    match error.kind() {
        io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound => {
            match fs::symlink_metadata(path) {
                Ok(meta) => Ok(meta.file_type().is_socket()
                    && error.kind() == io::ErrorKind::ConnectionRefused),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
                Err(e) => Err(e),
            }
        }
        io::ErrorKind::WouldBlock => Ok(false),
        _ if error.raw_os_error() == Some(libc::EINPROGRESS) => Ok(false),
        _ => Err(error),
    }
}

pub struct PreparedUpdate {
    pub update: VerifiedUpdate,
    pub info: BundleInfo,
}

/// Integration with the installed App and the steps before the transaction.
/// Kept separate so the state machine never downloads again during recovery.
pub trait InstallHost: Send + Sync {
    /// Validate the release bundle location, canonical login home and agent
    /// plist. The plist must target program with conditional KeepAlive.
    fn validate(&self, bundle: &Path, plist: &Path, program: &Path) -> Result<(), GuiError>;
    /// Steps 1–3: verified download, signed metadata/schema guard and backup.
    fn prepare<'a>(
        &'a self,
        target: &'a str,
        schema_acknowledgement: Option<u32>,
        live_schema: Option<u32>,
        rollback_zip: &'a Path,
        progress: &'a mut Progress<'_>,
    ) -> UpdateFuture<'a, Result<PreparedUpdate, GuiError>>;
    fn daemon_version(&self) -> Result<String, GuiError>;
    fn transaction_id(&self) -> Option<String> {
        None
    }
    fn rollback_scope(&self) -> Result<(PathBuf, PathBuf), GuiError> {
        Err(unexpected())
    }
    fn verify_loaded_policy(&self, _dump: &str) -> Result<(), GuiError> {
        Ok(())
    }
    /// Cold path only, with the job unloaded and right before `bootstrap`:
    /// add the launchd `Sockets` entry to a plist that is exactly the bundled
    /// template without it (`plist_migrate`). Returns whether it was rewritten.
    fn refresh_plist(&self, _plist: &Path) -> Result<bool, GuiError> {
        Ok(false)
    }
    /// Whether the no-bootout swap may be used: it is enabled, and the plist
    /// needs no migration (`plist_migrate::allows_hot_swap`). Any doubt is
    /// false, which keeps the cold path.
    fn hot_swap_ready(&self, _plist: &Path) -> Result<bool, GuiError> {
        Ok(false)
    }
    /// Codex l2r1 #7: the installed bundle's daemon CDHash (`codesign`),
    /// the forward start's target; `None` when it cannot be read.
    fn daemon_cdhash(&self) -> Option<String> {
        None
    }
    fn check_preconditions(&self, _running: Option<&str>, _bundled: &str) -> Result<(), GuiError> {
        Ok(())
    }
    fn confirm_schema<'a>(
        &'a self,
        live_schema: Option<u32>,
        target: &'a BundleInfo,
    ) -> UpdateFuture<'a, Result<bool, GuiError>>;
    /// Restore the already codesign- and version-verified bundle returned
    /// by the plugin, without overwriting an unrelated installed bundle.
    fn restore_kept(&self, kept: &Path, bundle: &Path, txn: &Txn) -> Result<(), GuiError>;
}

pub struct InstallPaths {
    pub bundle: PathBuf,
    pub plist: PathBuf,
    pub app_support: PathBuf,
    pub app_version: String,
}

pub struct InstallAdapters {
    pub service: Arc<dyn ServiceManager>,
    pub daemon: Arc<dyn InstallDaemon>,
    pub bundles: Arc<dyn BundleOps>,
    pub host: Arc<dyn InstallHost>,
    pub clock: Arc<dyn Clock>,
}

/// Managed once in Tauri. The lifecycle lock can also be shared by the
/// Move, Restart, Set up and Roll back coordinators when wiring the App.
/// Codex l3r1 #1: the recorded CLI stop as the recovery Start click saw it,
/// sampled at the native command boundary before any preflight (rollback
/// scope discovery, the update document read). Only this observation may
/// be lifted; a stop recorded during the preflight holds.
pub(crate) struct StopAtClick(Option<Vec<u8>>);

pub struct InstallCoordinator {
    paths: InstallPaths,
    program: PathBuf,
    adapters: InstallAdapters,
    store: TxnStore,
    lifecycle: Arc<tokio::sync::Mutex<()>>,
    /// The lifecycle guard an install or reconciliation holds, kept here so
    /// a passive wait (the soft drain phase, the volume-permission wait) can
    /// let go of it while the `update.json` transaction owns the daemon, and
    /// take it back before the next step. See [`Self::let_go`].
    held: Mutex<Option<tokio::sync::OwnedMutexGuard<()>>>,
    cancel: Mutex<Cancel>,
}

/// Who owns the daemon while a passive wait has let go of the lifecycle lock
/// (Codex r3 #4, mythos slice 13): the open transaction's ID and phase, and
/// its rollback attempt's ID, phase and pending admission. Read just before
/// [`InstallCoordinator::let_go`]; [`InstallCoordinator::take_back`] returns
/// the lock to the flow only while it is unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Owner {
    id: String,
    phase: String,
    rollback: Option<(String, RollbackPhase, Option<Admission>)>,
}

impl Owner {
    /// `now` still belongs to the flow that let go of the lock. The one
    /// change allowed is this App's own Cancel moving a phase to
    /// `cancel_after_stop` (it persists that while the lock is free).
    fn continues(&self, now: &Owner, cancel_requested: bool) -> bool {
        let cancelled = |before: &str, after: &str| {
            before == after || (cancel_requested && after == Phase::CancelAfterStop.name())
        };
        let rollback = match (&self.rollback, &now.rollback) {
            (None, None) => true,
            (Some((id, phase, pending)), Some((id_now, phase_now, pending_now))) => {
                id == id_now
                    && pending == pending_now
                    && (phase == phase_now
                        || (cancel_requested && *phase_now == RollbackPhase::CancelAfterStop))
            }
            _ => false,
        };
        self.id == now.id && cancelled(&self.phase, &now.phase) && rollback
    }
}

/// Clears [`InstallCoordinator::held`] when the flow that took it ends.
struct HoldScope<'a>(&'a InstallCoordinator);

impl Drop for HoldScope<'_> {
    fn drop(&mut self) {
        drop(self.0.held.lock().unwrap_or_else(|p| p.into_inner()).take());
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum CancelMode {
    #[default]
    Closed,
    /// The archive is downloading or being verified; nothing is journaled yet.
    Download,
    Drain,
    SealedStop,
    NotServing,
}

#[derive(Default)]
struct Cancel {
    mode: CancelMode,
    requested: bool,
}

struct CancelScope<'a>(&'a InstallCoordinator);

impl Drop for CancelScope<'_> {
    fn drop(&mut self) {
        *self.0.cancel_state() = Cancel::default();
    }
}

#[derive(Clone, Debug)]
struct Job {
    pid: Option<u32>,
    last_exit: Option<LastExit>,
    exit_timeout: Option<Duration>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LastExit {
    Clean,
    Failed,
}

enum Eligible {
    Serving(DaemonIdentity, Option<u32>),
    NotServing,
}

#[derive(PartialEq, Eq)]
enum Seal {
    Accepted,
    /// Hot swap: the daemon is sealed `hold`; the job stays loaded.
    Held,
    Uncertain,
    Cancelled,
}

/// The outcome of the hot bundle replacement.
enum HotSwapped {
    /// The new bundle is in place and the old daemon is still held under this lease.
    Target(String),
    /// Recovery or a refused swap already ended the install.
    Done(InstallOutcome),
}

enum Stopped {
    Steady {
        job: Job,
        cancelled: bool,
        sealed: bool,
    },
    Respawned(DaemonIdentity, bool),
    CrashLoop(bool),
}

struct LiveLease {
    id: String,
    peer: DaemonIdentity,
    renew_at: std::time::Instant,
}

#[derive(Default)]
struct RollbackDrain {
    lease: Option<LiveLease>,
    orphan_seen_at: Option<std::time::Instant>,
}

#[derive(PartialEq, Eq)]
enum DrainObservation<'a> {
    Absent,
    Unsealed(&'a str),
    Sealed,
}

#[derive(Clone, Copy)]
enum DrainStep {
    Acquire,
    Renew,
    Seal,
    Wait,
}

impl DrainStep {
    fn action<'a>(
        self,
        peer: &'a DaemonIdentity,
        acknowledged: Option<&'a str>,
    ) -> Result<Option<DrainAction<'a>>, GuiError> {
        let action = match self {
            Self::Acquire => DrainAction::Acquire {
                ttl_s: LEASE_TTL_S,
                expected: peer,
            },
            Self::Renew => DrainAction::Renew {
                lease_id: acknowledged.ok_or_else(unexpected)?,
                ttl_s: LEASE_TTL_S,
            },
            Self::Seal => DrainAction::SealStop {
                lease_id: acknowledged.ok_or_else(unexpected)?,
            },
            Self::Wait => return Ok(None),
        };
        Ok(Some(action))
    }
}

struct StopRequest<'a> {
    predecessor: Option<&'a DaemonIdentity>,
    requested_ms: Option<u64>,
    seal_accepted: bool,
    allow_original_absent: bool,
    allow_unsealed_original: bool,
    expected_version: Option<&'a str>,
}

enum StopObservation {
    Steady(Job, bool),
    Unsealed(DaemonIdentity),
    CrashLoop,
}

enum Fence {
    Unloaded,
    DrainAgain,
    Ended(InstallOutcome),
}

enum Unload {
    Done,
    Failed,
    Uncertain,
}

#[derive(PartialEq, Eq)]
enum Installed {
    Target,
    Previous,
    Invalid,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallOutcome {
    Relaunch,
    Updated,
    Cancelled,
    Interrupted {
        from: String,
    },
    NotStarting,
    Unchanged,
    Restored,
    RestoreFailed,
    CancelBlocked,
    BootoutFailed,
    FenceUncertain,
    /// Something outside this app (a Homebrew cask upgrade, a DMG copy)
    /// replaced the bundle while nothing of this transaction was still in
    /// flight. The transaction was cleared; the daemon still runs `from`
    /// until the user restarts it.
    ExternallyUpdated {
        from: String,
        to: String,
    },
}

/// One sample of the daemon side for [`InstallCoordinator::outside_swap`].
enum SwapSample {
    /// Nothing of the transaction can still reach the daemon.
    Clear,
    /// An unsealed drain lease is still live: it lapses by its TTL.
    LeasePending,
    /// Not provably an outside swap.
    No,
}

/// Why a stale transaction cannot be discarded (`update_discard_blocked`).
fn discard_blocked(blocker: &str) -> GuiError {
    GuiError::new(
        Code::Busy,
        "This unfinished update can't be discarded right now",
        json!({"reason": "update_discard_blocked", "blocker": blocker}),
    )
}

fn journal_present(document: &serde_json::Map<String, Value>, key: &str) -> bool {
    document.get(key).is_some_and(|value| !value.is_null())
}

impl InstallCoordinator {
    pub fn new(
        paths: InstallPaths,
        adapters: InstallAdapters,
        lifecycle: Arc<tokio::sync::Mutex<()>>,
    ) -> Self {
        let store = TxnStore::new(paths.app_support.join("update.json"));
        let program = paths.bundle.join("Contents/MacOS/git-stratad");
        Self {
            paths,
            program,
            adapters,
            store,
            lifecycle,
            held: Mutex::new(None),
            cancel: Mutex::new(Cancel::default()),
        }
    }

    /// Take the lifecycle lock for this flow (refused while another holds it).
    fn hold(&self) -> Result<HoldScope<'_>, GuiError> {
        let guard = self
            .lifecycle
            .clone()
            .try_lock_owned()
            .map_err(|_| lifecycle_busy())?;
        *self.held.lock().unwrap_or_else(|p| p.into_inner()) = Some(guard);
        Ok(HoldScope(self))
    }

    /// Let go of the lifecycle lock for a passive wait. Only while an open
    /// `update.json` transaction owns the daemon: every other lifecycle
    /// command that takes the lock meanwhile finds it (`require_idle`,
    /// reconcile's owner check, Move's journal check) and refuses without
    /// touching anything, so Restart, Move or Start answer at once instead of
    /// "busy" for hours. Returns whether it let go.
    ///
    /// Returns the ticket [`Self::take_back`] needs: the [`Owner`] read just
    /// before letting go, or `None` when it kept the lock (no open
    /// transaction, or this flow does not hold it).
    fn let_go(&self) -> Result<Option<Owner>, GuiError> {
        let Some(owner) = self.owner()? else {
            return Ok(None);
        };
        let guard = self.held.lock().unwrap_or_else(|p| p.into_inner()).take();
        Ok(guard.map(|_| owner))
    }

    /// The open transaction's [`Owner`], if any.
    fn owner(&self) -> Result<Option<Owner>, GuiError> {
        let Some(txn) = self.store.load()? else {
            return Ok(None);
        };
        let id = self.store.id(&txn)?;
        let rollback = self
            .store
            .rollback(&txn)?
            .map(|attempt| (attempt.id, attempt.phase, attempt.pending));
        Ok(Some(Owner {
            id,
            phase: txn.phase,
            rollback,
        }))
    }

    /// Take the lock back after [`Self::let_go`] and revalidate before the
    /// next step: the lock returns only to the same owner (Codex r3 #4). The
    /// transaction must still be open with the same ID and phase, and the
    /// same rollback attempt (ID, phase, pending admission); otherwise Busy
    /// `update_owner_changed` (a closed transaction stays
    /// `update_txn_unexpected`) and the flow touches nothing more. The
    /// daemon's identity is checked again by the caller's next status read.
    async fn take_back(&self, ticket: Option<Owner>) -> Result<(), GuiError> {
        let Some(ticket) = ticket else {
            return Ok(());
        };
        let guard = self.lifecycle.clone().lock_owned().await;
        *self.held.lock().unwrap_or_else(|p| p.into_inner()) = Some(guard);
        let Some(now) = self.owner()? else {
            return Err(unexpected());
        };
        if !ticket.continues(&now, self.cancel_state().requested) {
            return Err(GuiError::new(
                Code::Busy,
                "The update changed hands while this step waited",
                json!({
                    "reason": "update_owner_changed",
                    "expected": {"id": ticket.id, "phase": ticket.phase},
                    "found": {"id": now.id, "phase": now.phase},
                }),
            ));
        }
        Ok(())
    }

    pub(crate) fn pending(&self) -> Result<Option<Txn>, GuiError> {
        self.store.load()
    }

    pub(crate) fn require_idle(&self) -> Result<(), GuiError> {
        self.store.require_idle()
    }

    /// Read before reconciliation: this (target) App is resuming a rollback,
    /// so a `Restored` outcome means the previous bundle is in place and the
    /// App relaunches it. The outgoing App closes the verified handoff
    /// itself (Codex l3r1 #4), so the journal is gone by then.
    pub(crate) fn rollback_relaunch_pending(&self) -> Result<bool, GuiError> {
        let Some(txn) = self.store.load()? else {
            return Ok(false);
        };
        Ok(self.paths.app_version == txn.to && self.store.rollback(&txn)?.is_some())
    }

    pub(crate) async fn eligibility(&self) -> Result<(), GuiError> {
        self.store.require_idle()?;
        self.validate().await?;
        self.eligible().await.map(|_| ())
    }

    pub fn cancel(&self) -> Result<(), GuiError> {
        if self.store.withdraw_rollback()? {
            return Ok(());
        }
        let mut cancel = self.cancel_state();
        match cancel.mode {
            CancelMode::Closed => return Err(not_cancellable()),
            CancelMode::SealedStop => {
                // The RPC can complete while the App is dying. Persist the
                // cancellation as soon as it is requested, including then.
                let mut txn = self.store.load()?.ok_or_else(unexpected)?;
                self.phase(&mut txn, Phase::CancelAfterStop)?;
            }
            CancelMode::NotServing => {
                let txn = self.store.load()?.ok_or_else(unexpected)?;
                self.store.edit_install(&txn, None, |details| {
                    details.cancel_not_serving = true;
                })?;
            }
            CancelMode::Download => crate::update::source::request_download_cancel(),
            CancelMode::Drain => {}
        }
        cancel.requested = true;
        Ok(())
    }

    pub async fn install(
        &self,
        target: &str,
        schema_acknowledgement: Option<u32>,
        progress: &mut Progress<'_>,
    ) -> Result<InstallOutcome, GuiError> {
        let _guard = self.hold()?;
        let _cancel = CancelScope(self);
        self.store.require_idle()?;
        self.validate().await?;
        let from = &self.paths.app_version;
        if release_cmp(target, from) != Some(Ordering::Greater) {
            return Err(problem(
                Code::InvalidInput,
                "update_version",
                "The update must be a newer release",
            ));
        }
        if self.bundle_info_at(&self.paths.bundle).await?.version != *from {
            return Err(unexpected());
        }

        let mut schema = self.observed_schema(&self.eligible().await?);
        let rollback_zip = self.rollback_zip(from);
        self.set_cancel(CancelMode::Download, false);
        crate::update::source::reset_download_cancel();
        let prepared = match self
            .adapters
            .host
            .prepare(
                target,
                schema_acknowledgement,
                schema,
                &rollback_zip,
                progress,
            )
            .await
        {
            Ok(prepared) => prepared,
            Err(error) if error.reason() == Some("update_download_cancelled") => {
                progress(UpdateState::Cancelled);
                return Ok(InstallOutcome::Cancelled);
            }
            Err(error) => return Err(error),
        };
        // Nothing is journaled yet. Honor a Cancel that arrived after the
        // last byte (signature check, inspect, save_previous) and only then
        // drop the download cancel mode.
        if self.close_cancel() {
            progress(UpdateState::Cancelled);
            return Ok(InstallOutcome::Cancelled);
        }
        self.set_cancel(CancelMode::Closed, false);
        if prepared.info.version != target {
            return Err(unexpected());
        }

        // Download and user prompts can outlast the original process or schema observation.
        self.validate().await?;
        let mut eligible = self
            .eligible_for_target(&prepared.info, &mut schema)
            .await?;
        let mut txn = Txn {
            phase: Phase::Draining.name().into(),
            from: from.clone(),
            to: target.into(),
            from_schema: STORE_SCHEMA,
            to_schema: prepared.info.store_schema,
            to_floor: prepared.info.downgrade_floor.clone(),
            from_daemon: None,
            program: self.program.clone(),
            rollback_zip,
            was_enabled: None,
        };
        if let Eligible::Serving(identity, _) = &eligible {
            txn.from_daemon = Some(identity.clone());
        }
        self.store
            .begin_with_id(&txn, self.adapters.host.transaction_id())?;

        loop {
            let (job, sealed) = match eligible {
                Eligible::Serving(identity, _) => {
                    txn.from_daemon = Some(identity);
                    if self.hot_allowed().await {
                        // Hold, swap under the hold, restart; the job is never
                        // booted out. Everything after the hold seal is
                        // journaled (`holding`, `details.hot`).
                        match self.drain_and_seal(&mut txn, true, progress).await? {
                            Seal::Cancelled => {
                                return self.finish(&txn, InstallOutcome::Cancelled, progress);
                            }
                            Seal::Held => {
                                return self.hot_swap(&mut txn, prepared.update, progress).await;
                            }
                            // The reply to the hold seal was lost: recovery
                            // reads the daemon and releases or finishes it.
                            Seal::Uncertain => return self.recover_hold(&mut txn, progress).await,
                            Seal::Accepted => return Err(unexpected()),
                        }
                    }
                    let seal = self.drain_and_seal(&mut txn, false, progress).await?;
                    if seal == Seal::Cancelled {
                        return self.finish(&txn, InstallOutcome::Cancelled, progress);
                    }
                    match self
                        .wait_stopped(&txn, seal == Seal::Uncertain, false, progress)
                        .await?
                    {
                        Stopped::Steady {
                            cancelled: true, ..
                        } => {
                            return self.cancel_stopped(&txn, progress).await;
                        }
                        Stopped::Steady { job, sealed, .. } => (job, sealed),
                        Stopped::Respawned(daemon, true) => {
                            return self.finish_respawn(&txn, &daemon, true, progress).await;
                        }
                        Stopped::Respawned(_, false) => {
                            eligible = self
                                .eligible_for_target(&prepared.info, &mut schema)
                                .await?;
                            continue;
                        }
                        Stopped::CrashLoop(true) => return self.not_starting(&txn, progress).await,
                        Stopped::CrashLoop(false) => {
                            self.confirm_observed_schema(
                                &prepared.info,
                                &mut schema,
                                self.adapters.daemon.retained_store_schema(),
                            )
                            .await?;
                            txn.from_daemon = None;
                            (self.loaded().await?, false)
                        }
                    }
                }
                Eligible::NotServing => {
                    txn.from_daemon = None;
                    (self.loaded().await?, false)
                }
            };

            match self.fence(&mut txn, &job, sealed, progress).await? {
                Fence::Unloaded => break,
                Fence::DrainAgain => {
                    eligible = self
                        .eligible_for_target(&prepared.info, &mut schema)
                        .await?;
                }
                Fence::Ended(outcome) => return Ok(outcome),
            }
        }
        self.swap(&mut txn, prepared.update, progress).await
    }

    /// The hot path needs the daemon to say it can end a hold with a restart
    /// and the host to say the plist and settings allow it. Any failure to
    /// find out is "no": the cold path is the default.
    async fn hot_allowed(&self) -> bool {
        let Ok(status) = self.adapters.daemon.status().await else {
            return false;
        };
        let has = |name: &str| {
            status["features"]
                .as_array()
                .is_some_and(|features| features.iter().any(|f| f == name))
        };
        if !(has("daemon.drain") && has("daemon.hold_exit")) {
            return false;
        }
        let host = self.adapters.host.clone();
        let plist = self.paths.plist.clone();
        blocking(move || host.hot_swap_ready(&plist))
            .await
            .unwrap_or(false)
    }

    /// Recovery controls use fresh identity and schema evidence. A stale
    /// timeout hint alone does not permit a launch or bundle replacement.
    pub(crate) async fn recovery(
        &self,
        txn: &Txn,
        config: &Path,
        root: &Path,
    ) -> Result<Value, GuiError> {
        if let Some(attempt) = self.store.rollback(txn)? {
            self.validate().await?;
            if attempt.scope != self.rollback_scope(config, root)
                || txn.program != self.program
                || ![&txn.from, &txn.to].contains(&&self.paths.app_version)
            {
                return Err(unexpected());
            }
            // The same recovery command resumes the saved attempt, including
            // a pending stop or withdrawn lease cleanup.
            return Ok(json!({"start":false, "rollback_version": &txn.from}));
        }
        if !matches!(
            Phase::parse(&txn.phase),
            Some(
                Phase::StartingDaemon
                    | Phase::Relaunching
                    | Phase::WaitingDaemon
                    | Phase::WaitingPermission
            )
        ) || self.paths.app_version != txn.to
        {
            return Err(unexpected());
        }
        self.validate().await?;
        if self.installed(txn).await? != Installed::Target {
            return Err(unexpected());
        }
        let down = super::rollback::StoreEvidence::Down {
            config_dir: config,
            data_root: root,
        };
        // Codex l2r1 #7: a stop that won during the relaunch or the wait
        // leaves the verified target unloaded; Start is offered for it too.
        let (start, evidence) = if self.unloaded_target(txn).await? {
            (true, down)
        } else {
            match self.eligible().await? {
                Eligible::Serving(_, schema) => {
                    (false, super::rollback::StoreEvidence::Live(schema))
                }
                Eligible::NotServing => (true, down),
            }
        };
        let rollback = super::rollback::check(txn, evidence).is_ok()
            && fs::symlink_metadata(&txn.rollback_zip).is_ok_and(|meta| meta.is_file());
        Ok(json!({"start":start, "rollback_version":rollback.then_some(&txn.from)}))
    }

    /// Codex l3r1 #1: sample the recorded CLI stop first, then run the
    /// click's preflight. The command calls this before anything that can
    /// wait, so a stop issued during the preflight is newer than the click.
    pub(crate) async fn after_click<T>(
        &self,
        preflight: impl std::future::Future<Output = Result<T, GuiError>>,
    ) -> Result<(StopAtClick, T), GuiError> {
        let at_click = match self.adapters.daemon.config_dir() {
            Some(dir) => {
                blocking(move || crate::update::registration::read_stop_intent(&dir)).await?
            }
            None => None,
        };
        Ok((StopAtClick(at_click), preflight.await?))
    }

    pub(crate) async fn start_recovery(
        &self,
        at_click: StopAtClick,
        config: &Path,
        root: &Path,
        progress: &mut Progress<'_>,
    ) -> Result<(), GuiError> {
        // Codex l2r3 #1 / l3r1 #1: the click's view of a recorded CLI stop,
        // taken at the command boundary before its preflight and the two
        // unloaded samples; only this observation is lifted below, so a stop
        // issued after the click holds.
        let stop_at_click = at_click.0;
        // Through `hold()` so its permission wait can let go (Codex r3 #4).
        let _guard = self.hold()?;
        let mut txn = self.store.load()?.ok_or_else(unexpected)?;
        let unloaded = self.unloaded_target(&txn).await?;
        if self.recovery(&txn, config, root).await?["start"] != true
            || !if unloaded {
                self.stays_unloaded(&txn).await
            } else {
                self.can_offer_not_serving().await
            }
        {
            return Err(not_quiescent());
        }
        if !unloaded {
            self.require_enabled().await?;
        }
        // The user asked to start: the CLI stop recorded when they clicked
        // no longer holds; one recorded since does (Codex l2r3 #1). The
        // kickstart or bootstrap below still re-reads it under the gate.
        if let Some(dir) = self.adapters.daemon.config_dir() {
            blocking(move || {
                crate::update::registration::supersede_stop_intent(&dir, stop_at_click.as_deref())
                    .map(drop)
            })
            .await?;
        }
        // The user asked to start: an earlier landed start that was stopped
        // no longer holds (Codex l2r1 #3/#7).
        self.install_phase(&mut txn, Phase::WaitingDaemon, |details| {
            details.start_requested_ms = Some(unix_millis(self.adapters.clock.now()));
            details.permission_wait_elapsed_ms = None;
            details.loaded_seen = false;
            details.launch_dispatched = false;
            details.launch_baseline = None;
        })?;
        // An unloaded target is bootstrapped by start_new (under the launch
        // gate, after the label is restored); a loaded one is kickstarted.
        if !unloaded {
            self.kickstart().await?;
        }
        self.start_new(&mut txn, false, progress).await?;
        Ok(())
    }

    /// Codex l2r1 #7: the installed target's job is unloaded (a stop won
    /// during the relaunch or the wait), this transaction recorded the label
    /// enabled, the store is quiescent and the bundled daemon is this app's
    /// version: an explicit recovery Start may bootstrap it.
    async fn unloaded_target(&self, txn: &Txn) -> Result<bool, GuiError> {
        if self.job().await?.is_some() {
            return Ok(false);
        }
        if txn.was_enabled != Some(true) {
            return Err(unexpected());
        }
        if !self.adapters.daemon.quiescent()? {
            return Err(not_quiescent());
        }
        let bundled = self.daemon_version().await?;
        self.check_preconditions(None, &bundled).await?;
        if bundled != self.paths.app_version {
            return Err(unexpected());
        }
        Ok(true)
    }

    /// Two unloaded, quiescent samples [`NO_PID_GAP`] apart.
    async fn stays_unloaded(&self, txn: &Txn) -> bool {
        for sample in 0..2 {
            if sample != 0 {
                self.adapters.clock.sleep(NO_PID_GAP).await;
            }
            if !matches!(self.unloaded_target(txn).await, Ok(true)) {
                return false;
            }
        }
        true
    }

    pub(crate) async fn rollback_to_previous(
        &self,
        config: &Path,
        root: &Path,
        progress: &mut Progress<'_>,
    ) -> Result<bool, GuiError> {
        // Through `hold()` so its permission wait can let go (Codex r3 #4).
        let _guard = self.hold()?;
        let txn = self.store.load()?.ok_or_else(unexpected)?;
        let scope = self.rollback_scope(config, root);
        if self.store.rollback(&txn)?.is_none() {
            let parent_id = self.store.id(&txn)?;
            self.verify_rollback_scope(&scope).await?;
            if !self.recovery(&txn, config, root).await?["rollback_version"].is_string() {
                return Err(problem(
                    Code::Unsupported,
                    "rollback_unavailable",
                    "Cannot verify a safe rollback. See the release notes and store backups.",
                ));
            }
            let bundles = self.adapters.bundles.clone();
            let bundle = self.paths.bundle.clone();
            let saved = txn.clone();
            blocking(move || bundles.verify_previous_archive(&bundle, &saved)).await?;
            let subject = match self.eligible().await? {
                Eligible::Serving(daemon, schema) => {
                    super::rollback::check(&txn, super::rollback::StoreEvidence::Live(schema))?;
                    RollbackSubject::Serving(daemon)
                }
                Eligible::NotServing => {
                    self.check_rollback_snapshot(&txn, &scope)?;
                    RollbackSubject::NoPid
                }
            };
            self.require_rollback_target(&txn).await?;
            self.store
                .begin_rollback(&txn, &parent_id, subject, scope.clone())?;
        }
        let outcome = self.resume_rollback(&txn, &scope, true, progress).await?;
        Ok(outcome == InstallOutcome::Restored && self.paths.app_version != txn.from)
    }

    fn rollback_scope(&self, config: &Path, root: &Path) -> RollbackScope {
        RollbackScope {
            plist: self.paths.plist.clone(),
            config_dir: config.to_owned(),
            data_root: root.to_owned(),
        }
    }

    async fn verify_rollback_scope(&self, scope: &RollbackScope) -> Result<(), GuiError> {
        let host = self.adapters.host.clone();
        let (config, root) = blocking(move || host.rollback_scope()).await?;
        if *scope != self.rollback_scope(&config, &root) {
            return Err(unexpected());
        }
        Ok(())
    }

    fn check_rollback_snapshot(&self, txn: &Txn, scope: &RollbackScope) -> Result<(), GuiError> {
        super::rollback::check(
            txn,
            super::rollback::StoreEvidence::Down {
                config_dir: &scope.config_dir,
                data_root: &scope.data_root,
            },
        )
    }

    /// `explicit`: the user's Roll Back (not startup reconciliation); it
    /// may start a launch that was stopped (Codex l2r2 #4).
    async fn resume_rollback(
        &self,
        txn: &Txn,
        scope: &RollbackScope,
        explicit: bool,
        progress: &mut Progress<'_>,
    ) -> Result<InstallOutcome, GuiError> {
        self.validate().await?;
        if txn.program != self.program
            || txn.rollback_zip != self.rollback_zip(&txn.from)
            || release_cmp(&txn.to, &txn.from) != Some(Ordering::Greater)
            || ![&txn.from, &txn.to].contains(&&self.paths.app_version)
        {
            return Err(unexpected());
        }
        self.verify_rollback_scope(scope).await?;
        let id = self.store.rollback(txn)?.ok_or_else(unexpected)?.id;
        let mut drain = RollbackDrain::default();
        loop {
            let attempt = self.rollback_attempt(txn, &id)?;
            if attempt.scope != *scope {
                return Err(unexpected());
            }
            match attempt.phase {
                RollbackPhase::Draining => {
                    self.rollback_drain(txn, &attempt, &mut drain, progress)
                        .await?;
                }
                RollbackPhase::Stopping | RollbackPhase::CancelAfterStop => {
                    self.rollback_stop(txn, &attempt, progress)
                        .await
                        .inspect_err(|error| {
                            progress(UpdateState::DaemonFailed {
                                reason: error.reason().unwrap_or("daemon_identity").into(),
                            });
                        })?;
                }
                RollbackPhase::Fencing => {
                    self.rollback_disable(txn, &attempt, progress).await?;
                }
                RollbackPhase::Disabling => {
                    self.rollback_observe_disable(txn, &attempt).await?;
                }
                RollbackPhase::Fenced => {
                    self.rollback_unload(txn, &attempt, progress).await?;
                }
                RollbackPhase::RollbackEnabling => {
                    self.require_rollback_target(txn).await?;
                    if self.rollback_enable(txn, &attempt).await? {
                        self.store.advance_rollback(txn, &attempt, |next| {
                            next.owns_fence = false;
                            if next.withdrawn() {
                                retain_target(next, TargetRecovery::Cancelled);
                            } else {
                                next.phase = RollbackPhase::Draining;
                            }
                        })?;
                    }
                }
                RollbackPhase::Bootout => {
                    // A relaunched coordinator can observe explicit unload. It
                    // has no launchctl exit result and cannot replay bootout.
                    let timeout = self
                        .job()
                        .await
                        .ok()
                        .flatten()
                        .and_then(|job| job.exit_timeout);
                    if matches!(self.wait_unloaded(timeout, false).await, Unload::Done) {
                        self.rollback_unloaded(txn, &attempt).await?;
                    } else {
                        return Ok(fence_uncertain(progress));
                    }
                }
                RollbackPhase::Restoring => {
                    self.rollback_exchange(txn, &attempt, progress).await?;
                }
                RollbackPhase::StartingTarget => {
                    if let Some(outcome) = self
                        .rollback_start_target(txn, &attempt, explicit, progress)
                        .await?
                    {
                        return Ok(outcome);
                    }
                }
                RollbackPhase::StartingPrevious | RollbackPhase::Relaunching => {
                    if let Some(outcome) = self
                        .rollback_start_previous(txn, &attempt, explicit, progress)
                        .await?
                    {
                        return Ok(outcome);
                    }
                }
            }
        }
    }

    fn rollback_attempt(&self, txn: &Txn, id: &str) -> Result<RollbackAttempt, GuiError> {
        self.store
            .rollback(txn)?
            .filter(|attempt| attempt.id == id)
            .ok_or_else(stale_rollback)
    }

    /// A reply can settle its own admission after withdrawal. It cannot
    /// replace the withdrawn continuation, or complete a later admission.
    fn settle_rollback(
        &self,
        txn: &Txn,
        admitted: &RollbackAttempt,
        settle: impl Fn(&mut RollbackAttempt),
    ) -> Result<RollbackAttempt, GuiError> {
        loop {
            let current = self.rollback_attempt(txn, &admitted.id)?;
            let same_phase = current.phase == admitted.phase
                || (admitted.phase == RollbackPhase::Stopping
                    && current.phase == RollbackPhase::CancelAfterStop
                    && current.withdrawn());
            if !same_phase
                || current.pending != admitted.pending
                || (admitted.withdrawn() && !current.withdrawn())
                || admitted.pending.is_none()
            {
                return Err(stale_rollback());
            }
            if let Some(next) = self.store.advance_rollback(txn, &current, |next| {
                next.pending = None;
                settle(next);
            })? {
                return Ok(next);
            }
        }
    }

    async fn rollback_drain(
        &self,
        txn: &Txn,
        attempt: &RollbackAttempt,
        drain: &mut RollbackDrain,
        progress: &mut Progress<'_>,
    ) -> Result<(), GuiError> {
        self.require_rollback_target(txn).await?;
        self.require_enabled().await?;
        let job = self.loaded().await?;
        if job.pid.is_none() {
            if !self.can_offer_not_serving().await {
                return Err(not_quiescent());
            }
            if !attempt.withdrawn() {
                self.check_rollback_snapshot(txn, &attempt.scope)?;
            }
            *drain = RollbackDrain::default();
            self.store.advance_rollback(txn, attempt, |next| {
                next.subject = RollbackSubject::NoPid;
                next.pending = None;
                next.seal_accepted = false;
                next.stopped = true;
                if next.withdrawn() {
                    retain_target(next, TargetRecovery::Cancelled);
                } else {
                    next.phase = RollbackPhase::Fencing;
                }
            })?;
            return Ok(());
        }
        let (peer, status) = self.verified_drain_status().await?;
        if job.pid != Some(peer.pid) || peer.version != txn.to {
            return Err(daemon_identity());
        }
        let observation = drain_observation(&status).ok_or_else(invalid_drain_status)?;
        if !attempt.withdrawn() {
            super::rollback::check(
                txn,
                super::rollback::StoreEvidence::Live(store_schema(&status)),
            )?;
        }

        if attempt.subject.daemon() != Some(&peer) {
            if attempt
                .subject
                .daemon()
                .is_some_and(|old| !replacement(old, &peer))
            {
                return Err(daemon_identity());
            }
            // A different verified process cannot execute the saved RPC.
            *drain = RollbackDrain::default();
            self.store.advance_rollback(txn, attempt, |next| {
                next.subject = RollbackSubject::Serving(peer.clone());
                next.pending = None;
                next.seal_accepted = false;
                next.stopped = false;
            })?;
            return Ok(());
        }

        let idle = report_draining(&status, Duration::ZERO, progress);
        if let Some(action) = attempt.action() {
            match action {
                // A status on a second connection can overtake a fully sent
                // acquire. Null and a local deadline cannot settle it.
                RollbackAction::Acquire => return Err(cleanup_uncertain()),
                RollbackAction::Renew | RollbackAction::Release
                    if observation == DrainObservation::Absent =>
                {
                    *drain = RollbackDrain::default();
                    self.store
                        .advance_rollback(txn, attempt, |next| next.pending = None)?;
                    return Ok(());
                }
                RollbackAction::Renew | RollbackAction::Release if attempt.withdrawn() => {
                    return self.observe_orphan_lease(drain, observation).await;
                }
                RollbackAction::Renew | RollbackAction::Release => return Err(cleanup_uncertain()),
                _ => return Err(unexpected()),
            }
        }

        if observation == DrainObservation::Absent {
            *drain = RollbackDrain::default();
        }
        let acknowledged = drain.lease.as_ref().filter(|live| live.peer == peer);
        let id = acknowledged.map(|live| live.id.clone());
        let action = if attempt.withdrawn() {
            if observation == DrainObservation::Absent {
                self.store.advance_rollback(txn, attempt, |next| {
                    retain_target(next, TargetRecovery::Cancelled)
                })?;
                return Ok(());
            }
            let Some(id) = id
                .as_deref()
                .filter(|id| observation == DrainObservation::Unsealed(id))
            else {
                return self.observe_orphan_lease(drain, observation).await;
            };
            DrainAction::Release { lease_id: id }
        } else {
            let step = next_drain_step(
                observation,
                acknowledged,
                idle,
                self.adapters.clock.monotonic(),
            )?;
            let Some(action) = step.action(&peer, id.as_deref())? else {
                self.adapters.clock.sleep(POLL).await;
                return Ok(());
            };
            action
        };
        self.verify_rollback_scope(&attempt.scope).await?;
        self.rollback_drain_rpc(txn, attempt, action, &mut drain.lease)
            .await
    }

    async fn observe_orphan_lease(
        &self,
        drain: &mut RollbackDrain,
        observation: DrainObservation<'_>,
    ) -> Result<(), GuiError> {
        if matches!(observation, DrainObservation::Unsealed(_)) {
            let clock = &self.adapters.clock;
            let now = clock.monotonic();
            let seen_at = *drain.orphan_seen_at.get_or_insert(now);
            if now.duration_since(seen_at) < Duration::from_secs(LEASE_TTL_S.into()) {
                clock.sleep(POLL).await;
                return Ok(());
            }
        }
        Err(cleanup_uncertain())
    }

    async fn verified_drain_status(&self) -> Result<(DaemonIdentity, Value), GuiError> {
        let status = self.adapters.daemon.status().await?;
        let peer = identity(&status)?;
        if self.loaded().await?.pid != Some(peer.pid) {
            return Err(daemon_identity());
        }
        require_drain(&status)?;
        Ok((peer, status))
    }

    async fn rollback_drain_rpc(
        &self,
        txn: &Txn,
        attempt: &RollbackAttempt,
        action: DrainAction<'_>,
        lease: &mut Option<LiveLease>,
    ) -> Result<(), GuiError> {
        let (kind, renew_id) = match action {
            DrainAction::Acquire { .. } => (RollbackAction::Acquire, None),
            DrainAction::Renew { lease_id, .. } => (RollbackAction::Renew, Some(lease_id)),
            DrainAction::Release { .. } => (RollbackAction::Release, None),
            DrainAction::SealStop { .. }
            | DrainAction::SealHold { .. }
            | DrainAction::SealRestart { .. } => (RollbackAction::Seal, None),
            // Rollback drains never use the soft phase.
            DrainAction::Prepare { .. } => return Err(unexpected()),
        };
        let Some(admitted) = self.store.advance_rollback(txn, attempt, |next| {
            if kind == RollbackAction::Seal {
                next.phase = RollbackPhase::Stopping;
                next.stop_requested_ms = Some(unix_millis(self.adapters.clock.now()));
                next.seal_accepted = false;
            }
            next.admit(kind);
        })?
        else {
            return Ok(());
        };
        let result = self.adapters.daemon.drain(action).await;
        let uncertain = matches!(&result, Err(error) if error.code == Code::Unknown.as_str())
            || (matches!(kind, RollbackAction::Acquire | RollbackAction::Renew)
                && matches!(&result, Ok(id) if !valid_lease_grant(id.as_deref(), renew_id)));
        if uncertain {
            return if kind == RollbackAction::Seal {
                Ok(())
            } else {
                Err(cleanup_uncertain())
            };
        }

        let current = self.settle_rollback(txn, &admitted, |next| {
            if kind == RollbackAction::Seal {
                next.seal_accepted = result.is_ok();
                if result.is_err() && !next.withdrawn() {
                    next.phase = RollbackPhase::Draining;
                }
            }
        })?;
        match result {
            Ok(Some(id)) if matches!(kind, RollbackAction::Acquire | RollbackAction::Renew) => {
                *lease = Some(LiveLease {
                    id,
                    peer: attempt.subject.daemon().ok_or_else(unexpected)?.clone(),
                    renew_at: self.adapters.clock.monotonic() + RENEW_INTERVAL,
                });
            }
            Ok(_) if kind == RollbackAction::Release => *lease = None,
            Err(error) if error.reason() == Some("lease_lost") => *lease = None,
            Err(error) if !current.withdrawn() && error.reason() != Some("not_idle") => {
                return Err(error);
            }
            _ => {}
        }
        if kind == RollbackAction::Seal && current.phase == RollbackPhase::Draining {
            self.adapters.clock.sleep(POLL).await;
        }
        Ok(())
    }

    async fn rollback_stop(
        &self,
        txn: &Txn,
        attempt: &RollbackAttempt,
        progress: &mut Progress<'_>,
    ) -> Result<(), GuiError> {
        self.require_rollback_target(txn).await?;
        let expected = attempt.subject.daemon().ok_or_else(unexpected)?;
        let uncertain = attempt.action() == Some(RollbackAction::Seal);
        let sample = self
            .observe_stop(
                StopRequest {
                    predecessor: Some(expected),
                    requested_ms: attempt.stop_requested_ms,
                    seal_accepted: attempt.seal_accepted,
                    allow_original_absent: uncertain,
                    allow_unsealed_original: !uncertain && !attempt.seal_accepted,
                    expected_version: Some(&txn.to),
                },
                || Ok(self.rollback_attempt(txn, &attempt.id)?.withdrawn()),
                progress,
            )
            .await?;
        let current = self.rollback_attempt(txn, &attempt.id)?;
        if current.pending != attempt.pending
            || !matches!(
                current.phase,
                RollbackPhase::Stopping | RollbackPhase::CancelAfterStop
            )
        {
            return Err(stale_rollback());
        }
        self.store.advance_rollback(txn, &current, |next| {
            next.pending = None;
            match &sample {
                StopObservation::Unsealed(peer) => {
                    next.phase = RollbackPhase::Draining;
                    next.subject = RollbackSubject::Serving(peer.clone());
                    next.seal_accepted = false;
                    next.stopped = false;
                }
                StopObservation::Steady(_, sealed) => {
                    next.stopped = true;
                    if next.withdrawn() {
                        retain_target(next, TargetRecovery::Cancelled);
                    } else {
                        next.phase = RollbackPhase::Fencing;
                        next.seal_accepted = *sealed;
                    }
                }
                StopObservation::CrashLoop => {
                    if next.withdrawn() {
                        retain_target(next, TargetRecovery::NotStarting);
                    } else {
                        next.phase = RollbackPhase::Fencing;
                        next.seal_accepted = false;
                    }
                }
            }
        })?;
        Ok(())
    }

    async fn rollback_disable(
        &self,
        txn: &Txn,
        attempt: &RollbackAttempt,
        progress: &mut Progress<'_>,
    ) -> Result<(), GuiError> {
        self.require_rollback_target(txn).await?;
        self.require_enabled().await?;
        let job = self.loaded().await?;
        if attempt.withdrawn() || job.pid.is_some() {
            self.store.advance_rollback(txn, attempt, |next| {
                if next.withdrawn() {
                    retain_target(next, TargetRecovery::Cancelled);
                } else {
                    next.phase = RollbackPhase::Draining;
                }
            })?;
            return Ok(());
        }
        if !self.adapters.daemon.quiescent()?
            || attempt.seal_accepted && job.last_exit != Some(LastExit::Clean)
        {
            return Err(not_quiescent());
        }
        self.check_rollback_snapshot(txn, &attempt.scope)?;
        self.verify_rollback_scope(&attempt.scope).await?;
        self.require_enabled().await?;
        progress(UpdateState::Stopping);
        let Some(admitted) = self.store.advance_rollback(txn, attempt, |next| {
            next.was_enabled = true;
            next.phase = RollbackPhase::Disabling;
            next.admit(RollbackAction::Disable);
        })?
        else {
            return Ok(());
        };
        match self.service(|service| service.disable(AGENT_LABEL)).await {
            Ok(()) => self.rollback_observe_disable(txn, &admitted).await,
            Err(error) if disable_settled(&error) => {
                self.settle_rollback(txn, &admitted, |next| {
                    // A pre-dispatch refusal cannot own a later disabled label.
                    next.owns_fence = !crate::service::pre_dispatch_error(&error);
                    retain_target(
                        next,
                        if next.withdrawn() {
                            TargetRecovery::Cancelled
                        } else {
                            TargetRecovery::DisableRefused
                        },
                    );
                })?;
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    async fn rollback_observe_disable(
        &self,
        txn: &Txn,
        attempt: &RollbackAttempt,
    ) -> Result<(), GuiError> {
        if !attempt.was_enabled || attempt.action() != Some(RollbackAction::Disable) {
            return Err(unexpected());
        }
        // Disable cannot unload a job. An unloaded or still-enabled sample
        // cannot settle this admission or grant authority to restore.
        self.loaded().await?;
        if !self.read_fence_state().await? {
            return Err(not_quiescent());
        }
        self.settle_rollback(txn, attempt, |next| {
            next.owns_fence = true;
            next.phase = RollbackPhase::Fenced;
        })?;
        Ok(())
    }

    async fn rollback_unload(
        &self,
        txn: &Txn,
        attempt: &RollbackAttempt,
        progress: &mut Progress<'_>,
    ) -> Result<(), GuiError> {
        if !attempt.owns_fence || !attempt.was_enabled || attempt.pending.is_some() {
            return Err(unexpected());
        }
        if attempt.withdrawn() {
            self.store.advance_rollback(txn, attempt, |next| {
                retain_target(next, TargetRecovery::Cancelled)
            })?;
            return Ok(());
        }
        self.require_rollback_target(txn).await?;
        self.verify_rollback_scope(&attempt.scope).await?;
        let checked = self.recheck_fence(attempt.seal_accepted).await;
        let stopped = match checked {
            Ok(Some(stopped)) => stopped,
            Ok(None) => {
                self.store.advance_rollback(txn, attempt, |next| {
                    next.phase = RollbackPhase::RollbackEnabling
                })?;
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let Some(admitted) = self.store.advance_rollback(txn, attempt, |next| {
            next.phase = RollbackPhase::Bootout;
            next.bootout_admitted = true;
            next.admit(RollbackAction::Bootout);
        })?
        else {
            return Ok(());
        };
        match self.unload(&stopped).await {
            Unload::Done => self.rollback_unloaded(txn, &admitted).await,
            Unload::Failed => {
                self.settle_rollback(txn, &admitted, |next| {
                    retain_target(next, TargetRecovery::BootoutFailed)
                })?;
                Ok(())
            }
            Unload::Uncertain => {
                fence_uncertain(progress);
                Err(not_quiescent())
            }
        }
    }

    async fn rollback_unloaded(
        &self,
        txn: &Txn,
        attempt: &RollbackAttempt,
    ) -> Result<(), GuiError> {
        if attempt.action() != Some(RollbackAction::Bootout)
            || !attempt.was_enabled
            || !attempt.owns_fence
            || !self.fenced_and_unloaded().await?
        {
            return Err(not_quiescent());
        }
        self.settle_rollback(txn, attempt, |next| {
            next.unloaded = true;
            next.phase = RollbackPhase::Restoring;
        })?;
        Ok(())
    }

    async fn rollback_exchange(
        &self,
        txn: &Txn,
        attempt: &RollbackAttempt,
        progress: &mut Progress<'_>,
    ) -> Result<(), GuiError> {
        if !attempt.unloaded
            || !attempt.owns_fence
            || !attempt.bootout_admitted
            || attempt.withdrawn()
            || !self.fenced_and_unloaded().await?
        {
            return Err(not_quiescent());
        }
        let bundle = self.paths.bundle.clone();
        let adapters = &self.adapters;
        let ops = adapters.bundles.clone();
        let service = adapters.service.clone();
        let daemon = adapters.daemon.clone();
        let host = adapters.host.clone();
        let saved = txn.clone();
        let attempt = attempt.clone();
        let store = TxnStore::new(self.paths.app_support.join("update.json"));
        progress(UpdateState::Installing);
        let result = blocking(move || {
            let check_fence = || {
                let (config, root) = host.rollback_scope()?;
                if config != attempt.scope.config_dir
                    || root != attempt.scope.data_root
                    || !service.print_disabled(AGENT_LABEL)?
                    || service.print(AGENT_LABEL)?.is_some()
                    || !daemon.quiescent()?
                {
                    return Err(not_quiescent());
                }
                Ok(())
            };
            check_fence()?;
            if let Some(evidence) = &attempt.exchange {
                if attempt.action() != Some(RollbackAction::Exchange) {
                    return Err(unexpected());
                }
                super::rollback::check(
                    &saved,
                    super::rollback::StoreEvidence::Down {
                        config_dir: &attempt.scope.config_dir,
                        data_root: &attempt.scope.data_root,
                    },
                )?;
                return super::rollback::verify_exchange(ops.as_ref(), &bundle, &saved, evidence)
                    .map(|()| None);
            }
            if attempt.pending.is_some() {
                return Err(unexpected());
            }
            let admitted = |evidence: &ExchangeEvidence| {
                store
                    .advance_rollback(&saved, &attempt, |next| {
                        next.exchange = Some(evidence.clone());
                        next.admit(RollbackAction::Exchange);
                    })?
                    .ok_or_else(stale_rollback)?;
                Ok(())
            };
            match super::rollback::exchange_fenced(
                ops.as_ref(),
                &bundle,
                &saved,
                &attempt.scope.config_dir,
                &attempt.scope.data_root,
                &check_fence,
                &admitted,
            ) {
                Ok(()) => {
                    let current = store.rollback(&saved)?.ok_or_else(stale_rollback)?;
                    let evidence = current.exchange.as_ref().ok_or_else(unexpected)?;
                    super::rollback::verify_exchange(ops.as_ref(), &bundle, &saved, evidence)?;
                    Ok(None)
                }
                Err(ExchangeError::NotActivated(error)) => {
                    // Compensate only when the retained signed target still
                    // matches the one selected for exchange.
                    let target = super::rollback::verified_target(ops.as_ref(), &bundle, &saved)?;
                    let current = store.rollback(&saved)?.ok_or_else(stale_rollback)?;
                    if current.id != attempt.id
                        || current
                            .exchange
                            .as_ref()
                            .is_some_and(|evidence| evidence.target != target)
                    {
                        return Err(error);
                    }
                    Ok(Some(error))
                }
                Err(ExchangeError::Uncertain(error)) => Err(error),
            }
        })
        .await;
        let refusal = result.inspect_err(|_| progress(UpdateState::RestoreFailed))?;
        let current = self.store.rollback(txn)?.ok_or_else(stale_rollback)?;
        if current.phase != RollbackPhase::Restoring || current.withdrawn() {
            return Err(stale_rollback());
        }
        if refusal.is_none()
            && (current.action() != Some(RollbackAction::Exchange) || current.exchange.is_none())
        {
            return Err(unexpected());
        }
        let changed = self
            .store
            .advance_rollback(txn, &current, |next| {
                next.pending = None;
                if refusal.is_some() {
                    retain_target(next, TargetRecovery::ExchangeRefused);
                } else {
                    next.phase = RollbackPhase::StartingPrevious;
                }
            })?
            .ok_or_else(stale_rollback)?;
        if let Some(evidence) = changed.exchange {
            let ops = self.adapters.bundles.clone();
            let bundle = self.paths.bundle.clone();
            blocking(move || {
                ops.discard_exchange(&bundle, &evidence, refusal.is_none());
                Ok(())
            })
            .await?;
        }
        Ok(())
    }

    /// Enable only a fence established by this attempt. An unloaded job is
    /// eligible only after this attempt verified its bootout.
    async fn rollback_enable(
        &self,
        txn: &Txn,
        attempt: &RollbackAttempt,
    ) -> Result<bool, GuiError> {
        self.verify_rollback_scope(&attempt.scope).await?;
        self.verify_start_job(attempt).await?;
        if !self.disabled().await? {
            if attempt.action() == Some(RollbackAction::Enable) {
                self.settle_rollback(txn, attempt, |_| {})?;
                return Ok(false);
            }
            return Ok(true);
        }
        if !attempt.was_enabled
            || !attempt.owns_fence
            || !matches!(attempt.action(), None | Some(RollbackAction::Enable))
        {
            return Err(agent_disabled());
        }
        let Some(admitted) = self
            .store
            .advance_rollback(txn, attempt, |next| next.admit(RollbackAction::Enable))?
        else {
            return Ok(false);
        };
        self.verify_start_job(&admitted).await?;
        self.service(|service| service.enable(AGENT_LABEL)).await?;
        self.require_enabled().await?;
        self.settle_rollback(txn, &admitted, |_| {})?;
        Ok(false)
    }

    async fn verify_start_job(&self, attempt: &RollbackAttempt) -> Result<Option<Job>, GuiError> {
        let job = self.job().await?;
        if job.is_none() && (!attempt.unloaded || !self.adapters.daemon.quiescent()?) {
            return Err(not_quiescent());
        }
        Ok(job)
    }

    async fn verify_exchanged_bundle(
        &self,
        expected: &super::bundle::VerifiedBundle,
    ) -> Result<(), GuiError> {
        let ops = self.adapters.bundles.clone();
        let bundle = self.paths.bundle.clone();
        let expected = expected.clone();
        blocking(move || {
            let installed = super::bundle::probe_bundle(ops.as_ref(), &bundle)
                .map_err(super::bundle::ProbeError::into_error)?;
            if installed == expected {
                Ok(())
            } else {
                Err(unexpected())
            }
        })
        .await
    }

    async fn rollback_start_target(
        &self,
        txn: &Txn,
        attempt: &RollbackAttempt,
        explicit: bool,
        progress: &mut Progress<'_>,
    ) -> Result<Option<InstallOutcome>, GuiError> {
        self.require_rollback_target(txn).await?;
        if self.daemon_version().await? != txn.to {
            return Err(unexpected());
        }
        if let Some(evidence) = &attempt.exchange {
            self.verify_exchanged_bundle(&evidence.target).await?;
        }
        let reason = attempt.target_recovery.ok_or_else(unexpected)?;
        let (outcome, state) = match reason {
            TargetRecovery::Cancelled => (InstallOutcome::Cancelled, UpdateState::Cancelled),
            TargetRecovery::NotStarting => (InstallOutcome::NotStarting, UpdateState::NotStarting),
            TargetRecovery::DisableRefused | TargetRecovery::ExchangeRefused => (
                InstallOutcome::Unchanged,
                UpdateState::InstallFailedUnchanged,
            ),
            TargetRecovery::BootoutFailed => {
                (InstallOutcome::BootoutFailed, UpdateState::BootoutFailed)
            }
        };
        if reason == TargetRecovery::NotStarting {
            self.require_enabled().await?;
        } else {
            if !self
                .rollback_start_job(txn, attempt, &txn.to, explicit, progress)
                .await?
            {
                return Ok(None);
            }
            self.require_rollback_target(txn).await?;
            if let Some(evidence) = &attempt.exchange {
                self.verify_exchanged_bundle(&evidence.target).await?;
            }
        }
        if !self.store.finish_rollback(txn, attempt, false)? {
            return Ok(None);
        }
        progress(state);
        Ok(Some(outcome))
    }

    async fn rollback_start_previous(
        &self,
        txn: &Txn,
        attempt: &RollbackAttempt,
        explicit: bool,
        progress: &mut Progress<'_>,
    ) -> Result<Option<InstallOutcome>, GuiError> {
        let evidence = attempt.exchange.as_ref().ok_or_else(unexpected)?;
        self.require_previous(txn).await?;
        if self.daemon_version().await? != txn.from {
            return Err(unexpected());
        }
        self.verify_exchanged_bundle(&evidence.previous).await?;
        if attempt.phase == RollbackPhase::StartingPrevious {
            if self.job().await?.is_none() {
                self.check_rollback_snapshot(txn, &attempt.scope)?;
            }
            match self
                .rollback_start_job(txn, attempt, &txn.from, explicit, progress)
                .await
            {
                Ok(true) => {}
                Ok(false) => return Ok(None),
                // Codex l3r2 #2a: the previous bundle is installed and this
                // attempt's launch was stopped (a frozen CLI's bootout)
                // before readiness. A shipped restored app bootstraps an
                // absent job at `StartingPrevious` (v0.3.6 install.rs:1728,
                // v0.3.4/v0.3.5 install.rs:1709), so the outgoing app
                // closes the attempt with the stop kept, as for a verified
                // handoff.
                Err(error)
                    if error.reason() == Some("cli_stopped")
                        && self.paths.app_version != txn.from
                        && self.hands_off_to_shipped(txn) =>
                {
                    self.require_app_version(&txn.to)?;
                    self.verify_exchanged_bundle(&evidence.previous).await?;
                    let current = self.store.rollback(txn)?.ok_or_else(unexpected)?;
                    self.note_external_stop().await;
                    if !self.close_shipped_handoff(txn, &current).await? {
                        return Ok(None);
                    }
                    progress(UpdateState::Restored {
                        from: txn.from.clone(),
                    });
                    return Ok(Some(InstallOutcome::Restored));
                }
                Err(error) => return Err(error),
            }
            self.verify_exchanged_bundle(&evidence.previous).await?;
            self.store
                .advance_rollback(txn, attempt, |next| next.phase = RollbackPhase::Relaunching)?;
            return Ok(None);
        }

        if self.paths.app_version != txn.from {
            self.require_app_version(&txn.to)?;
            // Codex l3r1 #4: a restored app released before
            // STOP_AWARE_HANDOFF restarts an unloaded job it finds at
            // `Relaunching` (v0.3.6 install.rs:3650) or waits it out
            // (v0.3.4/v0.3.5 install.rs:3606). For those, close the verified
            // handoff here, with the previous bundle's stamp in the format
            // they honor: with no transaction they leave a stopped daemon
            // stopped (v0.3.6 registration.rs:70-83; v0.3.5 has no
            // recovery). A later app keeps `Relaunching` and its own
            // stop-aware wait. Codex l3r2 #2b: a stamp v0.3.6 needs and
            // cannot get fails the rollback here, before any relaunch.
            if self.hands_off_to_shipped(txn) && !self.close_shipped_handoff(txn, attempt).await? {
                return Ok(None);
            }
            progress(UpdateState::Relaunching);
        } else {
            self.require_enabled().await?;
            let predecessor = attempt.subject.daemon().or(txn.from_daemon.as_ref());
            // Codex l2r3 #3: the handoff was recorded once the previous
            // daemon was verified running; an unloaded job now is a stop
            // (a frozen CLI's), never healed. The restored bundle stands:
            // the rollback closes with the stop kept for the supervisor,
            // and Start restarts it.
            match self
                .wait_ready_seen(&txn.from, predecessor, None, true, None, true, progress)
                .await
            {
                Ok(()) => {}
                Err(error) if error.reason() == Some("cli_stopped") => {
                    self.verify_exchanged_bundle(&evidence.previous).await?;
                    self.note_external_stop().await;
                    if !self.store.finish_rollback(txn, attempt, true)? {
                        return Ok(None);
                    }
                    progress(UpdateState::Restored {
                        from: txn.from.clone(),
                    });
                    return Ok(Some(InstallOutcome::Restored));
                }
                Err(error) => return Err(error),
            }
            self.verify_exchanged_bundle(&evidence.previous).await?;
            if !self.store.finish_rollback(txn, attempt, true)? {
                return Ok(None);
            }
            progress(UpdateState::Restored {
                from: txn.from.clone(),
            });
        }
        Ok(Some(InstallOutcome::Restored))
    }

    /// The restored app is a release before `STOP_AWARE_HANDOFF`, so the
    /// outgoing app closes the rollback for it (Codex l3r1 #4, l3r2 #2).
    fn hands_off_to_shipped(&self, txn: &Txn) -> bool {
        #[cfg(test)]
        if HOLD_HANDOFF.with(std::cell::Cell::get) {
            return false;
        }
        !matches!(
            release_cmp(&txn.from, STOP_AWARE_HANDOFF),
            Some(Ordering::Equal | Ordering::Greater)
        )
    }

    /// Close `attempt` and its transaction for a shipped restored app, with
    /// the previous bundle's registration stamp in the format v0.3.6 reads
    /// (format 0; this version's reader ignores it). With no transaction
    /// v0.3.6 leaves a stopped daemon stopped when the stamp matches
    /// (v0.3.6 registration.rs:70-83) and v0.3.4/v0.3.5 do nothing
    /// (v0.3.5 update/mod.rs:730-735). `Ok(false)`: the attempt changed.
    ///
    /// Codex l3r2 #2b: v0.3.4/v0.3.5 never read the stamp, so their
    /// transaction closes without one. For a stamp reader (v0.3.6) no stamp
    /// means it reverses a frozen stop whether the transaction is left
    /// (`Relaunching`: v0.3.6 install.rs:3650) or closed (no stamp:
    /// v0.3.6 registration.rs:219), so the attempt stays and the rollback
    /// fails here with an error the user can act on: nothing is relaunched.
    async fn close_shipped_handoff(
        &self,
        txn: &Txn,
        attempt: &RollbackAttempt,
    ) -> Result<bool, GuiError> {
        let cdhash = {
            let host = self.adapters.host.clone();
            blocking(move || Ok(host.daemon_cdhash())).await?
        };
        let update_json = self.paths.app_support.join("update.json");
        if let Err(error) =
            super::registration::write_handoff_stamp(&update_json, &txn.from, cdhash)
            && reads_handoff_stamp(&txn.from)
        {
            return Err(handoff_unrecorded(&txn.from, &error));
        }
        self.store.finish_rollback(txn, attempt, true)
    }

    /// Select the same plain kickstart or bootstrap used by forward recovery.
    /// Keep the admission until there is verified readiness on the saved bundle.
    async fn rollback_start_job(
        &self,
        txn: &Txn,
        attempt: &RollbackAttempt,
        version: &str,
        explicit: bool,
        progress: &mut Progress<'_>,
    ) -> Result<bool, GuiError> {
        if !self.rollback_enable(txn, attempt).await? {
            return Ok(false);
        }
        self.require_enabled().await?;
        let job = self.verify_start_job(attempt).await?;
        let prior_launch = attempt.action();
        // Codex l2r2 #4: this attempt's bootstrap may have landed (it was
        // dispatched and not known to have failed) and the job is gone:
        // someone stopped it (a 0.3.4–0.3.6 CLI records no intent).
        // Startup reconciliation leaves it down; the user's Roll Back
        // starts it. Codex l3r1 #5a: a settled bootstrap (no admission
        // left) keeps the saved launch too, and is honored on its own.
        if !explicit
            && job.is_none()
            && matches!(prior_launch, None | Some(RollbackAction::Bootstrap))
            && attempt.launch_dispatched
        {
            progress(UpdateState::DaemonFailed {
                reason: "cli_stopped".into(),
            });
            return Err(super::registration::cli_stopped());
        }
        let action = match &job {
            Some(job) if job.pid.is_some() => None,
            // The prior bootstrap registered the job. Wait for the daemon
            // without submitting a second start against that admission.
            Some(_) if prior_launch == Some(RollbackAction::Bootstrap) => None,
            Some(_) => Some(RollbackAction::Kickstart),
            None => Some(RollbackAction::Bootstrap),
        };
        if prior_launch.is_some()
            && !matches!(
                prior_launch,
                Some(RollbackAction::Bootstrap | RollbackAction::Kickstart)
            )
        {
            return Err(unexpected());
        }
        let admitted = if let Some(action) = action {
            if prior_launch.is_some_and(|pending| pending != action)
                || !self.adapters.daemon.quiescent()?
            {
                return Err(not_quiescent());
            }
            progress(UpdateState::StartingDaemon);
            // The dispatch is saved with the admission, before the call.
            let Some(admitted) = self.store.advance_rollback(txn, attempt, |next| {
                next.start_requested_ms = Some(unix_millis(self.adapters.clock.now()));
                next.admit(action);
                next.launch_dispatched = action == RollbackAction::Bootstrap;
            })?
            else {
                return Ok(false);
            };
            self.require_enabled().await?;
            let job = self.verify_start_job(&admitted).await?;
            match (action, job) {
                (_, Some(job)) if job.pid.is_some() => {}
                (RollbackAction::Kickstart, Some(_)) if self.adapters.daemon.quiescent()? => {
                    self.kickstart().await?
                }
                (RollbackAction::Bootstrap, None) if self.adapters.daemon.quiescent()? => {
                    if let Err((error, landing)) = self.bootstrap_landing().await {
                        // Known not to have landed: a later reconcile may
                        // start it again.
                        if landing == Landing::NotLanded {
                            let _ = self.store.advance_rollback(txn, &admitted, |next| {
                                next.launch_dispatched = false;
                            });
                        }
                        return Err(error);
                    }
                }
                _ => return Err(not_quiescent()),
            }
            Some(admitted)
        } else {
            prior_launch.map(|_| attempt.clone())
        };

        let previous_bundle = version == txn.from;
        let predecessor = if previous_bundle {
            attempt.subject.daemon().or(txn.from_daemon.as_ref())
        } else if attempt.stopped || admitted.is_some() {
            attempt.subject.daemon()
        } else {
            None
        };
        // Codex l2r3 #3: the job was verified loaded above or this attempt
        // dispatched its start: unloaded from the first read on is a stop.
        self.wait_ready_seen(version, predecessor, None, true, None, true, progress)
            .await?;
        if let Some(admitted) = admitted {
            // Codex l3r1 #5a: the verified previous daemon's settlement
            // records the handoff in the same write, so no state with the
            // launch settled is left at `StartingPrevious` for a later
            // pass to bootstrap again.
            let handoff = admitted.phase == RollbackPhase::StartingPrevious;
            if handoff {
                let evidence = admitted.exchange.as_ref().ok_or_else(unexpected)?;
                self.verify_exchanged_bundle(&evidence.previous).await?;
            }
            self.settle_rollback(txn, &admitted, |next| {
                if handoff {
                    next.phase = RollbackPhase::Relaunching;
                }
            })?;
            return Ok(false);
        }
        Ok(true)
    }

    /// Run at startup before checking for update eligibility.
    pub async fn reconcile(
        &self,
        progress: &mut Progress<'_>,
    ) -> Result<Option<InstallOutcome>, GuiError> {
        let _guard = self.hold()?;
        let _cancel = CancelScope(self);
        let Some(mut txn) = self.store.load()? else {
            return Ok(None);
        };
        if self.store.rollback(&txn)?.is_some() {
            let host = self.adapters.host.clone();
            let (config, root) = blocking(move || host.rollback_scope()).await?;
            return self
                .resume_rollback(&txn, &self.rollback_scope(&config, &root), false, progress)
                .await
                .map(Some);
        }
        let phase = Phase::parse(&txn.phase).ok_or_else(|| {
            problem(
                Code::InvalidInput,
                "update_phase_unknown",
                format!("Unrecognized update transaction phase: {}", txn.phase),
            )
        })?;
        if txn.program != self.program
            || release_cmp(&txn.to, &txn.from) != Some(Ordering::Greater)
            || txn.rollback_zip != self.rollback_zip(&txn.from)
        {
            return Err(unexpected());
        }
        self.validate().await?;
        progress(UpdateState::Reconciling);
        if let Some(outcome) = self.outside_swap(&txn, phase, progress).await? {
            return Ok(Some(outcome));
        }

        let outcome = match phase {
            Phase::Holding | Phase::Installing if self.store.install_details(&txn)?.hot => {
                self.recover_hold(&mut txn, progress).await?
            }
            // Only a hot swap writes `holding`.
            Phase::Holding => return Err(unexpected()),
            Phase::Draining => {
                self.resume_old(
                    &txn,
                    InstallOutcome::Interrupted {
                        from: txn.from.clone(),
                    },
                    progress,
                )
                .await?
            }
            Phase::Stopping | Phase::CancelAfterStop => {
                let cancelled = phase == Phase::CancelAfterStop;
                self.set_cancel(CancelMode::SealedStop, cancelled);
                match self.wait_stopped(&txn, true, cancelled, progress).await? {
                    Stopped::Steady {
                        cancelled: true, ..
                    } => self.cancel_stopped(&txn, progress).await?,
                    Stopped::Steady { .. } | Stopped::CrashLoop(false) => {
                        self.resume_old(
                            &txn,
                            InstallOutcome::Interrupted {
                                from: txn.from.clone(),
                            },
                            progress,
                        )
                        .await?
                    }
                    Stopped::Respawned(daemon, cancelled) => {
                        self.finish_respawn(&txn, &daemon, cancelled, progress)
                            .await?
                    }
                    Stopped::CrashLoop(true) => self.not_starting(&txn, progress).await?,
                }
            }
            Phase::Disabling | Phase::Fencing => {
                self.resume_fencing(&mut txn, phase, progress).await?
            }
            Phase::Bootout => {
                // The old process cannot attest to the launchctl exit status.
                // Resume by waiting for explicit unload, never replay bootout.
                let timeout = self
                    .job()
                    .await
                    .ok()
                    .flatten()
                    .and_then(|job| job.exit_timeout);
                match self.wait_unloaded(timeout, false).await {
                    Unload::Done => self.unwind(&mut txn, progress).await?,
                    Unload::Failed | Unload::Uncertain => fence_uncertain(progress),
                }
            }
            Phase::Installing => match self.inspect_for_recovery(&txn, progress).await? {
                Installed::Target => self.start_new(&mut txn, false, progress).await?,
                Installed::Previous => self.unwind(&mut txn, progress).await?,
                Installed::Invalid => self.restore(&mut txn, progress).await?,
            },
            Phase::Restoring => self.restore(&mut txn, progress).await?,
            Phase::StartingDaemon
            | Phase::Relaunching
            | Phase::WaitingDaemon
            | Phase::WaitingPermission => self.start_new(&mut txn, false, progress).await?,
            Phase::Interrupted => {
                self.finish_old(
                    &txn,
                    InstallOutcome::Interrupted {
                        from: txn.from.clone(),
                    },
                    progress,
                )
                .await?
            }
            Phase::Unchanged => {
                self.finish_old(&txn, InstallOutcome::Unchanged, progress)
                    .await?
            }
            Phase::Restored => {
                self.finish_old(&txn, InstallOutcome::Restored, progress)
                    .await?
            }
            Phase::BootoutFailed => self.finish_bootout_failure(&txn, progress).await?,
        };
        Ok(Some(outcome))
    }

    /// A transaction left behind by an app that was replaced from outside
    /// (for example `brew upgrade --cask`, whose `uninstall quit:` ends the
    /// old app mid-drain) while nothing of the transaction was still in
    /// flight.
    /// Only the old app could resume it (`require_previous_app`), so it
    /// would block every later update and restart. Closed here when all of
    /// the following hold; any probe error means "not provably a swap" and
    /// the normal dispatch runs:
    ///
    /// - the phase is pre-install: `draining`, `stopping`,
    ///   `cancel_after_stop` or `fencing` (journaled before every seal,
    ///   disable and bootout, so `draining` means no unanswered seal);
    /// - the running app is newer than `txn.from`, and the installed bundle
    ///   (codesign valid) and its daemon report the running app's version
    ///   (also when that is newer than `txn.to`);
    /// - no daemon move or re-registration is journaled;
    /// - the label is enabled (in `fencing`: disabled by this transaction
    ///   is restored first);
    /// - launchd's job answers from its own pid with no drain lease. In
    ///   `stopping`, `cancel_after_stop` and `fencing` it must still be the
    ///   `from` build. An unsealed lease is waited out (its TTL), never
    ///   released: the transaction does not journal its lease ID.
    ///
    /// Nothing is stopped, started or released: the daemon keeps serving
    /// and the usual Restart daemon prompt moves it to the new build.
    async fn outside_swap(
        &self,
        txn: &Txn,
        phase: Phase,
        progress: &mut Progress<'_>,
    ) -> Result<Option<InstallOutcome>, GuiError> {
        let strict = match phase {
            Phase::Draining => false,
            Phase::Stopping | Phase::CancelAfterStop | Phase::Fencing => true,
            _ => return Ok(None),
        };
        let Some(running) = self.swapped_version(txn).await else {
            return Ok(None);
        };
        let clock = &self.adapters.clock;
        let began = clock.monotonic();
        let budget = Duration::from_secs(LEASE_TTL_S.into()) + NO_PID_GAP;
        loop {
            match self.swap_sample(txn, phase, strict).await {
                SwapSample::Clear => break,
                SwapSample::LeasePending if clock.monotonic() - began < budget => {
                    clock.sleep(POLL).await;
                }
                SwapSample::LeasePending | SwapSample::No => return Ok(None),
            }
        }
        if phase == Phase::Fencing {
            self.restore_enabled(txn).await?;
        }
        self.finish(
            txn,
            InstallOutcome::ExternallyUpdated {
                from: txn.from.clone(),
                to: running,
            },
            progress,
        )
        .map(Some)
    }

    /// The running app's version when it is newer than `txn.from` and the
    /// installed bundle and its daemon agree with it, with no daemon move or
    /// re-registration journaled.
    async fn swapped_version(&self, txn: &Txn) -> Option<String> {
        let running = self.paths.app_version.clone();
        if txn.program != self.program
            || release_cmp(&running, &txn.from) != Some(Ordering::Greater)
        {
            return None;
        }
        let document = self.store.document().ok()?;
        if journal_present(&document, "move")
            || journal_present(&document, super::reregister_journal::KEY)
        {
            return None;
        }
        let path = self.paths.bundle.clone();
        let bundles = self.adapters.bundles.clone();
        let info = blocking(move || inspect_bundle(bundles.as_ref(), &path))
            .await
            .ok()
            .flatten()?;
        if info.version != running || self.daemon_version().await.ok()? != running {
            return None;
        }
        Some(running)
    }

    async fn swap_sample(&self, txn: &Txn, phase: Phase, strict: bool) -> SwapSample {
        match self.disabled().await {
            Ok(false) => {}
            Ok(true) if phase == Phase::Fencing && txn.was_enabled == Some(true) => {}
            _ => return SwapSample::No,
        }
        let Ok(Some(job)) = self.job().await else {
            return SwapSample::No;
        };
        let Ok(status) = self.adapters.daemon.status().await else {
            return SwapSample::No;
        };
        let Ok(peer) = identity(&status) else {
            return SwapSample::No;
        };
        if job.pid != Some(peer.pid)
            || require_drain(&status).is_err()
            || (strict && peer.version != txn.from)
        {
            return SwapSample::No;
        }
        match drain_observation(&status) {
            Some(DrainObservation::Absent) => SwapSample::Clear,
            Some(DrainObservation::Unsealed(_)) => SwapSample::LeasePending,
            _ => SwapSample::No,
        }
    }

    /// The Discard stale update offer for `update_state`: present when
    /// [`Self::discard_check`] passes without the lock-only checks.
    pub(crate) async fn discard_offer(&self, txn: &Txn) -> Option<Value> {
        self.discard_check(txn, false).await.ok()?;
        Some(json!({"from": txn.from, "to": txn.to, "running": self.paths.app_version}))
    }

    /// Discard stale update: clear a transaction this app can neither
    /// finish nor roll back, when nothing of it is in flight on the daemon
    /// side. Removes only the `txn` record; the daemon, its job, the label
    /// and the rollback zip are left alone.
    pub(crate) async fn discard_stale(&self) -> Result<(), GuiError> {
        let _guard = self.hold()?;
        let Some(txn) = self.store.load()? else {
            return Ok(());
        };
        self.discard_check(&txn, true).await?;
        self.store.clear(&txn)
    }

    async fn discard_check(&self, txn: &Txn, under_lock: bool) -> Result<(), GuiError> {
        let app = &self.paths.app_version;
        let Some(phase) = Phase::parse(&txn.phase) else {
            return Err(discard_blocked("phase"));
        };
        // This app can still finish (or roll back) its own update.
        let finishable = app == &txn.to
            && matches!(
                phase,
                Phase::Holding
                    | Phase::Installing
                    | Phase::Restoring
                    | Phase::StartingDaemon
                    | Phase::Relaunching
                    | Phase::WaitingDaemon
                    | Phase::WaitingPermission
            );
        if txn.program != self.program
            || release_cmp(app, &txn.from) != Some(Ordering::Greater)
            || finishable
        {
            return Err(discard_blocked("not_stale"));
        }
        if matches!(phase, Phase::Disabling | Phase::Bootout) {
            return Err(discard_blocked("phase"));
        }
        self.validate().await?;
        if self.store.rollback(txn)?.is_some() {
            return Err(discard_blocked("rollback"));
        }
        let document = self.store.document()?;
        if journal_present(&document, "move") {
            return Err(discard_blocked("move"));
        }
        if journal_present(&document, super::reregister_journal::KEY) {
            return Err(discard_blocked("reregister"));
        }
        if self.disabled().await? {
            return Err(discard_blocked("label_disabled"));
        }
        let Some(job) = self.job().await? else {
            return Err(discard_blocked("job_unloaded"));
        };
        let status = match self.adapters.daemon.status().await {
            Ok(status) => status,
            Err(_) => return Err(discard_blocked("daemon_down")),
        };
        let Some(pid) = job.pid else {
            return Err(discard_blocked("daemon_down"));
        };
        if identity(&status).ok().map(|peer| peer.pid) != Some(pid) {
            return Err(discard_blocked("daemon_identity"));
        }
        if !matches!(drain_observation(&status), Some(DrainObservation::Absent)) {
            return Err(discard_blocked("draining"));
        }
        if under_lock {
            let path = self.paths.bundle.clone();
            let bundles = self.adapters.bundles.clone();
            let info = blocking(move || inspect_bundle(bundles.as_ref(), &path)).await?;
            if info.is_none_or(|info| &info.version != app) {
                return Err(discard_blocked("bundle"));
            }
        }
        Ok(())
    }

    fn cancel_state(&self) -> MutexGuard<'_, Cancel> {
        self.cancel.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn set_cancel(&self, mode: CancelMode, requested: bool) {
        *self.cancel_state() = Cancel { mode, requested };
    }

    fn close_cancel(&self) -> bool {
        let mut cancel = self.cancel_state();
        let requested = cancel.requested;
        *cancel = Cancel::default();
        requested
    }

    fn phase(&self, txn: &mut Txn, phase: Phase) -> Result<(), GuiError> {
        txn.phase = phase.name().into();
        self.store.save(txn)
    }

    fn install_phase(
        &self,
        txn: &mut Txn,
        phase: Phase,
        edit: impl FnOnce(&mut InstallDetails),
    ) -> Result<(), GuiError> {
        self.store.edit_install(txn, Some(phase.name()), edit)?;
        txn.phase = phase.name().into();
        Ok(())
    }

    fn rollback_zip(&self, version: &str) -> PathBuf {
        self.paths
            .app_support
            .join("previous")
            .join(format!("GIT-STRATA-{version}.zip"))
    }

    async fn validate(&self) -> Result<(), GuiError> {
        let host = self.adapters.host.clone();
        let bundle = self.paths.bundle.clone();
        let plist = self.paths.plist.clone();
        let program = self.program.clone();
        blocking(move || host.validate(&bundle, &plist, &program)).await
    }

    async fn service<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&dyn ServiceManager) -> Result<T, GuiError> + Send + 'static,
    ) -> Result<T, GuiError> {
        let service = self.adapters.service.clone();
        blocking(move || operation(service.as_ref())).await
    }

    async fn job(&self) -> Result<Option<Job>, GuiError> {
        self.service(|service| service.print(AGENT_LABEL))
            .await?
            .map(|dump| {
                let job = Job::parse(&dump, &self.paths.plist, &self.program)?;
                self.adapters.host.verify_loaded_policy(&dump)?;
                Ok(job)
            })
            .transpose()
    }

    async fn loaded(&self) -> Result<Job, GuiError> {
        self.job().await?.ok_or_else(|| {
            problem(
                Code::InvalidInput,
                "update_agent_unloaded",
                "The bundled daemon is no longer loaded",
            )
        })
    }

    async fn disabled(&self) -> Result<bool, GuiError> {
        self.service(|service| service.print_disabled(AGENT_LABEL))
            .await
    }

    async fn daemon_version(&self) -> Result<String, GuiError> {
        let host = self.adapters.host.clone();
        blocking(move || host.daemon_version()).await
    }

    async fn eligible(&self) -> Result<Eligible, GuiError> {
        if self.disabled().await? {
            return Err(agent_disabled());
        }
        let mut job = self.loaded().await?;
        if job.pid.is_none() {
            if !self.adapters.daemon.quiescent()? {
                return Err(not_quiescent());
            }
            self.adapters.clock.sleep(NO_PID_GAP).await;
            job = self.loaded().await?;
            if job.pid.is_none() {
                if !self.adapters.daemon.quiescent()? {
                    return Err(not_quiescent());
                }
                // A stopped bundle must still be safe to bootstrap on failure.
                let bundled = self.daemon_version().await?;
                self.check_preconditions(None, &bundled).await?;
                if bundled != self.paths.app_version {
                    return Err(unexpected());
                }
                return Ok(Eligible::NotServing);
            }
        }
        let status = self.adapters.daemon.status().await?;
        let daemon = identity(&status)?;
        if job.pid != Some(daemon.pid) {
            return Err(daemon_identity());
        }
        require_drain(&status)?;
        let bundled = self.daemon_version().await?;
        self.check_preconditions(Some(&daemon.version), &bundled)
            .await?;
        match release_cmp(&bundled, &daemon.version) {
            Some(Ordering::Equal) if daemon.version == self.paths.app_version => {}
            Some(Ordering::Greater) => {
                return Err(problem(
                    Code::InvalidInput,
                    "daemon_restart_required",
                    "Restart the daemon first",
                ));
            }
            Some(Ordering::Equal | Ordering::Less) | None => {
                return Err(problem(
                    Code::InvalidInput,
                    "daemon_bundle_version",
                    "Install a matching or newer GIT STRATA first",
                ));
            }
        }
        if self.disabled().await? {
            return Err(agent_disabled());
        }
        let schema = store_schema(&status);
        Ok(Eligible::Serving(daemon, schema))
    }

    async fn check_preconditions(
        &self,
        running: Option<&str>,
        bundled: &str,
    ) -> Result<(), GuiError> {
        let host = self.adapters.host.clone();
        let running = running.map(str::to_owned);
        let bundled = bundled.to_owned();
        blocking(move || host.check_preconditions(running.as_deref(), &bundled)).await
    }

    fn observed_schema(&self, eligible: &Eligible) -> Option<u32> {
        match eligible {
            Eligible::Serving(_, schema) => *schema,
            Eligible::NotServing => self.adapters.daemon.retained_store_schema(),
        }
    }

    async fn eligible_for_target(
        &self,
        target: &BundleInfo,
        acknowledged: &mut Option<u32>,
    ) -> Result<Eligible, GuiError> {
        loop {
            let eligible = self.eligible().await?;
            let schema = self.observed_schema(&eligible);
            if !self
                .confirm_observed_schema(target, acknowledged, schema)
                .await?
            {
                return Ok(eligible);
            }
            // Confirming can take long enough for the observed daemon to change again.
        }
    }

    /// True when we had to wait for a fresh acknowledgement.
    async fn confirm_observed_schema(
        &self,
        target: &BundleInfo,
        acknowledged: &mut Option<u32>,
        schema: Option<u32>,
    ) -> Result<bool, GuiError> {
        if schema.is_some_and(|live| live > target.store_schema) {
            return Err(schema_older());
        }
        if schema == *acknowledged || schema.is_some_and(|current| current >= target.store_schema) {
            return Ok(false);
        }
        if !self.adapters.host.confirm_schema(schema, target).await? {
            return Err(problem(
                Code::NotConfirmed,
                "update_schema_not_confirmed",
                "The current store schema was not confirmed for this update",
            ));
        }
        *acknowledged = schema;
        Ok(true)
    }

    /// A lost seal reply is handled by inspecting the job and lease before
    /// draining again, since a second seal could otherwise target a respawn.
    /// `hot` seals `hold` and journals `holding` (with `details.hot`) before
    /// the seal is sent; otherwise it seals `stop` as before.
    async fn drain_and_seal(
        &self,
        txn: &mut Txn,
        hot: bool,
        progress: &mut Progress<'_>,
    ) -> Result<Seal, GuiError> {
        let mut prepared = false;
        let ours = self.store.id(txn).ok();
        let result = self
            .drain_and_seal_inner(txn, hot, progress, &mut prepared)
            .await;
        // A sealed daemon ends the soft phase itself (stop exits; a hold
        // keeps a lease that yields anyway); an uncertain seal is left alone.
        // Otherwise end it now; its 120 s TTL covers a crash. Codex l2r1 #8:
        // only while this flow still owns the update. `prepare:false` carries
        // no owner, so after a take-back refusal (another transaction, or
        // none) it would end a successor's soft phase; the TTL covers ours.
        let still_ours = || {
            result
                .as_ref()
                .err()
                .is_none_or(|e| e.reason() != Some("update_owner_changed"))
                && ours.is_some()
                && self.store.id(txn).ok() == ours
        };
        if prepared && matches!(result, Ok(Seal::Cancelled) | Err(_)) && still_ours() {
            let _ = self
                .adapters
                .daemon
                .drain(DrainAction::Prepare { on: false })
                .await;
        }
        result
    }

    /// Soft phase: with `daemon.drain_prepare`, ask background passes to
    /// yield while writes still run, and wait (no lease, nothing fenced)
    /// for the daemon's seal check to go idle. There is no time limit: a
    /// push or a Touch ID prompt is waited for as long as it takes, and the
    /// dialog shows what it is and how long the wait has been (`waited`
    /// counts from `since`, the start of the whole drain). Cancel ends it.
    /// Then the lease and seal below run; they normally seal at once.
    /// Returns whether the daemon has the soft phase at all.
    async fn soft_phase(
        &self,
        predecessor: &DaemonIdentity,
        since: std::time::Instant,
        progress: &mut Progress<'_>,
        prepared: &mut bool,
    ) -> Result<bool, GuiError> {
        let daemon = &self.adapters.daemon;
        let clock = &self.adapters.clock;
        let (_, status) = self.verified_drain_status().await?;
        if !strata_client::has_feature(&status, strata_client::DRAIN_PREPARE_FEATURE) {
            return Ok(false);
        }
        if drain_observation(&status) != Some(DrainObservation::Absent) {
            return Ok(true);
        }
        let mut renew_at = clock.monotonic();
        loop {
            if self.cancel_state().requested {
                return Ok(true);
            }
            let now = clock.monotonic();
            if now >= renew_at {
                daemon.drain(DrainAction::Prepare { on: true }).await?;
                *prepared = true;
                renew_at = now + RENEW_INTERVAL;
            }
            let (peer, status) = self.verified_drain_status().await?;
            if peer != *predecessor {
                return Err(daemon_identity());
            }
            if report_draining(&status, now.duration_since(since), progress) {
                return Ok(true);
            }
            // The wait has no limit: hold the lifecycle lock only around
            // steps, never across the sleep (the Draining txn owns the daemon).
            let ticket = self.let_go()?;
            clock.sleep(POLL).await;
            self.take_back(ticket).await?;
        }
    }

    async fn drain_and_seal_inner(
        &self,
        txn: &mut Txn,
        hot: bool,
        progress: &mut Progress<'_>,
        prepared: &mut bool,
    ) -> Result<Seal, GuiError> {
        let daemon = &self.adapters.daemon;
        let clock = &self.adapters.clock;
        let predecessor = txn.from_daemon.as_ref().ok_or_else(unexpected)?.clone();
        self.phase(txn, Phase::Draining)?;
        self.set_cancel(CancelMode::Drain, false);
        let since = clock.monotonic();
        let soft = self
            .soft_phase(&predecessor, since, progress, prepared)
            .await?;
        let mut lease: Option<LiveLease> = None;
        // When this install took the lease it holds now (not a renewal).
        let mut taken_at: Option<std::time::Instant> = None;
        loop {
            if self.cancel_state().requested {
                self.close_cancel();
                if let Some(live) = lease.as_ref()
                    && let Err(error) = daemon
                        .drain(DrainAction::Release { lease_id: &live.id })
                        .await
                    && error.reason() != Some("lease_lost")
                {
                    return Err(error);
                }
                self.require_previous(txn).await?;
                return Ok(Seal::Cancelled);
            }

            let (peer, status) = self.verified_drain_status().await?;
            if peer != predecessor {
                return Err(daemon_identity());
            }
            let observation = drain_observation(&status).ok_or_else(invalid_drain_status)?;
            if observation == DrainObservation::Absent {
                lease = None;
            }
            let now = clock.monotonic();
            let idle =
                lease.is_some() && report_draining(&status, now.duration_since(since), progress);
            // Work that outlasts a short lease (admitted just before it) is
            // waited for without the fence: let go and go back to the soft phase.
            if soft
                && !idle
                && let (Some(live), Some(at)) = (lease.as_ref(), taken_at)
                && now.duration_since(at) >= LEASE_PATIENCE
            {
                if self.cancel_state().requested {
                    continue;
                }
                match daemon
                    .drain(DrainAction::Release { lease_id: &live.id })
                    .await
                {
                    Ok(_) => {}
                    Err(error) if error.reason() == Some("lease_lost") => {}
                    Err(error) => return Err(error),
                }
                lease = None;
                taken_at = None;
                self.soft_phase(&predecessor, since, progress, prepared)
                    .await?;
                continue;
            }
            let step = next_drain_step(observation, lease.as_ref(), idle, now)?;
            let id = lease.as_ref().map(|live| live.id.as_str());
            let Some(action) = step.action(&predecessor, id)? else {
                clock.sleep(POLL).await;
                continue;
            };

            if matches!(step, DrainStep::Seal) {
                let action = match (hot, action) {
                    (true, DrainAction::SealStop { lease_id }) => {
                        DrainAction::SealHold { lease_id }
                    }
                    (_, action) => action,
                };
                {
                    let mut cancel = self.cancel_state();
                    if cancel.requested {
                        continue;
                    }
                    if hot {
                        // Written before the seal: a crash finds the hold.
                        self.install_phase(txn, Phase::Holding, |details| {
                            details.hot = true;
                        })?;
                    } else {
                        self.install_phase(txn, Phase::Stopping, |details| {
                            details.stop_requested_ms = Some(unix_millis(clock.now()));
                        })?;
                    }
                    cancel.mode = CancelMode::SealedStop;
                }
                match daemon.drain(action).await {
                    Ok(_) if hot => return Ok(Seal::Held),
                    Ok(_) => return Ok(Seal::Accepted),
                    Err(error) if matches!(error.reason(), Some("not_idle" | "lease_lost")) => {
                        let mut cancel = self.cancel_state();
                        if error.reason() == Some("lease_lost") {
                            lease = None;
                        } else if let Some(live) = &mut lease {
                            live.renew_at = clock.monotonic();
                        }
                        if !cancel.requested {
                            // Back to draining: the hold flag must not outlive a refused seal.
                            self.install_phase(txn, Phase::Draining, |details| {
                                details.hot = false;
                            })?;
                            cancel.mode = CancelMode::Drain;
                        }
                    }
                    Err(error) if error.code == Code::Unknown.as_str() => {
                        return Ok(Seal::Uncertain);
                    }
                    Err(error) => return Err(error),
                }
                clock.sleep(POLL).await;
                continue;
            }

            if self.cancel_state().requested {
                continue;
            }
            let renew = if matches!(step, DrainStep::Renew) {
                id
            } else {
                None
            };
            match daemon.drain(action).await {
                Ok(Some(id)) if valid_lease_grant(Some(&id), renew) => {
                    if renew.is_none() {
                        taken_at = Some(clock.monotonic());
                    }
                    lease = Some(LiveLease {
                        id,
                        peer: peer.clone(),
                        renew_at: clock.monotonic() + RENEW_INTERVAL,
                    });
                }
                Err(error) if error.reason() == Some("lease_lost") => {
                    lease = None;
                    clock.sleep(POLL).await;
                }
                Err(error) => return Err(error),
                _ => {
                    return Err(problem(
                        Code::InvalidInput,
                        "update_drain_reply",
                        "The drain reply has no matching lease ID",
                    ));
                }
            }
        }
    }

    async fn wait_stopped(
        &self,
        txn: &Txn,
        seal_uncertain: bool,
        already_cancelled: bool,
        progress: &mut Progress<'_>,
    ) -> Result<Stopped, GuiError> {
        let observed = self
            .observe_stop(
                StopRequest {
                    predecessor: txn.from_daemon.as_ref(),
                    requested_ms: self.store.install_details(txn)?.stop_requested_ms,
                    seal_accepted: !seal_uncertain,
                    allow_original_absent: seal_uncertain,
                    allow_unsealed_original: false,
                    expected_version: None,
                },
                || Ok(already_cancelled || self.cancel_state().requested),
                progress,
            )
            .await?;
        let cancelled = self.close_cancel() || already_cancelled;
        Ok(match observed {
            StopObservation::Steady(job, sealed) => Stopped::Steady {
                job,
                cancelled,
                sealed,
            },
            StopObservation::Unsealed(peer) => Stopped::Respawned(peer, cancelled),
            StopObservation::CrashLoop => Stopped::CrashLoop(cancelled),
        })
    }

    /// Observes step 7 for both bundle directions. A daemon answering on the
    /// owned job must report a valid drain state before it can be redrained.
    async fn observe_stop(
        &self,
        request: StopRequest<'_>,
        is_cancelled: impl Fn() -> Result<bool, GuiError>,
        progress: &mut Progress<'_>,
    ) -> Result<StopObservation, GuiError> {
        let clock = &self.adapters.clock;
        let began = clock.monotonic();
        let stop_after = request
            .requested_ms
            .map(|ms| SystemTime::UNIX_EPOCH + Duration::from_millis(ms))
            .or_else(|| request.predecessor.map(|daemon| daemon.started))
            .unwrap_or_else(|| clock.now());
        let mut warned = false;
        let mut last_failure = None;
        let mut sealed_exit = request.seal_accepted;
        let predecessor_pid = request.predecessor.map(|daemon| daemon.pid);
        progress(UpdateState::Stopping);
        loop {
            match self.stop_sample().await {
                Ok(Some((job, _))) if job.pid.is_some() => {
                    if job.pid != predecessor_pid {
                        sealed_exit = false;
                    }
                    if let Ok(status) = self.adapters.daemon.status().await
                        && let Ok(peer) = identity(&status)
                        && job.pid == Some(peer.pid)
                        && request
                            .expected_version
                            .is_none_or(|version| peer.version == version)
                        && let Some(
                            observation
                            @ (DrainObservation::Absent | DrainObservation::Unsealed(_)),
                        ) = drain_observation(&status)
                    {
                        let respawned = request
                            .predecessor
                            .is_some_and(|old| replacement(old, &peer));
                        let original_settled = request.predecessor == Some(&peer)
                            && (request.allow_unsealed_original
                                || (request.allow_original_absent
                                    && observation == DrainObservation::Absent));
                        if respawned || original_settled {
                            return Ok(StopObservation::Unsealed(peer));
                        }
                    }
                }
                Ok(Some((job, true))) if job.last_exit == Some(LastExit::Clean) => {
                    if let Some(close_error) = self.adapters.daemon.close_error(stop_after) {
                        progress(UpdateState::StopDetail {
                            slow: warned,
                            close_error: Some(close_error),
                        });
                    }
                    return Ok(StopObservation::Steady(job, sealed_exit));
                }
                Ok(Some((job, true))) if job.last_exit == Some(LastExit::Failed) => {
                    sealed_exit = false;
                    let now = clock.monotonic();
                    // A process seen between these samples can itself be a failed respawn.
                    let first = *last_failure.get_or_insert(now);
                    if now.duration_since(first) >= CRASH_LOOP_GAP
                        && (now.duration_since(began) >= STOP_BUDGET || is_cancelled()?)
                    {
                        return Ok(StopObservation::CrashLoop);
                    }
                }
                Ok(_) => {}
                Err(e) => return Err(e),
            }

            if !warned && clock.monotonic().duration_since(began) >= STOP_BUDGET {
                warned = true;
                progress(UpdateState::StopDetail {
                    slow: true,
                    close_error: None,
                });
            }
            clock.sleep(POLL).await;
        }
    }

    /// A transient probe error supplies no evidence for either stop path.
    async fn stop_sample(&self) -> Result<Option<(Job, bool)>, GuiError> {
        let sample = async {
            let job = self.loaded().await?;
            let quiet = job.pid.is_none() && self.adapters.daemon.quiescent()?;
            Ok((job, quiet))
        }
        .await;
        match sample {
            Ok(sample) => Ok(Some(sample)),
            Err(e) if transient_stop_probe(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn fence(
        &self,
        txn: &mut Txn,
        job: &Job,
        sealed_stop: bool,
        progress: &mut Progress<'_>,
    ) -> Result<Fence, GuiError> {
        if job.pid.is_some() {
            return Ok(Fence::DrainAgain);
        }
        if self.read_fence_state().await? {
            return Err(agent_disabled());
        }

        txn.was_enabled = Some(true);
        self.phase(txn, Phase::Fencing)?;
        if !sealed_stop {
            self.set_cancel(CancelMode::NotServing, false);
            progress(UpdateState::Stopping);
        }
        let already_cancelled = {
            let mut cancel = self.cancel_state();
            if cancel.requested {
                *cancel = Cancel::default();
                true
            } else {
                // No acknowledgement on this intent means a launchctl child may
                // still disable the label, including after the App has exited.
                self.phase(txn, Phase::Disabling)?;
                false
            }
        };
        if already_cancelled {
            return self
                .finish_not_serving_cancel(txn, progress)
                .await
                .map(Fence::Ended);
        }
        if let Err(e) = self.service(|service| service.disable(AGENT_LABEL)).await {
            let phase = if disable_settled(&e) {
                self.record_disable_settled(txn).await?;
                Phase::Fencing
            } else {
                Phase::Disabling
            };
            return self
                .resume_fencing(txn, phase, progress)
                .await
                .map(Fence::Ended);
        }
        self.record_disable_settled(txn).await?;

        let checked = self.recheck_fence(sealed_stop).await;
        let cancelled = self.close_cancel();
        if cancelled {
            return self
                .finish_not_serving_cancel(txn, progress)
                .await
                .map(Fence::Ended);
        }
        match checked {
            Ok(Some(stopped)) => {
                self.save_or_restore_enabled(txn, Phase::Bootout).await?;
                match self.unload(&stopped).await {
                    Unload::Done => Ok(Fence::Unloaded),
                    Unload::Failed => self.bootout_failed(txn, progress).await.map(Fence::Ended),
                    Unload::Uncertain => Ok(Fence::Ended(fence_uncertain(progress))),
                }
            }
            Ok(None) => {
                self.restore_enabled(txn).await?;
                Ok(Fence::DrainAgain)
            }
            Err(e) => {
                self.restore_enabled(txn).await?;
                Err(e)
            }
        }
    }

    async fn recheck_fence(&self, sealed_stop: bool) -> Result<Option<Job>, GuiError> {
        let Some(first) = self.fence_sample().await? else {
            return Ok(None);
        };
        if sealed_stop {
            return if first.last_exit == Some(LastExit::Clean) {
                Ok(Some(first))
            } else {
                Err(not_quiescent())
            };
        }

        let began = self.adapters.clock.monotonic();
        while self.adapters.clock.monotonic().duration_since(began) < NO_PID_GAP
            && !self.cancel_state().requested
        {
            self.adapters.clock.sleep(POLL).await;
        }
        self.fence_sample().await
    }

    async fn read_fence_state(&self) -> Result<bool, GuiError> {
        match self.disabled().await {
            Err(e) if transient_stop_probe(&e) => {
                self.adapters.clock.sleep(POLL).await;
                self.disabled().await
            }
            result => result,
        }
    }

    async fn fence_sample(&self) -> Result<Option<Job>, GuiError> {
        let clock = &self.adapters.clock;
        let began = clock.monotonic();
        while !self.cancel_state().requested {
            match self.disabled().await {
                Ok(true) => match self.stop_sample().await? {
                    Some((job, _)) if job.pid.is_some() => return Ok(None),
                    Some((job, true)) => return Ok(Some(job)),
                    Some((_, false)) => return Err(not_quiescent()),
                    None => {}
                },
                Ok(false) => {
                    return Err(problem(
                        Code::Unknown,
                        "update_fence_missing",
                        "The launch agent is still enabled",
                    ));
                }
                Err(e) if transient_stop_probe(&e) => {}
                Err(e) => return Err(e),
            }
            if clock.monotonic().duration_since(began) >= NO_PID_GAP {
                return Err(not_quiescent());
            }
            clock.sleep(POLL).await;
        }
        Ok(None)
    }

    async fn unload(&self, job: &Job) -> Unload {
        super::registration::drop_stamp_before(
            &self.paths.app_support.join("update.json"),
            super::registration::RegistrationChange::InstallBootout,
        );
        let error = self
            .service(|service| {
                service.bootout_targeted(
                    AGENT_LABEL,
                    crate::service::launchctl::BootoutTarget::Stopped,
                )
            })
            .await
            .err();
        if error.as_ref().is_some_and(bootout_preflight_failed) {
            return Unload::Failed;
        }
        let nonzero = error.is_some_and(|e| launchctl_exited_nonzero(&e, "bootout"));
        self.wait_unloaded(job.exit_timeout, nonzero).await
    }

    async fn wait_unloaded(&self, exit_timeout: Option<Duration>, nonzero: bool) -> Unload {
        let clock = &self.adapters.clock;
        let began = clock.monotonic();
        // Without a documented exit timeout, a loaded job is never enough
        // evidence to classify the operation as a definite failure.
        let budget = exit_timeout.unwrap_or(STOP_BUDGET) + NO_PID_GAP + POLL;
        let mut still_loaded = None;
        loop {
            let observed = self.job().await;
            let now = clock.monotonic();
            match observed {
                Ok(None) => return Unload::Done,
                Ok(Some(job))
                    if nonzero && exit_timeout.is_some_and(|d| now.duration_since(began) >= d) =>
                {
                    match still_loaded {
                        Some((pid, at))
                            if pid == job.pid && now.duration_since(at) >= NO_PID_GAP =>
                        {
                            return Unload::Failed;
                        }
                        Some((pid, _)) if pid == job.pid => {}
                        _ => still_loaded = Some((job.pid, now)),
                    }
                }
                _ => still_loaded = None,
            }
            if now.duration_since(began) >= budget {
                return Unload::Uncertain;
            }
            clock.sleep(POLL).await;
        }
    }

    async fn restore_enabled(&self, txn: &Txn) -> Result<(), GuiError> {
        if txn.was_enabled == Some(true) && !matches!(self.disabled().await, Ok(false)) {
            // When the read itself fails, still try to put back the state
            // that was saved before disable. Keep the txn if enable fails.
            self.service(|service| service.enable(AGENT_LABEL)).await?;
            self.require_enabled().await?;
        }
        Ok(())
    }

    async fn record_disable_settled(&self, txn: &mut Txn) -> Result<(), GuiError> {
        if let Err(error) = self.phase(txn, Phase::Fencing) {
            // Bootout has not begun, so restore the label even if the journal
            // is unavailable. Save the settled phase once more so startup can
            // unwind an enabled job without waiting for another disable.
            let restored = self.restore_enabled(txn).await;
            let recorded = self.phase(txn, Phase::Fencing);
            restored?;
            recorded?;
            return Err(error);
        }
        Ok(())
    }

    /// For a verified bundle and no bootout in flight, an I/O failure must
    /// still put back the enabled state that was recorded before disable.
    async fn save_or_restore_enabled(&self, txn: &mut Txn, phase: Phase) -> Result<(), GuiError> {
        if let Err(e) = self.phase(txn, phase) {
            self.restore_enabled(txn).await?;
            return Err(e);
        }
        Ok(())
    }

    async fn bundle_info_at(&self, path: &Path) -> Result<BundleInfo, GuiError> {
        let path = path.to_owned();
        let bundles = self.adapters.bundles.clone();
        blocking(move || {
            bundles.codesign_verify(&path)?;
            bundles.read_info_plist(&path)
        })
        .await
    }

    async fn installed(&self, txn: &Txn) -> Result<Installed, GuiError> {
        let path = self.paths.bundle.clone();
        let bundles = self.adapters.bundles.clone();
        let Some(info) = blocking(move || inspect_bundle(bundles.as_ref(), &path)).await? else {
            return Ok(Installed::Invalid);
        };
        if info.version == txn.from {
            super::bundle::verify_predecessor_schema(&info, txn)?;
            return Ok(Installed::Previous);
        }
        if info.version == txn.to
            && info.store_schema == txn.to_schema
            && info.downgrade_floor == txn.to_floor
        {
            return Ok(Installed::Target);
        }
        Err(unexpected())
    }

    async fn require_previous(&self, txn: &Txn) -> Result<(), GuiError> {
        match self.installed(txn).await? {
            Installed::Previous => Ok(()),
            _ => Err(unexpected()),
        }
    }

    async fn require_rollback_target(&self, txn: &Txn) -> Result<(), GuiError> {
        if self.paths.app_version != txn.to || self.installed(txn).await? != Installed::Target {
            return Err(unexpected());
        }
        Ok(())
    }

    fn require_app_version(&self, expected: &str) -> Result<(), GuiError> {
        if self.paths.app_version == expected {
            return Ok(());
        }
        Err(GuiError::new(
            Code::InvalidInput,
            format!("Open the installed GIT STRATA {expected} to finish the update"),
            json!({"reason": "update_app_version", "expected": expected, "running": self.paths.app_version}),
        ))
    }

    async fn require_previous_app(&self, txn: &Txn) -> Result<(), GuiError> {
        self.require_app_version(&txn.from)?;
        self.require_previous(txn).await
    }

    async fn inspect_for_recovery(
        &self,
        txn: &Txn,
        progress: &mut Progress<'_>,
    ) -> Result<Installed, GuiError> {
        self.installed(txn)
            .await
            .inspect_err(|_| progress(UpdateState::RestoreFailed))
    }

    async fn swap(
        &self,
        txn: &mut Txn,
        update: VerifiedUpdate,
        progress: &mut Progress<'_>,
    ) -> Result<InstallOutcome, GuiError> {
        if self.inspect_for_recovery(txn, progress).await? != Installed::Previous {
            progress(UpdateState::RestoreFailed);
            return Err(unexpected());
        }
        if !self.fenced_and_unloaded().await? {
            return Ok(fence_uncertain(progress));
        }
        let vacant = self
            .named_kept_paths()
            .into_iter()
            .filter(|path| {
                fs::symlink_metadata(path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            })
            .collect();
        if let Err(e) = self.install_phase(txn, Phase::Installing, |details| {
            details.kept_candidates = vacant;
        }) {
            self.restore_enabled(txn).await?;
            return Err(e);
        }

        progress(UpdateState::Installing);
        let bundles = self.adapters.bundles.clone();
        let bundle = self.paths.bundle.clone();
        let saved = txn.clone();
        let kept = blocking(move || {
            let result =
                super::bundle::install_verified(bundles.as_ref(), update, &bundle, &saved)?;
            Ok(match result {
                Err(tauri_plugin_updater::Error::PreviousAppNotRestored(path)) => Some(path),
                _ => None,
            })
        })
        .await?;
        if let Some(path) = kept {
            self.store
                .edit_install(txn, None, |details| details.kept_bundle = Some(path))?;
        }
        match self.inspect_for_recovery(txn, progress).await? {
            Installed::Target => self.start_new(txn, true, progress).await,
            Installed::Previous => {
                self.save_or_restore_enabled(txn, Phase::Unchanged).await?;
                self.finish_old(txn, InstallOutcome::Unchanged, progress)
                    .await
            }
            Installed::Invalid => self.restore(txn, progress).await,
        }
    }

    async fn fenced_and_unloaded(&self) -> Result<bool, GuiError> {
        Ok(self.disabled().await?
            && self.job().await?.is_none()
            && self.adapters.daemon.quiescent()?)
    }

    fn named_kept_paths(&self) -> Vec<PathBuf> {
        let Some(stem) = self.paths.bundle.file_stem() else {
            return Vec::new();
        };
        let mut name = stem.to_os_string();
        name.push(" (previous version).app");
        let mut paths = vec![self.paths.bundle.with_file_name(&name)];
        // validate() binds this plist to the login home. Match the updater's
        // fallback directory without looking at a different process's HOME.
        if let Some(agents) = self
            .paths
            .plist
            .parent()
            .filter(|p| p.ends_with("Library/LaunchAgents"))
            && let Some(home) = agents.parent().and_then(Path::parent)
        {
            paths.push(home.join(name));
        }
        paths
    }

    fn is_kept_bundle(&self, path: &Path) -> bool {
        if !fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()) {
            return false;
        }
        if self.named_kept_paths().iter().any(|named| named == path) {
            return true;
        }
        // The plugin can retain the exact random backup directory when neither
        // named move worked. Accept that shape from its saved reply only.
        let Some(parent) = path.parent() else {
            return false;
        };
        path.ends_with("current_app")
            && parent
                .file_name()
                .is_some_and(|name| name.as_bytes().starts_with(b"tauri_current_app"))
            && fs::symlink_metadata(parent).is_ok_and(|meta| meta.is_dir())
            && parent.parent().is_some_and(|root| {
                Some(root) == self.paths.bundle.parent() || root == std::env::temp_dir()
            })
    }

    async fn restore(
        &self,
        txn: &mut Txn,
        progress: &mut Progress<'_>,
    ) -> Result<InstallOutcome, GuiError> {
        let mut installed = self.inspect_for_recovery(txn, progress).await?;
        match installed {
            Installed::Invalid => {
                if !self.fenced_and_unloaded().await? {
                    return Ok(fence_uncertain(progress));
                }
                let details = self.store.install_details(txn)?;
                self.phase(txn, Phase::Restoring)?;
                let named = self.named_kept_paths();
                let candidates = details.kept_candidates.iter().filter(|path| {
                    named.contains(path) && Some(*path) != details.kept_bundle.as_ref()
                });
                for path in details.kept_bundle.iter().chain(candidates) {
                    if !self.is_kept_bundle(path)
                        || !self.bundle_info_at(path).await.is_ok_and(|info| {
                            info.version == txn.from && info.store_schema == txn.from_schema
                        })
                    {
                        continue;
                    }
                    installed = self.inspect_for_recovery(txn, progress).await?;
                    if installed != Installed::Invalid {
                        break;
                    }
                    if !self.fenced_and_unloaded().await? {
                        return Ok(fence_uncertain(progress));
                    }
                    let host = self.adapters.host.clone();
                    let bundle = self.paths.bundle.clone();
                    let path = path.clone();
                    let saved = txn.clone();
                    if let Err(error) =
                        blocking(move || host.restore_kept(&path, &bundle, &saved)).await
                        && matches!(
                            error.reason(),
                            Some(
                                "bundle_verification_uncertain"
                                    | "unexpected_bundle_version"
                                    | "unexpected_bundle_metadata"
                                    | "restore_verification_failed"
                            )
                        )
                    {
                        progress(UpdateState::RestoreFailed);
                        return Err(error);
                    }
                    installed = self.inspect_for_recovery(txn, progress).await?;
                    if installed != Installed::Invalid {
                        break;
                    }
                }

                if installed == Installed::Invalid
                    && self.inspect_for_recovery(txn, progress).await? == Installed::Invalid
                {
                    if !self.fenced_and_unloaded().await? {
                        return Ok(fence_uncertain(progress));
                    }
                    let bundle = self.paths.bundle.clone();
                    let saved = txn.clone();
                    let bundles = self.adapters.bundles.clone();
                    if let Err(error) = blocking(move || {
                        super::bundle::restore_interrupted_zip(bundles.as_ref(), &bundle, &saved)
                    })
                    .await
                    {
                        progress(UpdateState::RestoreFailed);
                        return Err(error);
                    }
                }
            }
            Installed::Previous => {}
            Installed::Target => {
                progress(UpdateState::RestoreFailed);
                return Err(unexpected());
            }
        }
        if self.inspect_for_recovery(txn, progress).await? != Installed::Previous {
            progress(UpdateState::RestoreFailed);
            return Ok(InstallOutcome::RestoreFailed);
        }
        self.save_or_restore_enabled(txn, Phase::Restored).await?;
        self.finish_old(txn, InstallOutcome::Restored, progress)
            .await
    }

    async fn start_new(
        &self,
        txn: &mut Txn,
        relaunch: bool,
        progress: &mut Progress<'_>,
    ) -> Result<InstallOutcome, GuiError> {
        // The signed bundle's nested executable is verified with the app.
        // Leave the first launch of that executable to launchd's respawn policy.
        self.require_app_version(if relaunch { &txn.from } else { &txn.to })?;
        if self.inspect_for_recovery(txn, progress).await? != Installed::Target {
            return Err(unexpected());
        }
        let details = self.store.install_details(txn)?;
        progress(UpdateState::StartingDaemon);
        let bootstrap = match self.needs_bootstrap(txn).await? {
            StartNeed::Loaded => false,
            StartNeed::Unloaded => true,
            StartNeed::StoppedSinceRead { .. } => {
                // Codex l3r2 #3a: as a start that landed and is gone again
                // (below), and a retry refuses the same way.
                self.store
                    .edit_install(txn, None, |details| details.loaded_seen = true)?;
                progress(UpdateState::DaemonFailed {
                    reason: "cli_stopped".into(),
                });
                return Err(super::registration::cli_stopped());
            }
        };
        if details.start_requested_ms.is_none()
            || (bootstrap
                && (txn.phase == Phase::StartingDaemon.name()
                    || txn.phase == Phase::Relaunching.name()))
        {
            // Place the anchor at the bootstrap attempt. If the App died
            // before dispatch, an unloaded job in StartingDaemon needs a fresh anchor.
            let now = unix_millis(self.adapters.clock.now());
            self.install_phase(txn, Phase::StartingDaemon, |details| {
                details.start_requested_ms = Some(now);
            })?;
        }
        if relaunch {
            // Bootstrap from the relaunched app so launchd stamps a
            // constraint for this binary, not the process that swapped the
            // bundle. A team-less self-signed build is pinned by cdhash.
            self.phase(txn, Phase::Relaunching)?;
            progress(UpdateState::Relaunching);
            return Ok(InstallOutcome::Relaunch);
        }
        if bootstrap {
            // Codex l2r1 #3: this start already landed and the job is gone
            // again: someone stopped it (a 0.3.4–0.3.6 CLI records no
            // intent). It stays down until recovery Start. Codex l2r2 #4:
            // so does a start that was dispatched and may have landed (a
            // child past its deadline, or an app that died after dispatch).
            if details.loaded_seen || details.launch_dispatched {
                progress(UpdateState::DaemonFailed {
                    reason: "cli_stopped".into(),
                });
                return Err(super::registration::cli_stopped());
            }
            let host = self.adapters.host.clone();
            let plist = self.paths.plist.clone();
            blocking(move || host.refresh_plist(&plist)).await?;
            if let Err(error) = self.launch_journaled(txn).await {
                // A recorded CLI stop: the dialog shows it, and recovery
                // offers Start for the unloaded target (Codex l2r1 #7).
                if error.reason() == Some("cli_stopped") {
                    progress(UpdateState::DaemonFailed {
                        reason: "cli_stopped".into(),
                    });
                }
                return Err(error);
            }
        }

        if details.permission_wait_elapsed_ms.is_none() {
            self.phase(txn, Phase::WaitingDaemon)?;
        }
        // Codex l2r1 #7: the installed target's hash, when readable. A
        // daemon that reports another running image is never `Updated`.
        let target_cdhash = {
            let host = self.adapters.host.clone();
            blocking(move || Ok(host.daemon_cdhash())).await?
        };
        self.wait_ready(
            &self.paths.app_version,
            txn.from_daemon.as_ref(),
            Some(txn.clone()),
            false,
            target_cdhash.as_deref(),
            progress,
        )
        .await?;
        if self.inspect_for_recovery(txn, progress).await? != Installed::Target {
            return Err(unexpected());
        }
        if let Some(home) = self
            .paths
            .plist
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
        {
            crate::update::registration::record_serving(
                home,
                &crate::update::registration::RegistrationStamp::from_bundle(
                    &self.paths.app_version,
                    target_cdhash,
                ),
                &self.program,
                self.adapters.service.as_ref(),
            );
        }
        self.finish(txn, InstallOutcome::Updated, progress)
    }

    async fn needs_bootstrap(&self, txn: &Txn) -> Result<StartNeed, GuiError> {
        if txn.was_enabled == Some(false) {
            return Err(agent_disabled());
        }
        let interrupted = txn.phase == Phase::Interrupted.name();
        // Codex l3r2 #3a: the shutdown record seen with the first read, so
        // a stop between the two reads is kept whether or not a running
        // daemon records its exit.
        let baseline = self.shutdown_identity().await;
        let first_loaded = self.job().await?.is_some();
        // An earlier App may have crashed after recording Interrupted. Its
        // earlier lock and socket probes cannot authorize this enable.
        if !first_loaded && interrupted && !matches!(self.adapters.daemon.quiescent(), Ok(true)) {
            return Err(not_quiescent());
        }
        self.restore_enabled(txn).await?;
        self.require_enabled().await?;
        let unloaded = self.job().await?.is_none();
        if unloaded && txn.was_enabled != Some(true) {
            return Err(unexpected());
        }
        Ok(match (first_loaded, unloaded) {
            (_, false) => StartNeed::Loaded,
            // Codex l3r2 #3a: nothing between the reads unloads the job
            // (they only enable it), so the job seen loaded and now gone
            // was stopped by someone else (a 0.3.4-0.3.6 CLI records no
            // intent). It is not bootstrapped again.
            (true, true) => StartNeed::StoppedSinceRead { baseline },
            (false, true) => StartNeed::Unloaded,
        })
    }

    /// Slice 1b: every Install and rollback launch runs under the launch
    /// gate (registration::gated_launch) when the adapter names the config
    /// dir. A recorded CLI stop refuses before dispatch (`cli_stopped`, a
    /// pre-dispatch error) and the txn waits for Start or `daemon start`.
    async fn bootstrap(&self) -> Result<(), GuiError> {
        self.bootstrap_landing().await.map_err(|(error, _)| error)
    }

    /// [`Self::bootstrap`], and on error what it left behind (Codex l2r2
    /// #4). An app task that died during it counts as uncertain. Codex
    /// l2r2 #5: the bundle, plist and program are validated again inside
    /// the gate, right before the call (the plist may have changed while
    /// this waited for the gate).
    async fn bootstrap_landing(&self) -> Result<(), (GuiError, Landing)> {
        let plist = self.paths.plist.clone();
        let dir = self.adapters.daemon.config_dir();
        let service = self.adapters.service.clone();
        let host = self.adapters.host.clone();
        let bundle = self.paths.bundle.clone();
        let program = self.program.clone();
        super::registration::drop_stamp_before(
            &self.paths.app_support.join("update.json"),
            super::registration::RegistrationChange::InstallBootstrap,
        );
        let launch = tokio::task::spawn_blocking(move || {
            let service = service.as_ref();
            let dispatched = std::cell::Cell::new(false);
            gate(dir.as_deref(), service, || {
                host.validate(&bundle, &plist, &program)?;
                dispatched.set(true);
                service.bootstrap(&plist)
            })
            .map_err(|error| {
                let landing =
                    crate::service::landing_after_error(service, dispatched.get(), &error);
                (error, landing)
            })
        });
        launch.await.unwrap_or_else(|e| {
            Err((
                GuiError::internal(format!("Update operation failed: {e}")),
                Landing::Uncertain,
            ))
        })
    }

    /// Codex l2r2 #4: the forward start's launch, journaled. The dispatch
    /// and the shutdown baseline are saved before the call; a launch known
    /// not to have landed clears the dispatch, one that landed records
    /// `loaded_seen`, and an uncertain one keeps the dispatch (an unloaded
    /// job then waits for recovery Start).
    async fn launch_journaled(&self, txn: &Txn) -> Result<(), GuiError> {
        let baseline = self.shutdown_identity().await.unwrap_or_default();
        self.store.edit_install(txn, None, |details| {
            details.launch_dispatched = true;
            details.launch_baseline.get_or_insert(baseline);
        })?;
        match self.bootstrap_landing().await {
            Ok(()) => self
                .store
                .edit_install(txn, None, |details| details.loaded_seen = true),
            Err((error, landing)) => {
                let _ = match landing {
                    Landing::NotLanded => self.store.edit_install(txn, None, |details| {
                        details.launch_dispatched = false;
                    }),
                    Landing::Landed => self
                        .store
                        .edit_install(txn, None, |details| details.loaded_seen = true),
                    Landing::Uncertain => Ok(()),
                };
                Err(error)
            }
        }
    }

    async fn kickstart(&self) -> Result<(), GuiError> {
        let dir = self.adapters.daemon.config_dir();
        self.service(move |service| {
            gate(dir.as_deref(), service, || service.kickstart(AGENT_LABEL))
        })
        .await
    }

    async fn require_enabled(&self) -> Result<(), GuiError> {
        if self.disabled().await? {
            Err(agent_disabled())
        } else {
            Ok(())
        }
    }

    async fn unwind(
        &self,
        txn: &mut Txn,
        progress: &mut Progress<'_>,
    ) -> Result<InstallOutcome, GuiError> {
        self.require_previous_app(txn).await?;
        if !matches!(self.adapters.daemon.quiescent(), Ok(true)) {
            return Ok(fence_uncertain(progress));
        }
        self.save_or_restore_enabled(txn, Phase::Interrupted)
            .await?;
        self.finish_old(
            txn,
            InstallOutcome::Interrupted {
                from: txn.from.clone(),
            },
            progress,
        )
        .await
    }

    async fn resume_fencing(
        &self,
        txn: &mut Txn,
        phase: Phase,
        progress: &mut Progress<'_>,
    ) -> Result<InstallOutcome, GuiError> {
        if phase == Phase::Disabling {
            // An enabled read cannot distinguish a failed disable from one that
            // has not reached launchd yet. Wait for its effect before undoing it.
            if txn.was_enabled != Some(true) || !self.wait_for_disable().await {
                return Ok(fence_uncertain(progress));
            }
            self.record_disable_settled(txn).await?;
        }
        self.close_cancel();
        if self.store.install_details(txn)?.cancel_not_serving {
            return self.finish_not_serving_cancel(txn, progress).await;
        }
        self.require_previous_app(txn)
            .await
            .inspect_err(|_| progress(UpdateState::RestoreFailed))?;
        if txn.was_enabled == Some(true) && self.read_fence_state().await? {
            match self.job().await {
                Ok(None) => return self.unwind(txn, progress).await,
                Ok(Some(_)) => {}
                Err(e) => {
                    self.restore_enabled(txn).await?;
                    return Err(e);
                }
            }
            // No bootout was issued in this phase. A proved stopped job can
            // be unloaded for the step-10 restore-enabled/bootstrap sequence.
            match self.recheck_fence(false).await {
                Ok(Some(stopped)) => {
                    self.save_or_restore_enabled(txn, Phase::Bootout).await?;
                    return match self.unload(&stopped).await {
                        Unload::Done => self.unwind(txn, progress).await,
                        Unload::Failed => self.bootout_failed(txn, progress).await,
                        Unload::Uncertain => Ok(fence_uncertain(progress)),
                    };
                }
                Ok(None) => self.restore_enabled(txn).await?,
                Err(e) => {
                    self.restore_enabled(txn).await?;
                    return Err(e);
                }
            }
        }
        self.resume_old(
            txn,
            InstallOutcome::Interrupted {
                from: txn.from.clone(),
            },
            progress,
        )
        .await
    }

    async fn wait_for_disable(&self) -> bool {
        let clock = &self.adapters.clock;
        let began = clock.monotonic();
        loop {
            if matches!(self.disabled().await, Ok(true)) {
                return true;
            }
            if clock.monotonic().duration_since(began) >= STOP_BUDGET {
                return false;
            }
            clock.sleep(POLL).await;
        }
    }

    async fn finish_not_serving_cancel(
        &self,
        txn: &Txn,
        progress: &mut Progress<'_>,
    ) -> Result<InstallOutcome, GuiError> {
        self.restore_enabled(txn).await?;
        self.require_previous_app(txn).await?;
        self.finish(txn, InstallOutcome::Cancelled, progress)
    }

    async fn finish_respawn(
        &self,
        txn: &Txn,
        daemon: &DaemonIdentity,
        cancelled: bool,
        progress: &mut Progress<'_>,
    ) -> Result<InstallOutcome, GuiError> {
        self.require_app_version(&txn.from)?;
        let bundle = self.bundle_info_at(&self.paths.bundle).await?;
        if bundle.version != daemon.version
            || (!cancelled && bundle.version != txn.from)
            || !matches!(
                release_cmp(&bundle.version, &txn.from),
                Some(Ordering::Equal | Ordering::Greater)
            )
        {
            return Err(unexpected());
        }
        let outcome = if cancelled {
            InstallOutcome::Cancelled
        } else {
            InstallOutcome::Interrupted {
                from: txn.from.clone(),
            }
        };
        self.finish(txn, outcome, progress)
    }

    async fn resume_old(
        &self,
        txn: &Txn,
        outcome: InstallOutcome,
        progress: &mut Progress<'_>,
    ) -> Result<InstallOutcome, GuiError> {
        self.require_previous_app(txn).await?;
        if self.daemon_version().await? != txn.from {
            return Err(unexpected());
        }
        let starts = match self.start_without_fence(txn).await? {
            Resume::Serving => false,
            Resume::Started => true,
            // Codex l3r2 #3b: an earlier recovery's start landed and the
            // job is gone: a stop, kept.
            Resume::StoppedAfterLanding => {
                return self.finish_stopped(txn, outcome, progress).await;
            }
        };
        let predecessor = starts.then_some(txn.from_daemon.as_ref()).flatten();
        // Codex l3r1 #5c: `start_without_fence` saw the job loaded or
        // loaded it itself: unloaded from the first read on is a stop.
        match self
            .wait_ready_seen(&txn.from, predecessor, None, true, None, true, progress)
            .await
        {
            Ok(()) => {}
            Err(error) if error.reason() == Some("cli_stopped") => {
                return self.finish_stopped(txn, outcome, progress).await;
            }
            Err(error) => return Err(error),
        }
        self.require_previous(txn).await?;
        self.finish(txn, outcome, progress)
    }

    /// This path had no successful bootout. A loaded job needs kickstart;
    /// an already serving job stays in place. Codex l3r2 #3b: a loaded job,
    /// and a bootstrap from here on its dispatch, is journaled
    /// (`resume_landed`) so a later recovery that finds the job unloaded
    /// keeps that stop instead of starting it again.
    async fn start_without_fence(&self, txn: &Txn) -> Result<Resume, GuiError> {
        self.require_enabled().await?;
        let landed = self.store.install_details(txn)?.resume_landed;
        let mark = |landed: bool| {
            self.store
                .edit_install(txn, None, |details| details.resume_landed = landed)
        };
        match self.job().await? {
            Some(job) if job.pid.is_some() => {
                mark(true)?;
                Ok(Resume::Serving)
            }
            // Codex l3r3 #5: the registration is journaled before the
            // fallible quiescence check, so a refused resume keeps it: a
            // later recovery that finds the job unloaded keeps that stop.
            Some(_) => {
                mark(true)?;
                if !self.adapters.daemon.quiescent()? {
                    return Err(not_quiescent());
                }
                self.kickstart().await?;
                Ok(Resume::Started)
            }
            None if landed => Ok(Resume::StoppedAfterLanding),
            None if self.adapters.daemon.quiescent()? => {
                mark(true)?;
                if let Err((error, landing)) = self.bootstrap_landing().await {
                    if landing == Landing::NotLanded {
                        let _ = mark(false);
                    }
                    return Err(error);
                }
                Ok(Resume::Started)
            }
            None => Err(not_quiescent()),
        }
    }

    /// The lease of the predecessor daemon if it is still held (sealed
    /// `hold`). A held lease has no TTL, so an updater that died holding it
    /// leaves the daemon refusing writes until someone releases it.
    async fn held_lease(&self, predecessor: &DaemonIdentity) -> Result<Option<String>, GuiError> {
        let status = match self.adapters.daemon.status().await {
            Ok(status) => status,
            Err(error) if error.reason() == Some("daemon_down") => return Ok(None),
            Err(error) => return Err(error),
        };
        if identity(&status).ok().as_ref() != Some(predecessor) {
            return Ok(None);
        }
        let draining = &status["draining"];
        Ok((draining["sealed"] == true && draining["then"] == "hold")
            .then(|| draining["lease_id"].as_str().map(str::to_owned))
            .flatten())
    }

    /// Hot swap, step 4: end the hold with a restart (exit 75). The start is
    /// journaled first. A `not_idle` refusal (a pass started since the hold)
    /// is retried for `RESTART_SEAL_BUDGET`; a lost reply or a hold that
    /// already ended is fine, because `start_new` waits for the new process.
    async fn seal_restart(&self, txn: &mut Txn, lease_id: &str) -> Result<(), GuiError> {
        let clock = &self.adapters.clock;
        let now = unix_millis(clock.now());
        self.install_phase(txn, Phase::StartingDaemon, |details| {
            details.start_requested_ms = Some(now);
        })?;
        let started = clock.monotonic();
        loop {
            match self
                .adapters
                .daemon
                .drain(DrainAction::SealRestart { lease_id })
                .await
            {
                Ok(_) => return Ok(()),
                Err(error)
                    if error.code == Code::Unknown.as_str()
                        || error.reason() == Some("lease_lost") =>
                {
                    return Ok(());
                }
                Err(error)
                    if error.reason() == Some("not_idle")
                        && clock.monotonic().duration_since(started) < RESTART_SEAL_BUDGET =>
                {
                    clock.sleep(POLL).await;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Hot swap: the whole hold-to-relaunch sequence after the hold seal.
    /// Step 5: an error while the daemon is still held (before the restart
    /// seal) never leaves it held if recovery can help: the hold is released,
    /// or the restart is finished. The original error is reported when
    /// recovery cannot finish either; the journal then still names the hold
    /// for the next reconcile.
    async fn hot_swap(
        &self,
        txn: &mut Txn,
        update: VerifiedUpdate,
        progress: &mut Progress<'_>,
    ) -> Result<InstallOutcome, GuiError> {
        match self.hot_swap_inner(txn, update, progress).await {
            Ok(outcome) => Ok(outcome),
            Err(error)
                if txn.phase == Phase::Holding.name() || txn.phase == Phase::Installing.name() =>
            {
                match self.recover_hold(txn, progress).await {
                    Ok(outcome) => Ok(outcome),
                    Err(_) => Err(error),
                }
            }
            Err(error) => Err(error),
        }
    }

    async fn hot_swap_inner(
        &self,
        txn: &mut Txn,
        update: VerifiedUpdate,
        progress: &mut Progress<'_>,
    ) -> Result<InstallOutcome, GuiError> {
        match self.hot_swap_bundle(txn, update, progress).await? {
            HotSwapped::Done(outcome) => Ok(outcome),
            HotSwapped::Target(lease_id) => {
                self.seal_restart(txn, &lease_id).await?;
                // The app is replaced too: it relaunches, and its reconcile
                // waits for the new daemon (`StartingDaemon`).
                self.start_new(txn, true, progress).await
            }
        }
    }

    /// Hot swap, step 3: replace the bundle while the daemon stays held and
    /// the job stays loaded (no fence, no bootout). The daemon must still be
    /// the held predecessor; otherwise recovery decides. A refused swap
    /// releases the hold and ends `Unchanged`; an unverifiable bundle is left
    /// to the restore flow (`recover_hold`).
    async fn hot_swap_bundle(
        &self,
        txn: &mut Txn,
        update: VerifiedUpdate,
        progress: &mut Progress<'_>,
    ) -> Result<HotSwapped, GuiError> {
        if self.inspect_for_recovery(txn, progress).await? != Installed::Previous {
            progress(UpdateState::RestoreFailed);
            return Err(unexpected());
        }
        let held = match txn.from_daemon.clone() {
            Some(predecessor) => self.held_lease(&predecessor).await?,
            None => None,
        };
        let Some(lease_id) = held else {
            return Ok(HotSwapped::Done(self.recover_hold(txn, progress).await?));
        };
        let vacant = self
            .named_kept_paths()
            .into_iter()
            .filter(|path| {
                fs::symlink_metadata(path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            })
            .collect();
        self.install_phase(txn, Phase::Installing, |details| {
            details.kept_candidates = vacant;
        })?;
        progress(UpdateState::Installing);
        let bundles = self.adapters.bundles.clone();
        let bundle = self.paths.bundle.clone();
        let saved = txn.clone();
        let kept = blocking(move || {
            let result =
                super::bundle::install_verified(bundles.as_ref(), update, &bundle, &saved)?;
            Ok(match result {
                Err(tauri_plugin_updater::Error::PreviousAppNotRestored(path)) => Some(path),
                _ => None,
            })
        })
        .await?;
        if let Some(path) = kept {
            self.store
                .edit_install(txn, None, |details| details.kept_bundle = Some(path))?;
        }
        match self.inspect_for_recovery(txn, progress).await? {
            Installed::Target => Ok(HotSwapped::Target(lease_id)),
            Installed::Previous => {
                self.release_hold(&lease_id).await?;
                self.phase(txn, Phase::Unchanged)?;
                Ok(HotSwapped::Done(
                    self.resume_old(txn, InstallOutcome::Unchanged, progress)
                        .await?,
                ))
            }
            Installed::Invalid => Ok(HotSwapped::Done(self.recover_hold(txn, progress).await?)),
        }
    }

    /// A `lease_lost` reply means the hold is already gone.
    async fn release_hold(&self, lease_id: &str) -> Result<(), GuiError> {
        match self
            .adapters
            .daemon
            .drain(DrainAction::Release { lease_id })
            .await
        {
            Ok(_) => Ok(()),
            Err(error) if error.reason() == Some("lease_lost") => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Crash recovery of a hot swap (phase `Holding`, or `Installing` with
    /// `hot`). The bundle on disk says how far it got; the daemon's status
    /// says whether it is still held.
    async fn recover_hold(
        &self,
        txn: &mut Txn,
        progress: &mut Progress<'_>,
    ) -> Result<InstallOutcome, GuiError> {
        let held = match txn.from_daemon.clone() {
            Some(predecessor) => self.held_lease(&predecessor).await?,
            None => None,
        };
        match self.inspect_for_recovery(txn, progress).await? {
            Installed::Previous => {
                // The swap never happened: let the old daemon serve again.
                if let Some(id) = &held {
                    self.release_hold(id).await?;
                }
                self.phase(txn, Phase::Interrupted)?;
                self.resume_old(
                    txn,
                    InstallOutcome::Interrupted {
                        from: txn.from.clone(),
                    },
                    progress,
                )
                .await
            }
            Installed::Target => {
                if let Some(id) = &held {
                    // The new bundle is in place but the held daemon is still
                    // the old process: end the hold with a restart so launchd
                    // starts the new binary.
                    self.seal_restart(txn, id).await?;
                }
                self.start_new(txn, false, progress).await
            }
            Installed::Invalid => {
                // The old daemon keeps serving; the bundle needs the restore
                // flow, which this recovery does not start by itself.
                if let Some(id) = &held {
                    self.release_hold(id).await?;
                }
                progress(UpdateState::RestoreFailed);
                Err(problem(
                    Code::InvalidInput,
                    "hold_bundle_invalid",
                    "The update stopped with an unverifiable app bundle. The daemon is serving again; restore the app from the recovery archive.",
                ))
            }
        }
    }

    async fn finish_old(
        &self,
        txn: &Txn,
        outcome: InstallOutcome,
        progress: &mut Progress<'_>,
    ) -> Result<InstallOutcome, GuiError> {
        self.require_previous_app(txn).await?;
        if self.daemon_version().await? != txn.from {
            return Err(unexpected());
        }
        // Codex l2r3 #3: an earlier pass of this recovery dispatched its
        // start (journaled below) and the job is gone again: a stop (a
        // frozen CLI's) after that start. It is not repeated.
        let (launched, launch_baseline) = {
            let details = self.store.install_details(txn)?;
            let baseline = details.launch_baseline.filter(|saved| !saved.is_empty());
            (details.launch_dispatched || details.loaded_seen, baseline)
        };
        match self.needs_bootstrap(txn).await {
            Ok(StartNeed::StoppedSinceRead { baseline }) => {
                // Codex l3r2 #3a: the job this recovery read loaded was
                // stopped before its second read: closed, the stop kept.
                self.require_previous(txn).await?;
                self.note_external_stop_since(baseline).await;
                return self.finish(txn, outcome, progress);
            }
            Ok(StartNeed::Unloaded) if launched => {
                return self.finish_stopped(txn, outcome, progress).await;
            }
            Ok(StartNeed::Unloaded) => {
                if txn.phase == Phase::Interrupted.name()
                    && !matches!(self.adapters.daemon.quiescent(), Ok(true))
                {
                    return Ok(fence_uncertain(progress));
                }
                self.launch_journaled(txn).await?;
            }
            Ok(StartNeed::Loaded) => {}
            Err(error) if error.reason() == Some("update_not_quiescent") => {
                return Ok(fence_uncertain(progress));
            }
            Err(error) => return Err(error),
        }
        if outcome == InstallOutcome::Unchanged && txn.from_daemon.is_none() {
            // There was no healthy predecessor. The verified old bundle
            // and its registered job are enough for step 8(b).
            self.loaded().await?;
            // Codex l3r1 #5b: that job has no process to record a SIGTERM,
            // so the landing (and its baseline) must outlive the
            // transaction: a later frozen CLI stop is then kept by the
            // supervisor instead of restarted.
            self.note_external_stop_since(launch_baseline).await;
        } else {
            // Codex l2r3 #3: the job is loaded (by this bootstrap or
            // before): unloaded from the first read on is a stop.
            match self
                .wait_ready_seen(
                    &txn.from,
                    txn.from_daemon.as_ref(),
                    None,
                    false,
                    None,
                    true,
                    progress,
                )
                .await
            {
                Ok(()) => {}
                Err(error) if error.reason() == Some("cli_stopped") => {
                    return self.finish_stopped(txn, outcome, progress).await;
                }
                Err(error) => return Err(error),
            }
        }
        self.require_previous(txn).await?;
        self.finish(txn, outcome, progress)
    }

    /// Codex l2r3 #3: the old bundle is back and verified, and its job was
    /// stopped after this recovery loaded it. The transaction closes with
    /// the stop kept for the supervisor ([`Self::note_external_stop`]);
    /// Start restarts it.
    async fn finish_stopped(
        &self,
        txn: &Txn,
        outcome: InstallOutcome,
        progress: &mut Progress<'_>,
    ) -> Result<InstallOutcome, GuiError> {
        self.require_previous(txn).await?;
        self.note_external_stop().await;
        self.finish(txn, outcome, progress)
    }

    /// Record a stop the app saw of a job it loaded, for the supervisor
    /// (best effort: without a config dir there is no shutdown record).
    async fn note_external_stop(&self) {
        if let Some(dir) = self.adapters.daemon.config_dir() {
            let store = TxnStore::new(self.store.path().to_path_buf());
            let _ = blocking(move || {
                crate::update::reregister_journal::note_external_stop(&store, &dir)
            })
            .await;
        }
    }

    /// [`Self::note_external_stop`] with the shutdown record seen before
    /// this flow's launch (`baseline`) also counting as "none since".
    async fn note_external_stop_since(&self, baseline: Option<String>) {
        if let Some(dir) = self.adapters.daemon.config_dir() {
            let store = TxnStore::new(self.store.path().to_path_buf());
            let _ = blocking(move || {
                crate::update::reregister_journal::note_external_stop_since(
                    &store,
                    &dir,
                    baseline.as_deref(),
                )
            })
            .await;
        }
    }

    async fn bootout_failed(
        &self,
        txn: &mut Txn,
        progress: &mut Progress<'_>,
    ) -> Result<InstallOutcome, GuiError> {
        self.save_or_restore_enabled(txn, Phase::BootoutFailed)
            .await?;
        self.finish_bootout_failure(txn, progress).await
    }

    async fn finish_bootout_failure(
        &self,
        txn: &Txn,
        progress: &mut Progress<'_>,
    ) -> Result<InstallOutcome, GuiError> {
        self.restore_enabled(txn).await?;
        self.resume_cancel(txn, InstallOutcome::BootoutFailed, progress)
            .await
    }

    async fn cancel_stopped(
        &self,
        txn: &Txn,
        progress: &mut Progress<'_>,
    ) -> Result<InstallOutcome, GuiError> {
        self.resume_cancel(txn, InstallOutcome::Cancelled, progress)
            .await
    }

    async fn resume_cancel(
        &self,
        txn: &Txn,
        outcome: InstallOutcome,
        progress: &mut Progress<'_>,
    ) -> Result<InstallOutcome, GuiError> {
        let Some(version) = self.cancel_version(txn).await? else {
            progress(UpdateState::CancelBlocked);
            return Ok(InstallOutcome::CancelBlocked);
        };
        let (starts, stopped) = match self.start_without_fence(txn).await? {
            Resume::Serving => (false, false),
            Resume::Started => (true, false),
            // Codex l3r2 #3b: an earlier recovery's start landed and the
            // job is gone: a stop, kept.
            Resume::StoppedAfterLanding => (false, true),
        };
        let predecessor = starts.then_some(txn.from_daemon.as_ref()).flatten();
        // Codex l3r1 #5c: as in `resume_old`, the job was seen loaded or
        // loaded here; a stop before the first read is kept, not healed.
        let stopped = stopped
            || match self
                .wait_ready_seen(&version, predecessor, None, true, None, true, progress)
                .await
            {
                Ok(()) => false,
                Err(error) if error.reason() == Some("cli_stopped") => true,
                Err(error) => return Err(error),
            };
        if self.bundle_info_at(&self.paths.bundle).await?.version != version {
            return Err(unexpected());
        }
        if stopped {
            self.note_external_stop().await;
        }
        self.finish(txn, outcome, progress)
    }

    async fn cancel_version(&self, txn: &Txn) -> Result<Option<String>, GuiError> {
        let original = txn
            .from_daemon
            .as_ref()
            .map(|d| d.version.as_str())
            .unwrap_or(&txn.from);
        let Some(info) = self.cancel_bundle().await else {
            return Ok(None);
        };
        match release_cmp(&info.version, original) {
            Some(Ordering::Equal) => Ok(Some(info.version)),
            Some(Ordering::Greater) => {
                let live = self.adapters.daemon.retained_store_schema();
                // The installed bundle can change while the consent dialog is open.
                if live.is_none_or(|schema| info.store_schema > schema)
                    && (!self.adapters.host.confirm_schema(live, &info).await?
                        || self.cancel_bundle().await.as_ref() != Some(&info))
                {
                    return Ok(None);
                }
                Ok(Some(info.version))
            }
            _ => Ok(None),
        }
    }

    async fn cancel_bundle(&self) -> Option<BundleInfo> {
        let version = self.daemon_version().await.ok()?;
        let info = self.bundle_info_at(&self.paths.bundle).await.ok()?;
        (info.version == version).then_some(info)
    }

    async fn not_starting(
        &self,
        txn: &Txn,
        progress: &mut Progress<'_>,
    ) -> Result<InstallOutcome, GuiError> {
        self.restore_enabled(txn).await?;
        self.require_previous_app(txn).await?;
        self.finish(txn, InstallOutcome::NotStarting, progress)
    }

    async fn wait_ready(
        &self,
        version: &str,
        predecessor: Option<&DaemonIdentity>,
        journal: Option<Txn>,
        require_unsealed: bool,
        expected_cdhash: Option<&str>,
        progress: &mut Progress<'_>,
    ) -> Result<(), GuiError> {
        self.wait_ready_seen(
            version,
            predecessor,
            journal,
            require_unsealed,
            expected_cdhash,
            false,
            progress,
        )
        .await
    }

    /// Wait for the daemon to serve, on [`START_BUDGET`]. Two answers use up
    /// none of it: the permission prompt, and `starting` (`StartWait`). At
    /// [`STARTING_CAP`] a daemon that is still starting has not failed, and
    /// nothing but this wait would close the update, so it goes on without
    /// the lifecycle lock.
    ///
    /// [`Self::wait_ready`]; `loaded_before`: this flow already verified
    /// the job running or loaded it itself (Codex l2r3 #3: a rollback's
    /// verified handoff, its own bootstrap, `finish_old`'s bootstrap), so
    /// the job unloaded from the first read on is someone's stop, never
    /// healed.
    #[allow(clippy::too_many_arguments)]
    async fn wait_ready_seen(
        &self,
        version: &str,
        predecessor: Option<&DaemonIdentity>,
        mut journal: Option<Txn>,
        require_unsealed: bool,
        expected_cdhash: Option<&str>,
        loaded_before: bool,
        progress: &mut Progress<'_>,
    ) -> Result<(), GuiError> {
        let clock = &self.adapters.clock;
        let details = journal
            .as_ref()
            .map(|txn| self.store.install_details(txn))
            .transpose()?
            .unwrap_or_default();
        let since = details
            .start_requested_ms
            .map(|ms| SystemTime::UNIX_EPOCH + Duration::from_millis(ms))
            .unwrap_or_else(|| clock.now());
        let paused_at = details.permission_wait_elapsed_ms;
        // The time the app was closed is judged by the first answer.
        let mut wait = StartWait::new(clock.monotonic(), START_BUDGET, STARTING_CAP).resume(
            Duration::from_millis(paused_at.unwrap_or_default()),
            match paused_at {
                Some(_) => Duration::ZERO,
                None => clock.now().duration_since(since).unwrap_or_default(),
            },
        );
        let mut paused = paused_at.is_some();
        let mut reason = "start_timeout";
        let mut unloaded = 0_u8;
        let mut healed = false;
        // Codex l2r1 #3: nothing in this wait unloads the job or SIGTERMs a
        // daemon, so once the job was seen loaded (or a run ended on SIGTERM
        // after `baseline`), an unloaded job is someone's stop.
        // Codex l2r2 #4: a dispatched start may have landed, and the
        // baseline is the one saved before its dispatch (a relaunched app
        // still sees a SIGTERM since then).
        let mut seen_loaded = details.loaded_seen || details.launch_dispatched || loaded_before;
        let baseline = match details.launch_baseline.clone() {
            Some(saved) => (!saved.is_empty()).then_some(saved),
            None => self.shutdown_identity().await,
        };
        let mut shown = if paused {
            UpdateState::WaitingPermission
        } else {
            UpdateState::WaitingDaemon { since }
        };
        progress(shown.clone());
        loop {
            let job = self.job().await;
            if matches!(&job, Ok(Some(_))) && !seen_loaded {
                seen_loaded = true;
                if let Some(txn) = &journal {
                    self.store
                        .edit_install(txn, None, |details| details.loaded_seen = true)?;
                }
            }
            let status = self.adapters.daemon.status().await;
            let now = clock.monotonic();
            let starting = status
                .as_ref()
                .err()
                .filter(|_| matches!(&job, Ok(Some(job)) if job.pid.is_some()))
                .and_then(UpdateState::waiting_startup);

            let looks_not_serving =
                matches!(&job, Ok(Some(job)) if job.pid.is_none()) && status.is_err();
            let mut rollback_path = None;
            let mut asking = false;
            match (job, status) {
                (Ok(Some(job)), Ok(status)) => {
                    unloaded = 0;
                    let reply_matches = job.pid.is_some() && job.pid == status_pid(&status);
                    let new_process = predecessor.is_none_or(|old| {
                        identity(&status)
                            .is_ok_and(|new| new.pid != old.pid && new.started > old.started)
                    });
                    let drain = drain_observation(&status);
                    // Codex l2r1 #7: a known running-image hash that is not
                    // the target's is never ready (a missing one proves
                    // nothing either way: older daemons, unreadable hash).
                    let other_image = expected_cdhash.is_some_and(|expected| {
                        super::registration::reports_running_hash(&status)
                            && status["cdhash"]
                                .as_str()
                                .is_some_and(|found| !found.eq_ignore_ascii_case(expected))
                    });
                    if reply_matches
                        && status["version"] == version
                        && new_process
                        && !other_image
                        && (!require_unsealed
                            || (drain == Some(DrainObservation::Absent)
                                && identity(&status).is_ok()))
                    {
                        return Ok(());
                    }
                    if journal.is_some()
                        && reply_matches
                        && status["version"] == version
                        && matches!(
                            drain,
                            Some(DrainObservation::Absent | DrainObservation::Unsealed(_))
                        )
                        && require_drain(&status).is_ok()
                    {
                        rollback_path = Some("sealed");
                    }
                    reason = if !reply_matches || !new_process {
                        "daemon_identity"
                    } else if status["version"] != version {
                        "daemon_version"
                    } else if other_image {
                        "daemon_cdhash"
                    } else {
                        "draining"
                    };
                }
                (Ok(Some(job)), Err(e))
                    if job.pid.is_some()
                        && waiting_permission(&e)
                        && (journal.is_some() || self.store.load()?.is_some()) =>
                {
                    if !paused {
                        // It answers, so an app opened again on the prompt
                        // charges nothing for the time it was closed.
                        wait.read(now, true);
                        if let Some(txn) = &mut journal {
                            self.install_phase(txn, Phase::WaitingPermission, |details| {
                                details.permission_wait_elapsed_ms =
                                    Some(duration_millis(wait.spent()));
                            })?;
                        }
                        shown = UpdateState::WaitingPermission;
                        progress(shown.clone());
                    }
                    paused = true;
                    // An unanswered macOS prompt can wait for ever: let go
                    // of the lifecycle lock across the sleep whenever an
                    // open transaction owns the daemon (Codex r3 #4: not only
                    // when this caller journals the phase). `journal` decides
                    // only the `WaitingPermission` phase write.
                    let ticket = self.let_go()?;
                    clock.sleep(POLL).await;
                    self.take_back(ticket).await?;
                    continue;
                }
                (Ok(Some(job)), Err(e)) if job.pid.is_some() && waiting_permission(&e) => {
                    // No open transaction owns the daemon, so nothing may
                    // let go of the lock: the wait is not paused and the
                    // start budget bounds it (Codex r3 #4).
                    reason = "waiting_permission";
                    asking = true;
                }
                (_, Err(e)) if e.reason() == Some("store_unavailable") => {
                    reason = "store_unavailable";
                }
                (Err(e), _) if e.reason() == Some("update_agent_identity") => {
                    progress(UpdateState::DaemonFailed {
                        reason: "update_agent_identity".into(),
                    });
                    return Err(e);
                }
                (Ok(None), Err(_)) => {
                    unloaded = unloaded.saturating_add(1);
                    if unloaded >= 2 {
                        if healed {
                            progress(UpdateState::DaemonFailed {
                                reason: "agent_removed".into(),
                            });
                            return Err(GuiError::new(
                                Code::Busy,
                                "The daemon's launch agent was removed after the update",
                                json!({ "reason": "agent_removed" }),
                            ));
                        }
                        // Codex l2r1 #3: a stop by a CLI that records no
                        // intent is not healed either.
                        if seen_loaded || self.sigterm_since(baseline.clone()).await {
                            progress(UpdateState::DaemonFailed {
                                reason: "cli_stopped".into(),
                            });
                            return Err(super::registration::cli_stopped());
                        }
                        // Codex r3 #1: two unloaded reads may be a CLI
                        // stop; the heal runs under the launch gate and
                        // honors a recorded stop. Codex l2r2 #4: journaled
                        // like the start itself when this wait owns a txn.
                        let healing = match &journal {
                            Some(txn) => self.launch_journaled(txn).await,
                            None => self.bootstrap().await,
                        };
                        if let Err(error) = healing {
                            if error.reason() == Some("cli_stopped") {
                                progress(UpdateState::DaemonFailed {
                                    reason: "cli_stopped".into(),
                                });
                            }
                            return Err(error);
                        }
                        healed = true;
                        unloaded = 0;
                    }
                }
                _ => {
                    unloaded = 0;
                }
            }
            if paused {
                paused = false;
                wait.skip(now);
                if let Some(txn) = &mut journal {
                    self.install_phase(txn, Phase::WaitingDaemon, |details| {
                        details.permission_wait_elapsed_ms = None;
                        details.start_requested_ms = Some(
                            unix_millis(clock.now()).saturating_sub(duration_millis(wait.spent())),
                        );
                    })?;
                }
            }
            wait.read(now, starting.is_some());
            let still_starting = starting.is_some() || wait.capped();
            let state = match starting {
                _ if asking => UpdateState::WaitingPermission,
                Some(starting) => starting,
                None => UpdateState::WaitingDaemon { since },
            };
            if state != shown {
                shown = state;
                progress(shown.clone());
            }
            if wait.left().is_zero() && still_starting {
                let ticket = self.let_go()?;
                if ticket.is_none() {
                    // No open transaction: as for the prompt above, nothing
                    // may let go of the lock, so the wait ends here.
                    progress(
                        shown
                            .pending()
                            .unwrap_or(UpdateState::StartupPending { stage: None }),
                    );
                    return Err(GuiError::still_starting());
                }
                clock.sleep(POLL).await;
                self.take_back(ticket).await?;
                continue;
            }
            if wait.left().is_zero() {
                // Codex l3r3 #3: a frozen CLI stop can land inside the final
                // status RPC (the poll's job read saw the job, the call
                // failed), leaving the deadline with no absent read. Confirm
                // the registration first: absent on two reads after the job
                // was seen loaded (or a SIGTERM since the baseline) is that
                // stop, never a timeout a shipped restored app restarts.
                if !healed
                    && matches!(self.job().await, Ok(None))
                    && matches!(self.job().await, Ok(None))
                    && (seen_loaded || self.sigterm_since(baseline.clone()).await)
                {
                    progress(UpdateState::DaemonFailed {
                        reason: "cli_stopped".into(),
                    });
                    return Err(super::registration::cli_stopped());
                }
                progress(UpdateState::DaemonFailed {
                    reason: reason.into(),
                });
                // The rollback probe has its own five-second window, even when
                // the App was relaunched after the entire startup budget elapsed.
                if journal.is_some() && looks_not_serving && self.can_offer_not_serving().await {
                    rollback_path = Some("not_serving");
                }
                return Err(GuiError::new(
                    Code::Busy,
                    "The daemon didn't come back after the update",
                    json!({ "reason": reason, "rollback_path": rollback_path }),
                ));
            }
            clock.sleep(POLL.min(wait.left())).await;
        }
    }

    /// The shutdown record's identity now, when the daemon names its
    /// config dir.
    async fn shutdown_identity(&self) -> Option<String> {
        let dir = self.adapters.daemon.config_dir()?;
        blocking(move || Ok(super::registration::last_shutdown_identity(&dir)))
            .await
            .ok()
            .flatten()
    }

    /// Codex l2r1 #3: a daemon run ended on SIGTERM after `baseline` was
    /// read (its early-SIGTERM record). A failed read counts as one.
    async fn sigterm_since(&self, baseline: Option<String>) -> bool {
        let Some(dir) = self.adapters.daemon.config_dir() else {
            return false;
        };
        blocking(move || {
            use super::registration::{last_shutdown_identity, last_shutdown_mode};
            Ok(last_shutdown_mode(&dir).as_deref() == Some("sigterm")
                && last_shutdown_identity(&dir) != baseline)
        })
        .await
        .unwrap_or(true)
    }

    async fn can_offer_not_serving(&self) -> bool {
        for sample in 0..2 {
            if sample != 0 {
                self.adapters.clock.sleep(NO_PID_GAP).await;
            }
            if !matches!(self.stop_sample().await, Ok(Some((job, true))) if job.pid.is_none()) {
                return false;
            }
        }
        true
    }

    fn finish(
        &self,
        txn: &Txn,
        outcome: InstallOutcome,
        progress: &mut Progress<'_>,
    ) -> Result<InstallOutcome, GuiError> {
        let state = match outcome {
            InstallOutcome::Updated => UpdateState::Done,
            InstallOutcome::Cancelled | InstallOutcome::Interrupted { .. } => {
                UpdateState::Cancelled
            }
            InstallOutcome::NotStarting => UpdateState::NotStarting,
            InstallOutcome::Unchanged => UpdateState::InstallFailedUnchanged,
            InstallOutcome::Restored => UpdateState::Restored {
                from: txn.from.clone(),
            },
            InstallOutcome::BootoutFailed => UpdateState::BootoutFailed,
            InstallOutcome::ExternallyUpdated { .. } => UpdateState::Idle,
            _ => return Err(unexpected()),
        };
        self.store.clear(txn)?;
        progress(state);
        Ok(outcome)
    }
}

impl Job {
    fn parse(dump: &str, plist: &Path, program: &Path) -> Result<Self, GuiError> {
        let parse_error = || {
            problem(
                Code::InvalidInput,
                "update_agent_identity",
                "Cannot verify the loaded launch agent's plist, program or process",
            )
        };
        let path = scope::loaded_path(dump).ok_or_else(parse_error)?;
        let mut fields = std::collections::BTreeMap::new();
        let mut depth = 0i32;
        for line in dump.lines().map(str::trim) {
            if line.starts_with('}') {
                depth -= 1;
                if depth < 0 {
                    return Err(parse_error());
                }
                continue;
            }
            if depth == 1
                && let Some((key, value)) = line.split_once(" = ")
            {
                fields.insert(key.trim(), value.trim());
            }
            if line.ends_with('{') {
                depth += 1;
            }
        }
        let job_program = fields.get("program").ok_or_else(parse_error)?;
        if depth != 0
            || scope::anchored(Path::new(&path)) != scope::anchored(plist)
            || scope::anchored(Path::new(job_program)) != scope::anchored(program)
        {
            return Err(parse_error());
        }
        let pid = fields
            .get("pid")
            .map(|n| {
                n.parse::<u32>()
                    .ok()
                    .filter(|&pid| pid != 0)
                    .ok_or_else(parse_error)
            })
            .transpose()?;
        if pid.is_none() && fields.get("state") == Some(&"running") {
            return Err(parse_error());
        }
        let signal = fields
            .get("last terminating signal")
            .and_then(|value| value.rsplit(':').next()?.trim().parse::<u32>().ok());
        let last_exit = if signal.is_some_and(|signal| signal > 0) {
            Some(LastExit::Failed)
        } else {
            fields.get("last exit code").and_then(|value| {
                let code = value.split(':').next()?.trim().parse::<i32>().ok()?;
                Some(if code == 0 {
                    LastExit::Clean
                } else {
                    LastExit::Failed
                })
            })
        };
        let exit_timeout = fields
            .get("exit timeout")
            .and_then(|n| n.parse::<u32>().ok())
            .map(|s| Duration::from_secs(u64::from(s)));
        Ok(Self {
            pid,
            last_exit,
            exit_timeout,
        })
    }
}

/// Absence and a verifier-confirmed invalid signature permit restoration.
/// A permission failure, verifier failure or changing path proves neither.
fn inspect_bundle(bundles: &dyn BundleOps, path: &Path) -> Result<Option<BundleInfo>, GuiError> {
    let access_error = |e| {
        problem(
            Code::Unknown,
            "update_bundle_inspection",
            format!("Cannot inspect the installed app: {e}"),
        )
    };
    let before = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => meta,
        Ok(_) => return Err(unexpected()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(access_error(e)),
    };
    let result = match bundles.codesign_verify(path) {
        Ok(()) => bundles.read_info_plist(path).map(Some),
        Err(e) if e.code == Code::CheckFailed.as_str() && e.reason() == Some("bad_codesign") => {
            Ok(None)
        }
        Err(e) => Err(e),
    };
    let after = fs::symlink_metadata(path).map_err(access_error)?;
    if !after.is_dir()
        || before.dev() != after.dev()
        || before.ino() != after.ino()
        || before.modified().map_err(access_error)? != after.modified().map_err(access_error)?
    {
        return Err(problem(
            Code::Busy,
            "update_bundle_inspection",
            "The installed app changed during verification",
        ));
    }
    result
}

fn launchctl_exited_nonzero(error: &GuiError, step: &str) -> bool {
    error.reason() == Some("launchctl_failed")
        && error.detail["step"] == step
        && error.detail["status"].as_i64().is_some_and(|n| n != 0)
}

fn bootout_preflight_failed(error: &GuiError) -> bool {
    crate::service::pre_dispatch_error(error)
}

fn disable_settled(error: &GuiError) -> bool {
    launchctl_exited_nonzero(error, "disable") || crate::service::pre_dispatch_error(error)
}

fn transient_stop_probe(error: &GuiError) -> bool {
    matches!(
        error.reason(),
        Some("launchctl_failed" | "update_daemon_probe")
    )
}

/// The updater targets stable releases only.
fn release_cmp(left: &str, right: &str) -> Option<Ordering> {
    fn release(text: &str) -> Option<[u64; 3]> {
        let mut parts = text.split('.');
        let mut version = [0; 3];
        for component in &mut version {
            let s = parts.next()?;
            if !s.bytes().all(|b| b.is_ascii_digit()) || (s.len() > 1 && s.starts_with('0')) {
                return None;
            }
            *component = s.parse().ok()?;
        }
        parts.next().is_none().then_some(version)
    }
    Some(release(left)?.cmp(&release(right)?))
}

async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, GuiError> + Send + 'static,
) -> Result<T, GuiError> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|e| GuiError::internal(format!("Update operation failed: {e}")))?
}

fn status_pid(status: &Value) -> Option<u32> {
    u32::try_from(status["pid"].as_u64()?)
        .ok()
        .filter(|&pid| pid != 0)
}

fn identity(status: &Value) -> Result<DaemonIdentity, GuiError> {
    let pid = status_pid(status).ok_or_else(daemon_identity)?;
    let started = status["started"]
        .as_str()
        .and_then(|s| strata_types::serde_rfc3339::parse(s).ok())
        .ok_or_else(daemon_identity)?;
    let version = status["version"]
        .as_str()
        .ok_or_else(daemon_identity)?
        .into();
    Ok(DaemonIdentity {
        pid,
        started,
        version,
    })
}

fn require_drain(status: &Value) -> Result<(), GuiError> {
    if status["features"]
        .as_array()
        .is_some_and(|features| features.iter().any(|f| f == "daemon.drain"))
    {
        Ok(())
    } else {
        Err(GuiError::new(
            Code::Unsupported,
            "This daemon can't be updated safely from the app",
            json!({"reason": "daemon_too_old", "feature": "daemon.drain"}),
        ))
    }
}

fn drain_observation(status: &Value) -> Option<DrainObservation<'_>> {
    let value = status.get("draining")?;
    if value.is_null() {
        return Some(DrainObservation::Absent);
    }
    let id = value
        .get("lease_id")?
        .as_str()
        .filter(|id| !id.is_empty())?;
    match value.get("sealed")?.as_bool()? {
        false
            if value.get("then")?.is_null()
                && strata_types::serde_rfc3339::parse(value.get("expires_at")?.as_str()?)
                    .is_ok() =>
        {
            Some(DrainObservation::Unsealed(id))
        }
        true if value.get("expires_at")?.is_null()
            && matches!(
                value.get("then")?.as_str(),
                Some("stop" | "restart" | "hold")
            ) =>
        {
            Some(DrainObservation::Sealed)
        }
        _ => None,
    }
}

fn next_drain_step(
    observed: DrainObservation<'_>,
    lease: Option<&LiveLease>,
    idle: bool,
    now: std::time::Instant,
) -> Result<DrainStep, GuiError> {
    match observed {
        DrainObservation::Absent => Ok(DrainStep::Acquire),
        DrainObservation::Unsealed(id) if lease.is_some_and(|live| live.id == id) => {
            if lease.is_some_and(|live| now >= live.renew_at) {
                Ok(DrainStep::Renew)
            } else if idle {
                Ok(DrainStep::Seal)
            } else {
                Ok(DrainStep::Wait)
            }
        }
        DrainObservation::Unsealed(_) => Err(problem(
            Code::Busy,
            "draining",
            "The daemon already has a drain lease",
        )),
        DrainObservation::Sealed => Err(problem(
            Code::Busy,
            "daemon_already_sealed",
            "The daemon is already stopping",
        )),
    }
}

fn valid_lease_grant(id: Option<&str>, renew: Option<&str>) -> bool {
    id.is_some_and(|id| !id.is_empty() && renew.is_none_or(|old| id == old))
}

fn invalid_drain_status() -> GuiError {
    problem(
        Code::InvalidInput,
        "invalid_drain_status",
        "The daemon did not report a valid drain lease status",
    )
}

fn cleanup_uncertain() -> GuiError {
    problem(
        Code::Unknown,
        "drain_release_unconfirmed",
        "Drain lease cleanup is uncertain",
    )
}

fn replacement(old: &DaemonIdentity, new: &DaemonIdentity) -> bool {
    new.started > old.started || (new.pid != old.pid && new.started == old.started)
}

fn store_schema(status: &Value) -> Option<u32> {
    status["store_schema"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
}

fn retain_target(attempt: &mut RollbackAttempt, reason: TargetRecovery) {
    attempt.phase = RollbackPhase::StartingTarget;
    attempt.target_recovery = Some(reason);
}

fn report_draining(status: &Value, waited: Duration, progress: &mut Progress<'_>) -> bool {
    // The daemon's own seal check, or the legacy view for an older daemon.
    if let Ok(view) = strata_client::drain_idle(status) {
        progress(super::drain_wait::draining(&view, waited, false));
        return view.idle;
    }
    let inflight = list(status, "inflight");
    let background: Vec<_> = list(status, "holds")
        .into_iter()
        .filter(|hold| hold["origin"] == "background")
        .collect();
    let idle = inflight.is_empty() && background.is_empty();
    progress(UpdateState::Draining {
        inflight,
        background,
        blockers: Vec::new(),
        waited_s: waited.as_secs() / 5 * 5,
        hidden: false,
    });
    idle
}

fn list(status: &Value, field: &str) -> Vec<Value> {
    status[field].as_array().cloned().unwrap_or_default()
}

fn waiting_permission(error: &GuiError) -> bool {
    // Same TCC classification as service::classify.
    error.reason() == Some("store_unavailable")
        && matches!(
            error.detail["last_error"]["detail"]["errno"].as_i64(),
            Some(1 | 4 | 13)
        )
}

fn unix_millis(time: SystemTime) -> u64 {
    duration_millis(
        time.duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default(),
    )
}

fn duration_millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn fence_uncertain(progress: &mut Progress<'_>) -> InstallOutcome {
    progress(UpdateState::FenceUncertain);
    InstallOutcome::FenceUncertain
}

fn problem(code: Code, reason: &str, message: impl Into<String>) -> GuiError {
    GuiError::new(code, message, json!({ "reason": reason }))
}

fn schema_older() -> GuiError {
    problem(
        Code::Unsupported,
        "update_schema_older",
        "The update cannot open the current store schema",
    )
}

pub(super) fn require_schema_ack(
    live: Option<u32>,
    target: &BundleInfo,
    acknowledged: Option<u32>,
) -> Result<(), GuiError> {
    if live.is_some_and(|live| live > target.store_schema) {
        return Err(schema_older());
    }
    if live.is_none_or(|live| live < target.store_schema)
        && acknowledged != Some(target.store_schema)
    {
        return Err(GuiError::new(
            Code::NotConfirmed,
            "Confirm the verified store schema change",
            json!({
                "reason":"schema_acknowledgement_required", "from_schema":live, "to_schema":target.store_schema
            }),
        ));
    }
    Ok(())
}

fn lifecycle_busy() -> GuiError {
    problem(
        Code::Busy,
        "update_in_flight",
        "An update or daemon operation is already in progress",
    )
}

fn unexpected() -> GuiError {
    problem(
        Code::InvalidInput,
        "update_txn_unexpected",
        "The installed app or daemon differs from the update transaction",
    )
}

fn gate(
    dir: Option<&Path>,
    service: &dyn ServiceManager,
    dispatch: impl FnOnce() -> Result<(), GuiError>,
) -> Result<(), GuiError> {
    match dir {
        Some(dir) => crate::update::registration::gated_launch(dir, service, dispatch),
        None => dispatch(),
    }
}

fn agent_disabled() -> GuiError {
    problem(
        Code::Unsupported,
        "agent_disabled",
        "The daemon's launch agent is disabled",
    )
}

fn daemon_identity() -> GuiError {
    problem(
        Code::InvalidInput,
        "daemon_identity",
        "The answering daemon does not match the bundled launch agent",
    )
}

/// The first release whose startup reads the registration stamp (v0.3.6
/// update/registration.rs; v0.3.5 has no such file). An unreadable version
/// counts as a reader.
const HANDOFF_STAMP_READER: &str = "0.3.6";

fn reads_handoff_stamp(version: &str) -> bool {
    #[cfg(test)]
    if let Some(forced) = FROM_READS_STAMP.with(std::cell::Cell::get) {
        return forced;
    }
    !matches!(
        release_cmp(version, HANDOFF_STAMP_READER),
        Some(Ordering::Less)
    )
}

fn handoff_unrecorded(from: &str, error: &GuiError) -> GuiError {
    GuiError::new(
        Code::Unknown,
        format!(
            "GIT STRATA {from} is restored, but the rollback could not be finished for it: \
             {} Fix that, then choose Roll Back again.",
            error.message
        ),
        json!({"reason": "update_handoff_unrecorded", "from": from}),
    )
}

fn not_quiescent() -> GuiError {
    problem(
        Code::Busy,
        "update_not_quiescent",
        "Cannot verify that the bundled daemon is stopped",
    )
}

#[cfg(test)]
thread_local! {
    /// Tests of the restored App's own handoff wait: an outgoing App left
    /// the journal at `Relaunching` (a restored App at or after
    /// `STOP_AWARE_HANDOFF`).
    static HOLD_HANDOFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Whether the transaction's `from` release reads the registration
    /// stamp, overriding its version (the harness restores "0.3.0").
    static FROM_READS_STAMP: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// What [`InstallCoordinator::start_without_fence`] did.
enum Resume {
    /// The job already serves.
    Serving,
    /// It kickstarted the loaded job or bootstrapped the unloaded one.
    Started,
    /// The job is unloaded after an earlier recovery's start landed
    /// (`resume_landed`, Codex l3r2 #3b): someone stopped it.
    StoppedAfterLanding,
}

/// What [`InstallCoordinator::needs_bootstrap`] found on its second read.
enum StartNeed {
    /// The job is registered.
    Loaded,
    /// The job is not registered, and was not on the first read either.
    Unloaded,
    /// The first read saw the job and the second did not (Codex l3r2 #3a):
    /// a stop, with the shutdown record seen before the first read.
    StoppedSinceRead { baseline: Option<String> },
}

#[cfg(test)]
pub(in crate::update) mod tests;
