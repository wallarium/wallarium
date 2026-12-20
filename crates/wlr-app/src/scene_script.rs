//! One scene's bounded script supervisor, separate from render/Wayland callbacks.
//!
//! The recovery store has two deliberate owners: the supervisor is its sole live
//! mutator; the client retains the exact child/source/pin if that thread panics.
//! A poisoned store is cleanup-unconfirmed, never recovered or reported retired.

use std::{
    fmt, io,
    num::NonZeroU64,
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixStream,
    },
    sync::{
        Arc, Mutex, TryLockError,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    task::Waker,
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use rustix::event::{PollFd, PollFlags, Timespec};
use wlr_content::{PropertyModule, Vec3Slot};
use wlr_script::{
    Assignment, ClockSnapshot, Limits, PropertyId, Retirement, ScriptWorker, TickInput,
    TransactionId, Vec3, WorkerError, WorkerEvent,
};

use crate::trusted_worker::Executable;

#[derive(Debug)]
pub(crate) struct InstanceSpec {
    pub(crate) module: PropertyModule,
    pub(crate) generation: NonZeroU64,
    pub(crate) clock: ClockPolicy,
    pub(crate) max_fps: u32,
}
#[derive(Clone, Copy, Debug)]
pub(crate) enum ClockPolicy {
    Wall,
    Fixed(ClockSnapshot),
}
impl ClockPolicy {
    fn snapshot(self) -> std::result::Result<ClockSnapshot, WorkerError> {
        match self {
            Self::Fixed(clock) => Ok(clock),
            Self::Wall => {
                let elapsed = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_err(|_| WorkerError::Script(wlr_script::ScriptError::InvalidClock))?;
                let millis = u64::try_from(elapsed.as_millis())
                    .map_err(|_| WorkerError::Script(wlr_script::ScriptError::InvalidClock))?;
                ClockSnapshot::new(millis).map_err(WorkerError::Script)
            }
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Admission {
    Paused,
    Active,
}

/// Opaque owned candidate. App must validate and mutate its renderer before receipt.
#[derive(Debug)]
pub(crate) struct Batch {
    slot: Vec3Slot,
    assignment: Assignment,
}
impl Batch {
    pub(crate) fn slot(&self) -> Vec3Slot {
        self.slot
    }
    pub(crate) fn transaction(&self) -> TransactionId {
        self.assignment.transaction
    }
    pub(crate) fn rgb(&self) -> [f32; 3] {
        // Construction requires this exact checked conversion; no mutable access
        // or foreign JS handles can invalidate the fixed typed value afterwards.
        self.assignment.value.components().map(|n| n as f32)
    }
}
#[derive(Debug)]
pub(crate) enum Event {
    Assignment(Batch),
    Accepted { generation: u64, revision: u64 },
    Fault(WorkerError),
}
#[derive(Debug)]
pub(crate) struct Retired {
    pub(crate) generation: u64,
    pub(crate) module: PropertyModule,
    pub(crate) executable: Executable,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Delivery {
    slot: Vec3Slot,
    assignment: Assignment,
}
impl From<&Batch> for Delivery {
    fn from(batch: &Batch) -> Self {
        Self {
            slot: batch.slot,
            assignment: batch.assignment,
        }
    }
}
#[derive(Clone, Copy, Debug)]
struct Receipt {
    batch: Delivery,
    revision: u64,
}

/// These locks contain only fixed-sized messages, never GPU/Scene/JS resources.
struct Controls {
    stop: AtomicBool,
    active: AtomicBool,
    client_fault: AtomicU8,
    events: Mutex<Option<Event>>,
    /// Woken when the supervisor publishes an event: a paused owner, which
    /// does not poll, then takes it.
    event_waker: Mutex<Option<Waker>>,
    receipt: Mutex<Option<Receipt>>,
    wake_read: UnixStream,
    wake_write: UnixStream,
    stop_read: UnixStream,
    stop_write: UnixStream,
    #[cfg(test)]
    observations: TestObservations,
}
impl Controls {
    fn new() -> io::Result<Self> {
        let (wake_read, wake_write) = UnixStream::pair()?;
        let (stop_read, stop_write) = UnixStream::pair()?;
        for stream in [&wake_read, &wake_write, &stop_read, &stop_write] {
            stream.set_nonblocking(true)?;
        }
        Ok(Self {
            stop: AtomicBool::new(false),
            active: AtomicBool::new(false),
            client_fault: AtomicU8::new(0),
            events: Mutex::new(None),
            event_waker: Mutex::new(None),
            receipt: Mutex::new(None),
            wake_read,
            wake_write,
            stop_read,
            stop_write,
            #[cfg(test)]
            observations: TestObservations::default(),
        })
    }
    fn wake(&self) {
        if notify(&self.wake_write).is_err() {
            self.stop.store(true, Ordering::Release);
            let _ = notify(&self.stop_write);
        }
    }
    fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.active.store(false, Ordering::Release);
        let _ = notify(&self.stop_write);
    }
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }
    fn inspect_stop_fd(&self) -> io::Result<()> {
        let mut fd = [PollFd::new(&self.stop_read, PollFlags::IN)];
        rustix::event::poll(&mut fd, Some(&Timespec::default()))?;
        if !fd[0].revents().is_empty() {
            self.stop.store(true, Ordering::Release);
            self.active.store(false, Ordering::Release);
        }
        Ok(())
    }
    fn publish(&self, event: Event) {
        // The supervisor is the only producer. Fault replaces a stale candidate;
        // normal admissions below never run while this single slot is occupied.
        *self.events.lock().expect("script event slot poisoned") = Some(event);
        let waker = self
            .event_waker
            .lock()
            .expect("script event waker poisoned")
            .clone();
        // Woken outside the locks: a waker may re-enter its owner.
        if let Some(waker) = waker {
            waker.wake();
        }
    }
    fn event_pending(&self) -> bool {
        self.events
            .lock()
            .expect("script event slot poisoned")
            .is_some()
    }
    fn take_receipt(&self) -> Option<Receipt> {
        self.receipt
            .lock()
            .expect("script receipt slot poisoned")
            .take()
    }
    fn wait(&self, delay: Option<Duration>, retiring: bool) -> io::Result<()> {
        #[cfg(test)]
        {
            self.observations.waits.fetch_add(1, Ordering::Relaxed);
            self.observations
                .idle_waiting
                .store(delay.is_none(), Ordering::Release);
        }
        let result = self.wait_inner(delay, retiring);
        #[cfg(test)]
        self.observations
            .idle_waiting
            .store(false, Ordering::Release);
        result
    }
    fn wait_inner(&self, delay: Option<Duration>, retiring: bool) -> io::Result<()> {
        let timeout = delay
            .map(Timespec::try_from)
            .transpose()
            .map_err(io::Error::other)?;
        if retiring {
            // A permanently readable Stop endpoint must not busy-spin cleanup.
            // Retirement starts on the worker's SIGTERM; an interrupted wait is
            // an early wakeup, exactly like the live poll below.
            return match rustix::event::poll(&mut [], timeout.as_ref()) {
                Ok(_) | Err(rustix::io::Errno::INTR) => Ok(()),
                Err(error) => Err(error.into()),
            };
        }
        let mut fds = [
            PollFd::new(&self.stop_read, PollFlags::IN),
            PollFd::new(&self.wake_read, PollFlags::IN),
        ];
        match rustix::event::poll(&mut fds, timeout.as_ref()) {
            Ok(_) => {
                if !fds[0].revents().is_empty() {
                    self.stop.store(true, Ordering::Release);
                }
                if fds[1]
                    .revents()
                    .intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL)
                {
                    self.stop.store(true, Ordering::Release);
                }
                drain(&self.wake_read)?;
                Ok(())
            }
            Err(rustix::io::Errno::INTR) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}
fn notify(endpoint: &UnixStream) -> io::Result<()> {
    loop {
        match rustix::io::write(endpoint, &[1]) {
            Ok(1) | Err(rustix::io::Errno::AGAIN) => return Ok(()),
            Err(rustix::io::Errno::INTR) => continue,
            Ok(_) => return Err(io::ErrorKind::WriteZero.into()),
            Err(error) => return Err(error.into()),
        }
    }
}
fn drain(endpoint: &UnixStream) -> io::Result<()> {
    // Coalesced flags/one receipt carry state, not individual wake bytes. One
    // bounded read suffices; any remaining bytes keep the next poll readable.
    let mut bytes = [0; 256];
    match rustix::io::read(endpoint, &mut bytes) {
        Ok(_) | Err(rustix::io::Errno::AGAIN | rustix::io::Errno::INTR) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReapProof {
    NoChild,
    Unconfirmed,
    Reaped,
}
struct OwnedResources {
    module: Option<PropertyModule>,
    executable: Option<Executable>,
    worker: Option<ScriptWorker>,
    proof: ReapProof,
    #[cfg(test)]
    dropped: Arc<AtomicBool>,
}
#[cfg(test)]
impl Drop for OwnedResources {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::Release);
    }
}

/// Retained owner. Client operations never lock the live resource store.
#[must_use = "retain until poll_retirement returns the original recipe and pin"]
pub(crate) struct SceneScripts {
    resources: Arc<Mutex<OwnedResources>>,
    controls: Arc<Controls>,
    thread: Option<JoinHandle<()>>,
    expected_slot: Vec3Slot,
    expected_identity: PropertyId,
    generation: u64,
    delivery: Option<Delivery>,
    awaiting_ack: Option<u64>,
    pending_receipt: Option<Receipt>,
    expected_sequence: u64,
    expected_revision: u64,
    retired: bool,
}
impl fmt::Debug for SceneScripts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SceneScripts")
            .field("generation", &self.generation)
            .field("awaiting_ack", &self.awaiting_ack)
            .field("retired", &self.retired)
            .finish_non_exhaustive()
    }
}
/// A failed pre-child construction returns the unique source and executable pin.
#[derive(Debug)]
pub(crate) struct SpawnFailure {
    pub(crate) error: anyhow::Error,
    pub(crate) recipe: Retired,
}

impl SceneScripts {
    /// Owns the source but has no supervisor handle to prove retirement.
    #[cfg(test)]
    pub(crate) fn without_supervisor_for_test(
        module: PropertyModule,
        generation: u64,
    ) -> io::Result<(Self, Arc<AtomicBool>)> {
        let controls = Arc::new(Controls::new()?);
        let dropped = Arc::clone(&controls.observations.resources_dropped);
        let expected_slot = module.slot;
        let expected_identity = identity(&module);
        let resources = Arc::new(Mutex::new(OwnedResources {
            module: Some(module),
            executable: None,
            worker: None,
            proof: ReapProof::Unconfirmed,
            dropped: Arc::clone(&dropped),
        }));
        Ok((
            Self {
                resources,
                controls,
                thread: None,
                expected_slot,
                expected_identity,
                generation,
                delivery: None,
                awaiting_ack: None,
                pending_receipt: None,
                expected_sequence: 1,
                expected_revision: 0,
                retired: false,
            },
            dropped,
        ))
    }

    pub(crate) fn spawn(executable: Executable, spec: InstanceSpec) -> Result<Self> {
        Self::spawn_inner(executable, spec, Hooks::default())
    }
    fn spawn_inner(executable: Executable, spec: InstanceSpec, hooks: Hooks) -> Result<Self> {
        Self::spawn_preserving_inner(executable, spec, hooks).map_err(|failure| failure.error)
    }
    pub(crate) fn spawn_preserving(
        executable: Executable,
        spec: InstanceSpec,
    ) -> std::result::Result<Self, Box<SpawnFailure>> {
        Self::spawn_preserving_inner(executable, spec, Hooks::default())
    }
    fn spawn_preserving_inner(
        executable: Executable,
        spec: InstanceSpec,
        hooks: Hooks,
    ) -> std::result::Result<Self, Box<SpawnFailure>> {
        let setup = (|| -> Result<Controls> {
            ensure!(
                (1..=240).contains(&spec.max_fps),
                "script FPS outside 1..240"
            );
            ensure!(
                !spec.module.source.is_empty()
                    && spec.module.source.len() <= Limits::default().source_bytes,
                "script source outside 1..4MiB"
            );
            let [x, y, z] = spec.module.initial_vec3;
            Vec3::new(f64::from(x), f64::from(y), f64::from(z))?;
            Controls::new().context("creating script wake endpoints")
        })();
        let controls = match setup {
            Ok(controls) => Arc::new(controls),
            Err(error) => {
                return Err(Box::new(SpawnFailure {
                    error,
                    recipe: Retired {
                        module: spec.module,
                        executable,
                        generation: spec.generation.get(),
                    },
                }));
            }
        };
        let generation = spec.generation.get();
        let expected_slot = spec.module.slot;
        let expected_identity = identity(&spec.module);
        let clock = spec.clock;
        let cadence = Duration::from_secs_f64(1.0 / f64::from(spec.max_fps));
        let resources = Arc::new(Mutex::new(OwnedResources {
            module: Some(spec.module),
            executable: Some(executable),
            worker: None,
            proof: ReapProof::NoChild,
            // Test-only shared witness observes container destruction after panic.
            #[cfg(test)]
            dropped: Arc::clone(&controls.observations.resources_dropped),
        }));
        // These clones create the deliberate supervisor/recovery pair. No Scene
        // or JS handle is shared, and no executable File/source is cloned/reopened.
        let supervisor_resources = Arc::clone(&resources);
        let supervisor_controls = Arc::clone(&controls);
        #[cfg(test)]
        let fail_thread_spawn = hooks.fail_thread_spawn;
        let start = move || {
            thread::Builder::new()
                .name("scene-script-supervisor".into())
                .spawn(move || {
                    supervise(
                        supervisor_resources,
                        supervisor_controls,
                        generation,
                        clock,
                        cadence,
                        hooks,
                    )
                })
        };
        #[cfg(test)]
        let started = if fail_thread_spawn {
            Err(io::Error::other("controlled thread creation refusal"))
        } else {
            start()
        };
        #[cfg(not(test))]
        let started = start();
        let thread = match started {
            Ok(thread) => thread,
            Err(error) => {
                // The closure was dropped without running, so there is no child
                // or supervisor to retire. Move the original recipe back out.
                let mut owned = resources
                    .lock()
                    .expect("unstarted script resources poisoned");
                return Err(Box::new(SpawnFailure {
                    error: anyhow::Error::new(error)
                        .context("starting script supervisor before any child exists"),
                    recipe: Retired {
                        module: owned.module.take().expect("unstarted owned source"),
                        executable: owned.executable.take().expect("unstarted executable pin"),
                        generation,
                    },
                }));
            }
        };
        Ok(Self {
            resources,
            controls,
            thread: Some(thread),
            expected_slot,
            expected_identity,
            generation,
            delivery: None,
            awaiting_ack: None,
            pending_receipt: None,
            expected_sequence: 1,
            expected_revision: 0,
            retired: false,
        })
    }
    pub(crate) fn poll(&mut self) -> Result<Option<Event>> {
        self.controls
            .inspect_stop_fd()
            .context("checking priority script Stop")?;
        if self.thread.as_ref().is_some_and(JoinHandle::is_finished) && self.resources.is_poisoned()
        {
            self.controls.stop();
            bail!("script supervisor panicked with retained owner; cleanup unconfirmed");
        }
        self.flush_receipt()?;
        let event = match self.controls.events.try_lock() {
            Ok(mut slot) => slot.take(),
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Poisoned(_)) => {
                bail!("script event slot poisoned; cleanup unconfirmed")
            }
        };
        if event.is_some() {
            self.controls.wake();
        }
        let Some(event) = event else {
            return Ok(None);
        };
        match event {
            Event::Assignment(batch) => {
                if self.controls.stopped() || self.retired {
                    return Ok(None);
                }
                if batch.slot != self.expected_slot
                    || batch.transaction().generation != self.generation
                    || batch.transaction().property != self.expected_identity
                    || batch.transaction().sequence != self.expected_sequence
                    || batch.transaction().base_revision != self.expected_revision
                    || batch.assignment.value.to_f32().is_err()
                    || self.delivery.is_some()
                    || self.awaiting_ack.is_some()
                {
                    self.controls.client_fault.store(1, Ordering::Release);
                    self.controls.stop();
                    bail!("script assignment identity/credit mismatch; instance faulted");
                }
                self.delivery = Some(Delivery::from(&batch));
                Ok(Some(Event::Assignment(batch)))
            }
            Event::Accepted {
                generation,
                revision,
            } => {
                if self.controls.stopped() || self.retired {
                    return Ok(None);
                }
                if generation != self.generation || self.awaiting_ack != Some(revision) {
                    self.controls.client_fault.store(1, Ordering::Release);
                    self.controls.stop();
                    bail!("script ACK identity mismatch; instance faulted");
                }
                let Some(sequence) = self.expected_sequence.checked_add(1) else {
                    self.controls.client_fault.store(1, Ordering::Release);
                    self.controls.stop();
                    bail!("script sequence exhausted; instance faulted");
                };
                self.expected_sequence = sequence;
                self.expected_revision = revision;
                self.awaiting_ack = None;
                Ok(Some(Event::Accepted {
                    generation,
                    revision,
                }))
            }
            Event::Fault(error) => {
                self.delivery = None;
                self.awaiting_ack = None;
                self.pending_receipt = None;
                Ok(Some(Event::Fault(error)))
            }
        }
    }
    pub(crate) fn commit_receipt(&mut self, batch: Batch, revision: u64) -> Result<()> {
        if let Err(error) = self.controls.inspect_stop_fd() {
            self.controls.stop();
            return Err(error).context("checking priority Stop before script receipt");
        }
        if self.controls.stopped() || self.retired {
            bail!("script receipt refused after Stop; committed host RGB must be retained");
        }
        let delivery = Delivery::from(&batch);
        if self.delivery != Some(delivery)
            || self.awaiting_ack.is_some()
            || revision <= batch.transaction().base_revision
        {
            self.controls.client_fault.store(1, Ordering::Release);
            self.controls.stop();
            bail!("stale script receipt; committed host RGB must be retained");
        }
        self.delivery = None;
        self.awaiting_ack = Some(revision);
        self.pending_receipt = Some(Receipt {
            batch: delivery,
            revision,
        });
        self.flush_receipt()
    }

    fn flush_receipt(&mut self) -> Result<()> {
        if self.controls.stopped() || self.retired {
            self.pending_receipt = None;
            return Ok(());
        }
        let Some(receipt) = self.pending_receipt else {
            return Ok(());
        };
        match self.controls.receipt.try_lock() {
            Ok(mut slot) if slot.is_none() => {
                *slot = Some(receipt);
                self.pending_receipt = None;
                self.controls.wake();
                Ok(())
            }
            // Contention says nothing about mailbox occupancy. Retain exactly
            // one committed receipt for a later nonblocking poll; never rerender.
            Err(TryLockError::WouldBlock) => Ok(()),
            Ok(_) => {
                self.pending_receipt = None;
                self.controls.client_fault.store(2, Ordering::Release);
                self.controls.stop();
                bail!("script receipt credit busy; committed host RGB must be retained");
            }
            Err(TryLockError::Poisoned(_)) => {
                self.pending_receipt = None;
                self.controls.stop();
                bail!("script receipt slot poisoned; cleanup unconfirmed");
            }
        }
    }
    /// `waker` is woken whenever an event is published; at once if one
    /// already waits, so an event published before registration is not lost.
    pub(crate) fn set_event_waker(&self, waker: &Waker) {
        *self
            .controls
            .event_waker
            .lock()
            .expect("script event waker poisoned") = Some(waker.clone());
        if self.controls.event_pending() {
            waker.wake_by_ref();
        }
    }
    pub(crate) fn set_admission(&self, admission: Admission) {
        self.controls
            .active
            .store(admission == Admission::Active, Ordering::Release);
        self.controls.wake();
    }
    pub(crate) fn request_stop(&self) {
        self.controls.stop();
    }
    pub(crate) fn signal_stop_fd(&self) -> io::Result<OwnedFd> {
        self.controls.stop_write.as_fd().try_clone_to_owned()
    }
    pub(crate) fn poll_retirement(&mut self) -> Result<Option<Retired>> {
        if self.retired {
            return Ok(None);
        }
        // Never block on the live supervisor, including Command::spawn or IPC.
        let Some(thread) = self.thread.as_ref() else {
            bail!("script thread owner missing; cleanup unconfirmed");
        };
        if !thread.is_finished() {
            return Ok(None);
        }
        if self.resources.is_poisoned() {
            // Keep the unjoined handle and resource guard. No poison recovery.
            bail!("script supervisor panicked with owned resources; cleanup unconfirmed");
        }
        let mut resources = match self.resources.try_lock() {
            Ok(resources) => resources,
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Poisoned(_)) => {
                bail!("script resource store poisoned; cleanup unconfirmed")
            }
        };
        ensure!(
            resources.proof != ReapProof::Unconfirmed && resources.worker.is_none(),
            "script supervisor exited without child reap proof; cleanup unconfirmed"
        );
        let thread = self.thread.take().expect("checked thread owner");
        ensure!(
            thread.join().is_ok(),
            "script supervisor panicked; cleanup unconfirmed"
        );
        ensure!(
            resources.module.is_some() && resources.executable.is_some(),
            "retired script recipe/pin missing; cleanup unconfirmed"
        );
        let module = resources.module.take().expect("checked retained module");
        let executable = resources.executable.take().expect("checked retained pin");
        self.retired = true;
        self.delivery = None;
        self.awaiting_ack = None;
        self.pending_receipt = None;
        Ok(Some(Retired {
            module,
            executable,
            generation: self.generation,
        }))
    }
}
impl Drop for SceneScripts {
    fn drop(&mut self) {
        // No blocking join or false clean receipt. App must retain this owner in
        // shutdown recovery until explicit poll_retirement succeeds.
        self.request_stop();
    }
}
fn identity(module: &PropertyModule) -> PropertyId {
    PropertyId {
        object: module.identity.object_index,
        effect: module.identity.effect_index,
        pass: module.identity.pass_index,
    }
}
fn batch(slot: Vec3Slot, assignment: Assignment) -> std::result::Result<Batch, WorkerError> {
    assignment.value.to_f32().map_err(WorkerError::Script)?;
    Ok(Batch { slot, assignment })
}
#[derive(Clone, Copy, Debug)]
enum Phase {
    Running,
    AwaitingReceipt(Assignment),
    Acknowledging {
        assignment: Assignment,
        revision: u64,
    },
    Ready {
        previous: TransactionId,
        revision: u64,
        value: Vec3,
        next_tick: Instant,
    },
    Retiring,
}
#[derive(Default)]
struct Hooks {
    #[cfg(test)]
    fail_thread_spawn: bool,
    #[cfg(test)]
    panic_after_spawn: bool,
}

