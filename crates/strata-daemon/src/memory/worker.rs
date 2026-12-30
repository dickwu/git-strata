//! One optional observer. The offer side never touches disk or waits for
//! the worker. The consumer owns the rotation and takes background admission
//! only while it has work.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

#[cfg(feature = "test-seams")]
use strata_types::PlanId;
use strata_types::{BlobId, Code, PublishPlan, RepoName, RunId, StrataError};

use super::edition::write::Step;
use super::format::Projection;
use super::pending::{CAPACITY, LIFETIME, Locator, Pending, Record, Root};
use super::vault;
use crate::{Result, startup::Core};

const BATCH: usize = 16;
const FIRST: Duration = Duration::from_secs(1);
const MAX_DELAY: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Retry {
    due: Option<Instant>,
    delay: Duration,
}

impl Retry {
    fn ready(&self, now: Instant) -> bool {
        self.due.is_none_or(|at| now >= at)
    }

    fn defer(&mut self, now: Instant) {
        self.delay = (self.delay * 2).clamp(FIRST, MAX_DELAY);
        self.due = Some(now + self.delay);
    }
}

#[derive(Default)]
struct Inbox {
    running: bool,
    queue: VecDeque<Offer>,
    pending: BTreeSet<String>,
    failures: VecDeque<(BlobId, &'static str)>,
}

struct Offer {
    name: String,
    item: Arc<Locator>,
    retry: Retry,
}

impl Inbox {
    fn remember(&mut self, id: &BlobId, reason: Option<&'static str>) {
        self.failures.retain(|(key, _)| key != id);
        if let Some(reason) = reason {
            if self.failures.len() == CAPACITY {
                self.failures.pop_front();
            }
            self.failures.push_back((id.clone(), reason));
        }
    }
}

pub(crate) struct Observer {
    root: Option<Root>,
    inbox: Mutex<Inbox>,
}

impl Observer {
    pub(crate) fn new(root: &Path) -> Self {
        Self {
            root: Root::open(root).ok(),
            inbox: Mutex::default(),
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, Inbox> {
        self.inbox.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The caller has stored this plan. Take only the run hint from the
    /// client, and include landed selectors in the single-session check.
    pub(crate) fn observe(
        &self,
        catalog: &crate::catalog::Catalog,
        run: &RunId,
        plan: &PublishPlan,
    ) {
        let Some(root) = &self.root else { return };
        let mut sources = plan
            .repos
            .iter()
            .flat_map(|repo| &repo.batches)
            .map(|batch| &batch.session)
            .chain(plan.landed.iter().map(|path| &path.session));
        let Some(session) = sources.next() else {
            return;
        };
        if sources.any(|other| other != session) {
            return;
        }
        if let Ok(item) = Locator::capture(
            catalog,
            root,
            run.clone(),
            plan.id.clone(),
            session.clone(),
            plan.repos.iter().map(|repo| &repo.repo),
            plan.created,
        ) {
            self.offer(item);
        }
    }

    fn offer(&self, item: Locator) -> bool {
        let name = item.name();
        let Ok(mut inbox) = self.inbox.try_lock() else {
            return false;
        };
        if !inbox.running {
            return false;
        }
        if inbox.pending.contains(&name) || inbox.queue.iter().any(|q| q.name == name) {
            return true;
        }
        if inbox.queue.len() >= CAPACITY {
            for id in item.repos.values() {
                inbox.remember(id, Some("memory_queue_full"));
            }
            return false;
        }
        inbox.queue.push_back(Offer {
            name,
            item: Arc::new(item),
            retry: Retry::default(),
        });
        true
    }
}

#[cfg(feature = "test-seams")]
impl Core {
    /// Supply only locator inputs, never candidate facts or a destination.
    pub fn offer_memory_for_test(
        &self,
        run: RunId,
        plan: PlanId,
        session: strata_types::SessionId,
        repos: &[RepoName],
        created: SystemTime,
    ) -> bool {
        let _pin = self.admit();
        let (Some(root), Ok(catalog)) = (&self.memory.root, self.snapshot()) else {
            return false;
        };
        Locator::capture(catalog, root, run, plan, session, repos, created)
            .is_ok_and(|item| self.memory.offer(item))
    }

    pub fn memory_running_for_test(&self) -> bool {
        self.memory.lock_state().running
    }

    pub fn memory_failure_for_test(&self, repo: &RepoName) -> Option<&'static str> {
        let id = super::pending::binding_id(self.catalog.current().gits.binding(repo)?).ok()?;
        self.memory
            .lock_state()
            .failures
            .iter()
            .find(|(k, _)| *k == id)
            .map(|(_, reason)| *reason)
    }

    pub fn memory_queue_for_test(&self) -> usize {
        self.memory.lock_state().queue.len()
    }
}

/// Per-pass fixture seams. No process-wide fault switch.
#[cfg(feature = "test-seams")]
pub enum Event<'a> {
    Admitted,
    Staged,
    Poll(&'a PlanId),
    Write(&'a RepoName, Step),
    Retire(&'a PlanId),
}

#[cfg(feature = "test-seams")]
type Hook<'a> = dyn FnMut(Event<'_>) -> io::Result<()> + 'a;
#[cfg(not(feature = "test-seams"))]
type Hook<'a> = ();

struct Slot {
    name: String,
    retry: Retry,
}

pub struct Worker<'a> {
    core: &'a Core,
    root: &'a Root,
    slots: VecDeque<Slot>,
    scanned: bool,
    retry: Retry,
    last_warning: Option<Instant>,
}

impl Drop for Worker<'_> {
    fn drop(&mut self) {
        let mut inbox = self.core.memory.lock_state();
        inbox.running = false;
        inbox.queue.clear();
        inbox.pending.clear();
    }
}

impl<'a> Worker<'a> {
    /// Exactly one consumer, whether the daemon runs it or a fixture steps
    /// it manually. An unavailable root disables memory alone.
    pub fn attach(core: &'a Core) -> Option<Self> {
        let root = core.memory.root.as_ref()?;
        let mut inbox = core.memory.lock_state();
        if inbox.running {
            return None;
        }
        inbox.running = true;
        Some(Self {
            core,
            root,
            slots: VecDeque::new(),
            scanned: false,
            retry: Retry::default(),
            last_warning: None,
        })
    }