fn supervise(
    resources: Arc<Mutex<OwnedResources>>,
    controls: Arc<Controls>,
    generation: u64,
    clock: ClockPolicy,
    cadence: Duration,
    hooks: Hooks,
) {
    let mut phase = Phase::Running;
    {
        let mut owned = resources.lock().expect("script recovery store poisoned");
        let module = owned.module.as_ref().expect("owned source descriptor");
        let initial = match clock.snapshot() {
            Ok(clock) => TickInput {
                transaction: TransactionId {
                    generation,
                    sequence: 1,
                    base_revision: 0,
                    property: identity(module),
                },
                value: Vec3::new(
                    f64::from(module.initial_vec3[0]),
                    f64::from(module.initial_vec3[1]),
                    f64::from(module.initial_vec3[2]),
                )
                .expect("validated initial vector"),
                clock,
            },
            Err(error) => {
                controls.publish(Event::Fault(error));
                return;
            }
        };
        if controls.stopped() {
            return;
        }
        let spawned = ScriptWorker::spawn(
            owned.executable.as_ref().expect("owned executable").path(),
            &module.source,
            initial,
            Limits::default(),
        );
        match spawned {
            Ok(worker) => {
                owned.worker = Some(worker);
                owned.proof = ReapProof::Unconfirmed;
                #[cfg(test)]
                {
                    controls.observations.started.store(true, Ordering::Release);
                    if hooks.panic_after_spawn {
                        panic!("first-party panic after owned child spawn");
                    }
                }
                #[cfg(not(test))]
                let _ = hooks;
            }
            Err(error) => {
                controls.publish(Event::Fault(error));
                return;
            }
        }
    }
    loop {
        if controls.inspect_stop_fd().is_err() {
            controls.stop.store(true, Ordering::Release);
        }
        let mut owned = resources.lock().expect("script recovery store poisoned");
        let slot = owned
            .module
            .as_ref()
            .expect("retained script descriptor")
            .slot;
        let worker = owned
            .worker
            .as_mut()
            .expect("owned child retained until reap");
        if controls.stopped() && !matches!(phase, Phase::Retiring) {
            worker.stop();
            phase = Phase::Retiring;
            match controls.client_fault.load(Ordering::Acquire) {
                1 => controls.publish(Event::Fault(WorkerError::StaleTransaction)),
                2 => controls.publish(Event::Fault(WorkerError::Busy)),
                _ => {}
            }
        }
        if matches!(phase, Phase::Retiring) {
            if worker.poll_retirement() == Retirement::Reaped {
                owned.proof = ReapProof::Reaped;
                owned.worker = None;
                return;
            }
            drop(owned);
            let _ = controls.wait(Some(Duration::from_millis(1)), true);
            continue;
        }
        if let Some(receipt) = controls.take_receipt() {
            match phase {
                Phase::AwaitingReceipt(assignment)
                    if receipt.batch.slot == slot
                        && receipt.batch.assignment == assignment
                        && receipt.revision > assignment.transaction.base_revision =>
                {
                    match worker.accept(assignment.transaction, receipt.revision) {
                        Ok(()) => {
                            phase = Phase::Acknowledging {
                                assignment,
                                revision: receipt.revision,
                            }
                        }
                        Err(error) => {
                            worker.stop();
                            controls.publish(Event::Fault(error));
                            phase = Phase::Retiring;
                        }
                    }
                }
                _ => {
                    worker.stop();
                    controls.publish(Event::Fault(WorkerError::StaleTransaction));
                    phase = Phase::Retiring;
                }
            }
        }
        if let Phase::Ready {
            previous,
            revision,
            value,
            next_tick,
        } = phase
            && !controls.stopped()
            && controls.active.load(Ordering::Acquire)
            && !controls.event_pending()
            && Instant::now() >= next_tick
        {
            let next = previous
                .sequence
                .checked_add(1)
                .ok_or(WorkerError::StaleTransaction)
                .and_then(|sequence| {
                    Ok(TickInput {
                        transaction: TransactionId {
                            sequence,
                            base_revision: revision,
                            ..previous
                        },
                        value,
                        clock: clock.snapshot()?,
                    })
                });
            match next.and_then(|input| worker.tick(input)) {
                Ok(()) => phase = Phase::Running,
                Err(error) => {
                    worker.stop();
                    controls.publish(Event::Fault(error));
                    phase = Phase::Retiring;
                }
            }
        }
        if matches!(phase, Phase::Running | Phase::Acknowledging { .. }) {
            match worker.poll() {
                Ok(Some(WorkerEvent::Assignment(assignment))) => match batch(slot, assignment) {
                    Ok(batch) => {
                        controls.publish(Event::Assignment(batch));
                        phase = Phase::AwaitingReceipt(assignment);
                    }
                    Err(error) => {
                        worker.stop();
                        controls.publish(Event::Fault(error));
                        phase = Phase::Retiring;
                    }
                },
                Ok(Some(WorkerEvent::Accepted)) => {
                    let Phase::Acknowledging {
                        assignment,
                        revision,
                    } = phase
                    else {
                        worker.stop();
                        controls.publish(Event::Fault(WorkerError::Protocol));
                        phase = Phase::Retiring;
                        drop(owned);
                        continue;
                    };
                    controls.publish(Event::Accepted {
                        generation,
                        revision,
                    });
                    phase = Phase::Ready {
                        previous: assignment.transaction,
                        revision,
                        value: assignment.value,
                        next_tick: Instant::now() + cadence,
                    };
                }
                Ok(None) => {}
                Err(error) => {
                    worker.stop();
                    controls.publish(Event::Fault(error));
                    phase = Phase::Retiring;
                }
            }
        }
        let delay = match phase {
            Phase::Retiring => Some(Duration::from_millis(1)),
            Phase::Running | Phase::Acknowledging { .. } => worker.deadline().map(|deadline| {
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(1))
            }),
            Phase::Ready { next_tick, .. }
                if controls.active.load(Ordering::Acquire) && !controls.event_pending() =>
            {
                Some(next_tick.saturating_duration_since(Instant::now()))
            }
            Phase::AwaitingReceipt(_) | Phase::Ready { .. } => None,
        };
        let retiring = matches!(phase, Phase::Retiring);
        drop(owned);
        if controls.wait(delay, retiring).is_err() {
            controls.stop.store(true, Ordering::Release);
        }
    }
}

#[cfg(test)]
#[derive(Default)]
struct TestObservations {
    waits: std::sync::atomic::AtomicU64,
    started: AtomicBool,
    idle_waiting: AtomicBool,
    resources_dropped: Arc<AtomicBool>,
}
#[cfg(test)]
#[path = "../tests/scene_script/adapter.rs"]
mod tests;