    fn warn(&mut self, reason: &'static str, now: Instant) {
        if self
            .last_warning
            .is_none_or(|t| now.duration_since(t) >= MAX_DELAY)
        {
            self.last_warning = Some(now);
            tracing::warn!(reason, "project memory observation deferred or retired");
        }
    }

    fn failed(&mut self, item: &Locator, reason: &'static str, now: Instant) {
        let mut inbox = self.core.memory.lock_state();
        for id in item.repos.values() {
            inbox.remember(id, Some(reason));
        }
        drop(inbox);
        self.warn(reason, now);
    }

    fn due(&self, now: Instant) -> bool {
        if !self.retry.ready(now) {
            return false;
        }
        !self.scanned
            || self.slots.iter().any(|slot| slot.retry.ready(now))
            || (self.slots.len() < CAPACITY
                && self
                    .core
                    .memory
                    .lock_state()
                    .queue
                    .iter()
                    .any(|q| q.retry.ready(now)))
    }

    /// One deterministic pass. Wall time governs durable expiry, monotonic
    /// time governs retries. A failed pass rediscovers the committed files.
    pub fn pass(
        &mut self,
        wall: SystemTime,
        now: Instant,
        stop: &dyn Fn() -> bool,
        #[cfg(feature = "test-seams")] mut hook: impl FnMut(Event<'_>) -> io::Result<()>,
    ) {
        if stop() || !self.due(now) {
            return;
        }
        #[cfg(not(feature = "test-seams"))]
        let mut hook = ();
        let result = catch_unwind(AssertUnwindSafe(|| self.work(wall, now, stop, &mut hook)))
            .map_err(|_| "memory_io")
            .and_then(|result| result.map_err(|e| reason(&e)));
        if let Err(why) = result {
            self.warn(why, now);
            self.scanned = false;
            self.retry.defer(now);
        } else {
            self.retry = Retry::default();
        }
    }

    fn work(
        &mut self,
        wall: SystemTime,
        now: Instant,
        stop: &dyn Fn() -> bool,
        hook: &mut Hook<'_>,
    ) -> Result<()> {
        let Some(pass) = self.core.drain.background("memory_observe") else {
            return Ok(());
        };
        let halt = || stop() || pass.should_yield();
        #[cfg(feature = "test-seams")]
        hook(Event::Admitted).map_err(vault::io_error)?;
        if halt() {
            return Ok(());
        }
        let _pin = self.core.admit();
        let create = !self.core.memory.lock_state().queue.is_empty();
        let Some(mut disk) = Pending::open(self.core, self.root, create)? else {
            self.scanned = true;
            self.slots.clear();
            self.core.memory.lock_state().pending.clear();
            return Ok(());
        };
        self.persist(&mut disk, wall, now, &halt, hook);
        self.scanned = true;
        self.slots.retain(|slot| disk.names.contains(&slot.name));
        let known: BTreeSet<_> = self.slots.iter().map(|slot| slot.name.clone()).collect();
        for name in disk.names.difference(&known) {
            self.slots.push_back(Slot {
                name: name.clone(),
                retry: Retry::default(),
            });
        }
        self.core
            .memory
            .lock_state()
            .pending
            .clone_from(&disk.names);

        let mut budget = BATCH;
        for _ in 0..self.slots.len() {
            if budget == 0 || halt() {
                break;
            }
            let Some(mut slot) = self.slots.pop_front() else {
                break;
            };
            if slot.retry.ready(now) {
                budget -= 1;
                slot.retry.defer(now);
                match self.process(&mut disk, &mut slot, wall, now, &halt, hook) {
                    Ok(true) => {
                        self.core.memory.lock_state().pending.remove(&slot.name);
                        continue;
                    }
                    Ok(false) => (),
                    Err(e) => self.warn(reason(&e), now),
                }
            }
            self.slots.push_back(slot);
        }
        Ok(())
    }

    fn persist(
        &mut self,
        disk: &mut Pending<'_>,
        wall: SystemTime,
        now: Instant,
        halt: &dyn Fn() -> bool,
        _hook: &mut Hook<'_>,
    ) {
        // An offer may have arrived before the restart scan, even when the
        // directory is full. The original durable age wins in every case.
        {
            let mut inbox = self.core.memory.lock_state();
            inbox.pending.clone_from(&disk.names);
            inbox.queue.retain(|q| {
                !disk.names.contains(&q.name)
                    && !wall
                        .duration_since(q.item.created)
                        .is_ok_and(|age| age >= LIFETIME)
            });
        }
        for _ in 0..BATCH {
            if halt() || disk.names.len() == CAPACITY {
                break;
            }
            let next = self
                .core
                .memory
                .lock_state()
                .queue
                .iter()
                .enumerate()
                .find(|(_, q)| q.retry.ready(now))
                .map(|(index, q)| (index, q.item.clone()));
            let Some((index, item)) = next else { break };
            // Release the inbox before I/O. Producers can only append, so
            // this index remains valid until the single consumer removes it.
            let saved = disk.save(&item, || {
                #[cfg(feature = "test-seams")]
                _hook(Event::Staged).map_err(vault::io_error)?;
                Ok(())
            });
            let mut inbox = self.core.memory.lock_state();
            let Some(mut offer) = inbox.queue.remove(index) else {
                break;
            };
            if let Err(e) = saved {
                offer.retry.defer(now);
                inbox.queue.push_back(offer);
                drop(inbox);
                self.failed(&item, reason(&e), now);
            } else {
                inbox.pending.insert(offer.name);
            }
        }
    }

    /// Verify the entire source afresh on every attempt, including after
    /// partial fan-out. Only true means that retirement has finished.
    fn process(
        &mut self,
        disk: &mut Pending<'_>,
        slot: &mut Slot,
        wall: SystemTime,
        now: Instant,
        halt: &dyn Fn() -> bool,
        hook: &mut Hook<'_>,
    ) -> Result<bool> {
        let record = disk.read(&slot.name)?;
        let item = &record.locator;
        let age = wall
            .duration_since(item.created)
            .map_err(|_| vault::changed())?;
        // Neither an old timestamp nor a temporary name proves ownership.
        // The catalog can still hold the previous handle after a replacement.
        let bindings = item.bindings(self.core)?;
        let catalog = self.core.snapshot()?;
        for (repo, expected) in &bindings {
            if halt() {
                return Ok(false);
            }
            if super::Binding::checked(self.core, catalog, repo) != Some(expected) {
                return Err(super::format::identity());
            }
        }
        if age >= LIFETIME || slot.name.starts_with('.') {
            // An interrupted, unpublished file is never a polling source.
            return Self::retire(disk, &record, halt, hook);
        }
        // Never let a long retry interval extend the observation window.
        slot.retry.due = Some(now + slot.retry.delay.min(LIFETIME - age));
        disk.confirm(&record)?;
        #[cfg(feature = "test-seams")]
        hook(Event::Poll(&item.plan)).map_err(vault::io_error)?;
        if halt() {
            return Ok(false);
        }
        match self.core.verified_memory(
            &self.root.dir.fd,
            &item.run,
            &item.session,
            &item.plan,
            &bindings,
        ) {
            Ok(None) => (),
            Ok(Some(projections)) => {
                if !self.publish(disk, &record, projections, now, halt, hook)? {
                    return Ok(false);
                }
            }
            Err(e) if e.code == Code::Busy => return Ok(false),
            Err(e) => {
                let why = reason(&e);
                self.failed(item, why, now);
                if why != "memory_evidence_missing" {
                    return Ok(false);
                }
            }
        }
        Self::retire(disk, &record, halt, hook)
    }

    fn publish(
        &mut self,
        disk: &Pending<'_>,
        record: &Record,
        projections: BTreeMap<RepoName, Projection>,
        now: Instant,
        halt: &dyn Fn() -> bool,
        _hook: &mut Hook<'_>,
    ) -> Result<bool> {
        let mut settled = true;
        for (repo, projection) in projections {
            if halt() {
                return Ok(false);
            }
            disk.confirm(record)?;
            let result = disk.accounted(&repo, &projection).and_then(|present| {
                if present {
                    return Ok(());
                }
                // The writer also checks the eviction boundary under its
                // lock and recovers interrupted stages and pointer swaps.
                vault::publish(self.core, &repo, projection, |step| {
                    #[cfg(feature = "test-seams")]
                    _hook(Event::Write(&repo, step))?;
                    if matches!(step, Step::InstallRepo | Step::Switch) {
                        disk.confirm(record)
                            .map_err(|_| io::ErrorKind::Interrupted)?;
                    }
                    Ok(())
                })
                .map(|_| ())
            });
            let failure = result.as_ref().err().map(reason);
            self.core
                .memory
                .lock_state()
                .remember(&record.locator.repos[&repo], failure);
            if let Some(why) = failure {
                self.warn(why, now);
                // A conflicting fact is final. Preserve the prior edition.
                settled &= why == "memory_duplicate";
            }
        }
        Ok(settled)
    }

    fn retire(
        disk: &mut Pending<'_>,
        record: &Record,
        halt: &dyn Fn() -> bool,
        _hook: &mut Hook<'_>,
    ) -> Result<bool> {
        #[cfg(feature = "test-seams")]
        _hook(Event::Retire(&record.locator.plan)).map_err(vault::io_error)?;
        if halt() {
            return Ok(false);
        }
        disk.remove(record)?;
        Ok(true)
    }
}

/// Copy a fixed label only. A parser, Git or filesystem message can contain
/// private input, paths or identifiers.
fn reason(error: &StrataError) -> &'static str {
    let label = error.detail.as_ref().and_then(|d| d["reason"].as_str());
    crate::rpc::MEMORY_ROW_REASONS
        .iter()
        .copied()
        .chain([
            "memory_queue_full",
            "memory_evidence_missing",
            "memory_duplicate",
            "memory_cleanup",
            "memory_outcome_unknown",
        ])
        .find(|r| Some(*r) == label)
        .unwrap_or("memory_io")
}

/// Unlike the required loops, a failed thread creation simply leaves offers
/// disabled. A panic cannot unwind the daemon's scoped accept loop.
pub(crate) fn start<'scope, 'env: 'scope>(
    scope: &'scope thread::Scope<'scope, 'env>,
    core: &'scope Core,
    stop: impl Fn() -> bool + Send + 'scope,
) {
    let Some(mut worker) = Worker::attach(core) else {
        return;
    };
    let spawned = thread::Builder::new()
        .name("memory_observe".into())
        .spawn_scoped(scope, move || {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                while !stop() {
                    worker.pass(
                        SystemTime::now(),
                        Instant::now(),
                        &stop,
                        #[cfg(feature = "test-seams")]
                        |_| Ok(()),
                    );
                    thread::sleep(Duration::from_millis(50));
                }
            }));
        });
    if spawned.is_err() {
        tracing::warn!("project memory observation unavailable");
    }
}
