//! Bounded PCM producer and playback state machine; the native stream lives in a
//! per-OS backend module with the same API (decision `platform/cfg-module-boundary`).
// The worker-side policy below (prefill gate, underflow accounting, held
// underruns, dispatch gaps, finish seal) is consumed only by a native backend;
// Pulse is the only one today.
#![cfg_attr(
    not(target_os = "linux"),
    allow(dead_code, reason = "worker policy has no native backend on this OS")
)]

use crate::{
    AudioError, BLOCK_FRAMES, BLOCK_SAMPLES, CHANNELS, QUEUE_FRAMES, SAMPLE_RATE,
    frames::{frame_time, saturating_frames},
};
use std::{
    collections::VecDeque,
    convert::Infallible,
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime},
};

#[cfg(any(target_os = "linux", test))]
mod mute;
/// PulseAudio-compatible server (including PipeWire): the playback worker.
#[cfg(target_os = "linux")]
mod pulse;
#[cfg(target_os = "linux")]
use pulse as native;
/// No native playback backend on this OS: constructors fail closed.
#[cfg(not(target_os = "linux"))]
mod native {
    use super::{Arc, AudioError, BufferRequest, PlaybackOptions, Shared, WorkerOutcome};
    const UNSUPPORTED: &str = "audio playback has no native backend on this OS";
    pub(super) fn ensure_available() -> Result<(), AudioError> {
        Err(AudioError::Unsupported(UNSUPPORTED))
    }
    pub(super) fn run(
        _: &Arc<Shared>,
        _: &PlaybackOptions,
        _: Option<&str>,
        _: BufferRequest,
    ) -> WorkerOutcome {
        WorkerOutcome::operational(Err(AudioError::Unsupported(UNSUPPORTED)))
    }
}

/// Explicit playback policy; only this stream's samples receive gain/mute.
#[derive(Debug, Clone)]
pub struct PlaybackOptions {
    /// Explicit sink, or current default output sink when absent.
    pub sink: Option<String>,
    /// Linear PCM gain in `0..=1`. This never changes server/device volume.
    pub volume: f32,
    /// Open this stream muted from the first frame, with its clock still running during playback.
    pub muted: bool,
}
impl Default for PlaybackOptions {
    fn default() -> Self {
        Self {
            sink: None,
            volume: 0.,
            muted: false,
        }
    }
}

/// Connection and consumption state, distinct from a valid silent stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackState {
    /// Worker is connecting, with no audible clock yet.
    Connecting,
    /// Stream is ready but explicitly paused or awaiting start.
    Ready,
    /// Server stream is consuming submitted PCM.
    Playing,
    /// Running stream ran out of submitted PCM under [`UnderrunPolicy::Hold`].
    ///
    /// `played` is held at the position observed when the underflow arrived and
    /// does not advance until the server has consumed new PCM again; the stream,
    /// its generation and its PTS mapping stay valid.
    Underrun,
    /// Server/stream failed; the error remains visible in the snapshot.
    Failed,
    /// Explicit terminal shutdown completed.
    Stopped,
}

/// What a running stream does when the server runs out of submitted PCM.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UnderrunPolicy {
    /// Retire the generation (`PlaybackRecoveryReason::Underrun`); the host
    /// reopens at a current media anchor.
    #[default]
    Retire,
    /// Keep the generation: report [`PlaybackState::Underrun`], hold `played`
    /// and resume once the server consumes PCM past the underflow point. The
    /// host bounds how long it tolerates the hold.
    Hold,
}

/// Native buffering requested at open, in stereo frames.
///
/// The default is the request every host used before it became a parameter:
/// a 100 ms target (with `ADJUST_LATENCY` it includes the device latency),
/// a 10 ms start threshold and 10 ms server requests. The application queue
/// stays bounded by [`QUEUE_FRAMES`](crate::QUEUE_FRAMES). The worker uncorks
/// once 50 ms are written, or the start threshold if it is larger (start by
/// fill), but never waits for more than the server's negotiated buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferRequest {
    /// Target server-side buffer length (`tlength`).
    pub target_frames: u32,
    /// Server start threshold (`prebuf`), at most `target_frames`. The server
    /// starts, and restarts after an underrun, only with this much buffered;
    /// a finishing stream is started explicitly.
    pub prebuf_frames: u32,
    /// Smallest server request (`minreq`), at most `target_frames`.
    pub min_request_frames: u32,
}
impl Default for BufferRequest {
    fn default() -> Self {
        Self {
            target_frames: 4_800,
            prebuf_frames: 480,
            min_request_frames: 480,
        }
    }
}
/// Conservative PipeWire graph quantum: the default `clock.max-quantum`.
/// The pulse protocol does not expose the actual quantum (decision `audio/buffer-request-prebuf-tlength`).
const SERVER_QUANTUM_FRAMES: u32 = 2_048;
impl BufferRequest {
    /// Request of continuous playback whose clock drives the picture: the server starts
    /// (and restarts after an underrun) only with two quanta buffered, and its target
    /// holds them plus one request. PipeWire splits an adjusted target into node latency
    /// and buffer: buffer = (target + 2 x minreq) / 2 = 4576 frames >= prebuf + minreq.
    pub const CONTINUOUS: Self = Self {
        target_frames: 4 * SERVER_QUANTUM_FRAMES,
        prebuf_frames: 2 * SERVER_QUANTUM_FRAMES,
        min_request_frames: BLOCK_FRAMES as u32,
    };
    /// Rejects empty or inconsistent requests and targets beyond the bounded queue.
    pub(crate) fn validate(self) -> Result<Self, AudioError> {
        if self.target_frames == 0
            || self.target_frames as usize > QUEUE_FRAMES
            || self.prebuf_frames == 0
            || self.prebuf_frames > self.target_frames
            || self.min_request_frames == 0
            || self.min_request_frames > self.target_frames
        {
            return Err(AudioError::Input("invalid playback buffer request"));
        }
        Ok(self)
    }
}

/// Operational reason requiring retirement and a fresh, host-resynchronized generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackRecoveryReason {
    /// Submitted PCM stopped arriving before server playback finished.
    Underrun,
    /// The server, selected sink or stream became unavailable.
    BackendUnavailable,
    /// The default output changed while this generation used it.
    DefaultOutputChanged,
    /// Running dispatch stalled or a long pause was resumed with obsolete queued PCM.
    SuspendGap,
}

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
/// Bound of one blocking wait for a server reply (queries, connect, drain).
const QUERY_POLL: Duration = Duration::from_millis(10);
/// Bound of one blocking wait in the running loop: newly submitted PCM and
/// cork/uncork requests are serviced within this delay (previously 1 ms polling).
const PLAYBACK_POLL: Duration = Duration::from_millis(5);
const RUNNING_GAP: Duration = Duration::from_millis(500);
const PAUSED_GAP: Duration = Duration::from_secs(2);
pub(crate) const FINISH_TIMEOUT: Duration = Duration::from_secs(3);
const GROUP_PROPERTY: &str = "wallarium.group";

/// A nonblocking observation of the server's audible stream clock.
#[derive(Debug, Clone)]
pub struct PlaybackSnapshot {
    /// Process-unique native owner epoch; a replacement starts with an empty queue and new ID.
    pub generation: u64,
    /// Typed operational invalidation; hosts retire before reopening at a current media anchor.
    pub recovery_reason: Option<PlaybackRecoveryReason>,
    /// Current lifecycle state.
    pub state: PlaybackState,
    /// First media PTS plus Pulse's monotonic, sound-card playback-time estimate.
    ///
    /// Pulse already accounts for queued latency; consumers must not subtract `latency`
    /// again. The estimate is capped at the end of accepted PCM. An underrun makes
    /// media correspondence unreliable: synchronized consumers must stop/restart the
    /// generation or fall back explicitly instead of resuming late media.
    pub played: Option<Duration>,
    /// Media position the server has taken from the stream, on the timeline of `played`
    /// and observed at `timing_at`. It is ahead of `played` by what the device holds:
    /// about 20 ms for a speaker, 150 ms and more for Bluetooth. PCM past it is all that
    /// keeps the stream from an underrun, so producers measure their lead from here.
    pub consumed: Option<Duration>,
    /// Server-reported stream latency; None means timing has not arrived.
    pub latency: Option<Duration>,
    /// Time at which this worker observed the server timing.
    pub timing_at: Option<Instant>,
    /// Application queue only; server backlog is separately represented by latency.
    pub queued_frames: usize,
    /// Count of running-stream underflows; the first retires this generation.
    pub underruns: u64,
    /// Terminal empty events after the sealed final native write, never a fault reset.
    pub terminal_underflows: u64,
    /// Latest server underflow byte index; None means the server did not provide it.
    /// With several notifications in one dispatch this identifies only the latest.
    pub last_underflow_index: Option<u64>,
    /// Sticky backend failure; never converted into a successful silent stream.
    pub error: Option<Arc<str>>,
}
impl Default for PlaybackSnapshot {
    fn default() -> Self {
        Self {
            generation: 0,
            recovery_reason: None,
            state: PlaybackState::Connecting,
            played: None,
            consumed: None,
            latency: None,
            timing_at: None,
            queued_frames: 0,
            underruns: 0,
            terminal_underflows: 0,
            last_underflow_index: None,
            error: None,
        }
    }
}

/// Producer backpressure is explicit and never blocks the native audio callback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitStatus {
    /// All samples were copied into the bounded queue.
    Accepted,
    /// No samples were accepted; retry the same block later.
    Full,
}

/// Successful native retirement, retaining any earlier operational playback fault.
#[derive(Debug, Clone, Default)]
pub struct PlaybackRetirement {
    /// Playback failure recorded before successful native cleanup and worker join.
    pub operational_fault: Option<Arc<str>>,
}

/// Final accepted boundary, reported only after native cleanup and actual worker join.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaybackFinishReport {
    /// Process-unique stream generation.
    pub generation: u64,
    /// Exclusive accepted frame boundary relative to `base_pts`.
    pub final_frame: u64,
    /// First accepted timestamp; absent only for explicit empty EOS.
    pub base_pts: Option<Duration>,
    /// No PCM was accepted. Empty EOS does not issue a native drain.
    pub empty: bool,
    /// A nonempty stream received the successful native drain callback.
    pub drained: bool,
    /// Underflows observed after the sealed final native write, distinct from faults.
    pub terminal_underflows: u64,
}

#[derive(Clone, Copy)]
struct FinishSeal {
    final_frame: u64,
    deadline: Instant,
}

struct WorkerOutcome {
    operational_fault: Option<Arc<str>>,
    cleanup: Result<(), AudioError>,
    finish: Option<PlaybackFinishReport>,
}
impl WorkerOutcome {
    fn operational(result: Result<(), AudioError>) -> Self {
        Self {
            operational_fault: result.err().map(|error| error.to_string().into()),
            cleanup: Ok(()),
            finish: None,
        }
    }
}

struct Control {
    pcm: VecDeque<f32>,
    base_pts: Option<Duration>,
    accepted: u64,
    native_written: u64,
    finish: Option<FinishSeal>,
    volume: f32,
    muted: bool,
    running: bool,
    paused_at: Option<(Instant, SystemTime)>,
    policy_paused: bool,
    observed: Option<(Instant, SystemTime)>,
    underrun_policy: UnderrunPolicy,
    /// Held audible position while a `Hold` underrun is unresolved.
    stall: Option<Option<Duration>>,
    snapshot: PlaybackSnapshot,
}
struct Shared {
    control: Mutex<Control>,
    cancelled: AtomicBool,
    underruns: AtomicU64,
    underflow_notifications: AtomicU64,
    terminal_underflows: AtomicU64,
}

/// The playback thread and the channel it closes as its last action.
struct Worker {
    thread: JoinHandle<WorkerOutcome>,
    // Keep Playback Sync. Only its mutable owner can receive completion.
    done: Mutex<mpsc::Receiver<Infallible>>,
}
impl Worker {
    fn spawn(run: impl FnOnce() -> WorkerOutcome + Send + 'static) -> io::Result<Self> {
        let (done_send, done) = mpsc::channel::<Infallible>();
        let thread = thread::Builder::new()
            .name("audio-playback".into())
            .spawn(move || {
                let _done = done_send;
                run()
            })?;
        Ok(Self {
            thread,
            done: Mutex::new(done),
        })
    }

    fn finished(&mut self) -> bool {
        matches!(
            self.done
                .get_mut()
                .expect("playback completion lock poisoned")
                .try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        )
    }

    fn wait_until(&mut self, deadline: Instant) -> bool {
        let done = self
            .done
            .get_mut()
            .expect("playback completion lock poisoned");
        match done.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Err(mpsc::RecvTimeoutError::Disconnected) => true,
            Err(mpsc::RecvTimeoutError::Timeout) => false,
            Ok(never) => match never {},
        }
    }
}

/// Owns one bounded PCM queue and a worker that alone uses the native Pulse stream.
pub struct Playback {
    shared: Arc<Shared>,
    worker: Option<Worker>,
    operational_fault: Option<Arc<str>>,
    cleanup_fault: Option<Arc<str>>,
    retirement_started: Option<Instant>,
    finish_fault: Option<Arc<str>>,
    finish_report: Option<PlaybackFinishReport>,
}
impl std::fmt::Debug for Playback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Playback")
            .field("snapshot", &self.snapshot())
            .finish_non_exhaustive()
    }
}
impl Playback {
    /// Connect asynchronously; the stream starts corked until [`Self::start`].
    ///
    /// # Errors
    /// Rejects invalid gain/device names or failure to create the owned worker.
    pub fn new(options: PlaybackOptions) -> Result<Self, AudioError> {
        Self::create(
            options,
            None,
            BufferRequest::default(),
            UnderrunPolicy::Retire,
        )
    }
    /// Connect only after no native input remains tagged with this leased playback group.
    ///
    /// The host must hold the group's exclusive lease until native retirement succeeds.
    ///
    /// # Errors
    /// Rejects invalid options/group tokens or worker creation failure. Native fence failures
    /// are published asynchronously as recoverable `BackendUnavailable` snapshots.
    pub fn new_grouped(options: PlaybackOptions, group: String) -> Result<Self, AudioError> {
        validate_group(&group)?;
        Self::create(
            options,
            Some(group),
            BufferRequest::default(),
            UnderrunPolicy::Retire,
        )
    }
    /// Connect with an explicit buffer and underrun policy, in `group` when given.
    ///
    /// # Errors
    /// As [`Self::new_grouped`], and an inconsistent buffer request.
    pub fn open(
        options: PlaybackOptions,
        group: Option<String>,
        buffer: BufferRequest,
        underrun: UnderrunPolicy,
    ) -> Result<Self, AudioError> {
        if let Some(group) = &group {
            validate_group(group)?;
        }
        Self::create(options, group, buffer, underrun)
    }
    fn create(
        options: PlaybackOptions,
        group: Option<String>,
        buffer: BufferRequest,
        underrun: UnderrunPolicy,
    ) -> Result<Self, AudioError> {
        validate_gain(options.volume)?;
        let buffer = buffer.validate()?;
        if options
            .sink
            .as_ref()
            .is_some_and(|s| s.is_empty() || s.len() > 256 || s.contains('\0'))
        {
            return Err(AudioError::Input("invalid sink name"));
        }
        native::ensure_available()?;
        let generation = next_generation()?;
        let shared = Arc::new(Shared {
            control: Mutex::new(Control {
                pcm: VecDeque::with_capacity(QUEUE_FRAMES * CHANNELS),
                base_pts: None,
                accepted: 0,
                native_written: 0,
                finish: None,
                volume: options.volume,
                muted: options.muted,
                running: false,
                paused_at: None,
                policy_paused: false,
                observed: None,
                underrun_policy: underrun,
                stall: None,
                snapshot: PlaybackSnapshot {
                    generation,
                    ..PlaybackSnapshot::default()
                },
            }),
            cancelled: AtomicBool::new(false),
            underruns: AtomicU64::new(0),
            underflow_notifications: AtomicU64::new(0),
            terminal_underflows: AtomicU64::new(0),
        });
        let work = Arc::clone(&shared);
        let worker = Worker::spawn(move || {
            let result = native::run(&work, &options, group.as_deref(), buffer);
            if let Some(error) = result
                .operational_fault
                .as_deref()
                .map(str::to_owned)
                .or_else(|| result.cleanup.as_ref().err().map(ToString::to_string))
            {
                let mut control = work.control.lock().expect("playback lock poisoned");
                control.pcm.clear();
                control.snapshot.state = PlaybackState::Failed;
                control
                    .snapshot
                    .recovery_reason
                    .get_or_insert(PlaybackRecoveryReason::BackendUnavailable);
                control.snapshot.error.get_or_insert_with(|| error.into());
            }
            result
        })?;
        Ok(Self {
            shared,
            worker: Some(worker),
            operational_fault: None,
            cleanup_fault: None,
            retirement_started: None,
            finish_fault: None,
            finish_report: None,
        })
    }
    /// Copy one contiguous, timestamped stereo block into a queue of at most 250 ms.
    ///
    /// # Errors
    /// Rejects invalid PCM, discontinuous PTS and submissions after failure/stop.
    pub fn submit(&self, samples: &[f32], pts: Duration) -> Result<SubmitStatus, AudioError> {
        validate_block(samples)?;
        let mut control = self.shared.control.lock().expect("playback lock poisoned");
        if control.finish.is_some() {
            return Err(AudioError::Input("playback input is finished"));
        }
        // A `Hold` stream treats a shorter gap as a hold, decided by the worker.
        if control.running
            && control.observed.is_some_and(|observed| {
                gap_verdict(
                    control.underrun_policy,
                    gap_since(observed, Instant::now(), SystemTime::now()),
                ) == GapVerdict::Resync
            })
        {
            invalidate(
                &mut control,
                PlaybackRecoveryReason::SuspendGap,
                "playback dispatch gap; resynchronization required",
            );
        }
        if control.underrun_policy == UnderrunPolicy::Retire
            && self.shared.underruns.load(Ordering::Acquire) > 0
        {
            return Err(AudioError::Backend(
                "playback underrun; restart required".into(),
            ));
        }
        if self.shared.cancelled.load(Ordering::Acquire) {
            return Err(AudioError::Input("playback stopped"));
        }
        if let Some(error) = &control.snapshot.error {
            return Err(AudioError::Backend(error.to_string()));
        }
        if let Some(base) = control.base_pts {
            let expected = base + frame_time(control.accepted);
            if expected.abs_diff(pts) > frame_time(1) {
                return Err(AudioError::Input("discontinuous PCM timestamp"));
            }
        }
        if control.pcm.len() + samples.len() > QUEUE_FRAMES * CHANNELS {
            return Ok(SubmitStatus::Full);
        }
        control.base_pts.get_or_insert(pts);
        control.accepted += (samples.len() / CHANNELS) as u64;
        control.pcm.extend(samples);
        Ok(SubmitStatus::Accepted)
    }
    /// Start/resume this stream without changing submitted timestamps.
    pub fn start(&self) {
        let mut control = self.shared.control.lock().expect("playback lock poisoned");
        if control
            .paused_at
            .take()
            .is_some_and(|at| elapsed_gap(at, Instant::now(), SystemTime::now(), PAUSED_GAP))
        {
            invalidate(
                &mut control,
                PlaybackRecoveryReason::SuspendGap,
                "long playback pause; resynchronization required",
            );
        }
        if control.snapshot.error.is_none() && !self.shared.cancelled.load(Ordering::Acquire) {
            control.running = true;
        }
    }
    /// Cork this stream; a pause longer than two seconds requires a fresh epoch on resume.
    ///
    /// Once finish has sealed the generation, pause cancels its terminal playback
    /// instead. The owner must still retire/join; clean EOS and resume of that
    /// sealed generation are rejected. Further audio needs a fresh generation.
    pub fn pause(&self) {
        let mut control = self.shared.control.lock().expect("playback lock poisoned");
        if control.finish.is_some() {
            self.shared.cancelled.store(true, Ordering::Release);
            control.running = false;
            return;
        }
        if control.running {
            control.paused_at = Some((Instant::now(), SystemTime::now()));
        }
        control.running = false;
    }
    /// Apply an intentional consumer pause without starting a new PCM epoch.
    ///
    /// Unlike legacy pause/start this keeps the continuously serviced native
    /// worker alive and its existing accepted PTS/counters. Its bounded queued
    /// samples are the next samples of the frozen media timeline, not wall-time
    /// backlog. No queue is cleared or rebased by flags; a new epoch still needs
    /// actual retirement. Backend, suspend/dispatch gaps and legacy pause stamps
    /// remain sticky. This is a desired cork request, not a native applied ACK.
    ///
    /// # Errors
    /// Rejects stopped, sealed or faulted streams. A pause after sealing cancels
    /// the stream; the caller must still observe actual owned retirement.
    pub fn set_policy_paused(&self, paused: bool) -> Result<(), AudioError> {
        let mut control = self.shared.control.lock().expect("playback lock poisoned");
        if control.finish.is_some() {
            if paused {
                self.shared.cancelled.store(true, Ordering::Release);
                control.running = false;
            }
            return Err(AudioError::Input(
                "policy pause cannot resume a sealed generation",
            ));
        }
        if self.shared.cancelled.load(Ordering::Acquire) {
            return Err(AudioError::Input("playback stopped"));
        }
        if let Some(error) = &control.snapshot.error {
            return Err(AudioError::Backend(error.to_string()));
        }
        if control.snapshot.recovery_reason.is_some() {
            return Err(AudioError::Input("playback requires resynchronization"));
        }
        control.policy_paused = paused;
        Ok(())
    }
    /// Change only this stream's software gain.
    ///
    /// # Errors
    /// Rejects non-finite gain or values outside `0..=1`.
    pub fn set_volume(&self, volume: f32) -> Result<(), AudioError> {
        validate_gain(volume)?;
        self.shared
            .control
            .lock()
            .expect("playback lock poisoned")
            .volume = volume;
        Ok(())
    }
    /// Fade this stream to or from silence over 10 ms of PCM; its consumption time continues.
    pub fn set_muted(&self, muted: bool) {
        self.shared
            .control
            .lock()
            .expect("playback lock poisoned")
            .muted = muted;
    }
    /// Choose how a running stream reacts to running out of submitted PCM.
    ///
    /// Set it before [`Self::start`]: no underflow is observed while the stream
    /// is still corked for its initial prefill.
    pub fn set_underrun_policy(&self, policy: UnderrunPolicy) {
        self.shared
            .control
            .lock()
            .expect("playback lock poisoned")
            .underrun_policy = policy;
    }
    /// Copy the latest bounded state; no native calls or server waits occur here.
    pub fn snapshot(&self) -> PlaybackSnapshot {
        let control = self.shared.control.lock().expect("playback lock poisoned");
        let mut snapshot = control.snapshot.clone();
        snapshot.queued_frames = control.pcm.len() / CHANNELS;
        snapshot.underruns = self.shared.underruns.load(Ordering::Relaxed);
        snapshot.terminal_underflows = self.shared.terminal_underflows.load(Ordering::Relaxed);
        snapshot
    }
    /// Atomically seal the final accepted frame without cancelling queued PCM.
    ///
    /// Repeated calls preserve the same boundary and the original three-second deadline.
    /// The host must defer this request while paused; this method never uncorks a pause.
    ///
    /// # Errors
    /// Rejects paused, cancelled or failed playback without sealing it.
    pub fn begin_finish(&mut self) -> Result<(), AudioError> {
        if let Some(error) = &self.finish_fault {
            return Err(AudioError::Backend(error.to_string()));
        }
        let mut control = self.shared.control.lock().expect("playback lock poisoned");
        if control.finish.is_some() {
            return Ok(());
        }
        if self.shared.cancelled.load(Ordering::Acquire) || self.worker.is_none() {
            return Err(AudioError::Input("playback stopped"));
        }
        if let Some(error) = &control.snapshot.error {
            return Err(AudioError::Backend(error.to_string()));
        }
        if control.underrun_policy == UnderrunPolicy::Retire
            && self.shared.underruns.load(Ordering::Acquire) > 0
        {
            return Err(AudioError::Backend(
                "playback underrun; restart required".into(),
            ));
        }
        if (!control.running || control.policy_paused) && control.accepted != 0 {
            return Err(AudioError::Input("playback finish deferred while paused"));
        }
        control.finish = Some(FinishSeal {
            final_frame: control.accepted,
            deadline: Instant::now() + FINISH_TIMEOUT,
        });
        Ok(())
    }
    /// Observe drain, native disconnect and actual join without blocking.
    ///
    /// `None` retains ownership. Any error permanently rejects clean EOS for this
    /// generation; use [`Self::poll_retire`] or [`Self::retire`] for actual cleanup.
    ///
    /// # Errors
    /// Rejects an unsealed stream, cancellation, native faults or the fixed finish deadline.
    pub fn poll_finish(&mut self) -> Result<Option<PlaybackFinishReport>, AudioError> {
        if let Some(error) = &self.finish_fault {
            return Err(AudioError::Backend(error.to_string()));
        }
        if let Some(report) = &self.finish_report {
            return Ok(Some(report.clone()));
        }
        let seal = self
            .shared
            .control
            .lock()
            .expect("playback lock poisoned")
            .finish
            .ok_or(AudioError::Input("playback finish not requested"))?;
        if self.shared.cancelled.load(Ordering::Acquire) {
            return self.fail_finish(AudioError::Input("playback finish cancelled"));
        }
        if Instant::now() >= seal.deadline {
            return self.fail_finish(AudioError::Timeout("finishing playback"));
        }
        if self
            .worker
            .as_mut()
            .is_some_and(|worker| !worker.finished())
        {
            return Ok(None);
        }
        // This path does not set cancelled: all queued PCM belongs to this finish.
        let result = self.join_finished();
        if let Err(error) = result {
            return self.fail_finish(error);
        }
        if Instant::now() >= seal.deadline {
            return self.fail_finish(AudioError::Timeout("joining finished playback"));
        }
        if let Some(fault) = &self.operational_fault {
            return self.fail_finish(AudioError::Backend(fault.to_string()));
        }
        let prior_fault = self
            .shared
            .control
            .lock()
            .expect("playback lock poisoned")
            .snapshot
            .error
            .clone();
        if let Some(fault) = prior_fault {
            return self.fail_finish(AudioError::Backend(fault.to_string()));
        }
        if self.finish_report.is_none() {
            return self.fail_finish(AudioError::Backend(
                "playback ended without drain evidence".into(),
            ));
        }
        Ok(self.finish_report.clone())
    }
    /// Whether this owner still holds a worker, including one not yet joined.
    pub fn retirement_pending(&self) -> bool {
        self.worker.is_some()
    }
    fn fail_finish<T>(&mut self, error: AudioError) -> Result<T, AudioError> {
        self.shared.cancelled.store(true, Ordering::Release);
        self.finish_report = None;
        let fault: Arc<str> = error.to_string().into();
        self.finish_fault = Some(Arc::clone(&fault));
        let mut control = self.shared.control.lock().expect("playback lock poisoned");
        control.snapshot.state = PlaybackState::Failed;
        control.snapshot.error.get_or_insert(fault);
        Err(error)
    }
    /// Request cancellation and join only once the worker has finished, without waiting.
    ///
    /// `None` retains native ownership; callers must not open a replacement until `Some`.
    ///
    /// # Errors
    /// Returns sticky cleanup failure or a three-second deadline while retaining the owner.
    pub fn poll_retire(&mut self) -> Result<Option<PlaybackRetirement>, AudioError> {
        self.shared.cancelled.store(true, Ordering::Release);
        if let Some(fault) = &self.cleanup_fault {
            return Err(AudioError::Backend(fault.to_string()));
        }
        let started = *self.retirement_started.get_or_insert_with(Instant::now);
        if self
            .worker
            .as_mut()
            .is_some_and(|worker| !worker.finished())
        {
            if started.elapsed() >= Duration::from_secs(3) {
                return Err(AudioError::Timeout("polling playback retirement"));
            }
            return Ok(None);
        }
        self.retire_with_timeout(Duration::ZERO).map(Some)
    }
    /// Cancel and join native playback, reporting operational faults separately from cleanup.
    ///
    /// # Errors
    /// Returns only a native disconnect failure, worker panic or bounded join timeout.
    pub fn retire(&mut self) -> Result<PlaybackRetirement, AudioError> {
        self.retire_with_timeout(Duration::from_secs(3))
    }
    fn retire_with_timeout(&mut self, timeout: Duration) -> Result<PlaybackRetirement, AudioError> {
        self.shared.cancelled.store(true, Ordering::Release);
        if let Some(fault) = &self.cleanup_fault {
            return Err(AudioError::Backend(fault.to_string()));
        }
        let deadline = Instant::now() + timeout;
        if let Some(worker) = &mut self.worker
            && !worker.wait_until(deadline)
        {
            return Err(AudioError::Timeout("joining playback"));
        }
        self.join_finished()
    }
    // The caller establishes completion through the done channel.
    fn join_finished(&mut self) -> Result<PlaybackRetirement, AudioError> {
        debug_assert!(self.worker.as_mut().is_none_or(Worker::finished));
        let outcome = match self.worker.take().map(|worker| worker.thread.join()) {
            Some(Ok(outcome)) => Some(outcome),
            Some(Err(_)) => {
                let fault: Arc<str> = "playback worker panicked".into();
                self.cleanup_fault = Some(Arc::clone(&fault));
                let mut control = self.shared.control.lock().expect("playback lock poisoned");
                control.pcm.clear();
                control.snapshot.state = PlaybackState::Failed;
                control
                    .snapshot
                    .error
                    .get_or_insert_with(|| Arc::clone(&fault));
                return Err(AudioError::Backend(fault.to_string()));
            }
            None => None,
        };
        let mut control = self.shared.control.lock().expect("playback lock poisoned");
        control.pcm.clear();
        if let Some(outcome) = outcome {
            if !self.shared.cancelled.load(Ordering::Acquire) && self.finish_fault.is_none() {
                self.finish_report = outcome.finish;
            }
            self.operational_fault = outcome.operational_fault.clone();
            if let Some(fault) = outcome.operational_fault {
                control.snapshot.state = PlaybackState::Failed;
                control.snapshot.error.get_or_insert(fault);
            }
            if let Err(error) = outcome.cleanup {
                let fault: Arc<str> = error.to_string().into();
                self.cleanup_fault = Some(Arc::clone(&fault));
                control.snapshot.state = PlaybackState::Failed;
                control.snapshot.error.get_or_insert(fault);
                return Err(error);
            }
        }
        if control.snapshot.error.is_none() {
            control.snapshot.state = PlaybackState::Stopped;
        }
        Ok(PlaybackRetirement {
            operational_fault: self.operational_fault.clone(),
        })
    }
    /// Cancel native iteration and join, preserving the legacy first-call playback error.
    ///
    /// # Errors
    /// Returns cleanup failure or the first joined worker's operational playback fault.
    pub fn stop(&mut self) -> Result<(), AudioError> {
        let first_join = self.worker.is_some();
        let report = self.retire()?;
        if first_join && let Some(fault) = report.operational_fault {
            return Err(AudioError::Backend(fault.to_string()));
        }
        Ok(())
    }
}
impl Drop for Playback {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn default_output_changed(expected: &str, observed: Option<&str>) -> bool {
    observed != Some(expected)
}

fn elapsed_gap(
    observed: (Instant, SystemTime),
    now: Instant,
    wall: SystemTime,
    limit: Duration,
) -> bool {
    now.saturating_duration_since(observed.0) > limit
        || wall.duration_since(observed.1).is_ok_and(|gap| gap > limit)
}
/// Longest running dispatch gap a [`UnderrunPolicy::Hold`] stream survives:
/// the same two seconds without audio after which a managed owner restarts.
pub(crate) const HOLD_GAP_BOUND: Duration = Duration::from_secs(2);

/// What a running stream does about a dispatch gap (worker or system stall).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GapVerdict {
    /// Within ordinary scheduling.
    Continue,
    /// `Hold`: keep the generation, hold `played` until the server shows progress.
    Hold,
    /// The generation needs a fresh media anchor (`SuspendGap`).
    Resync,
}
pub(crate) fn gap_verdict(policy: UnderrunPolicy, gap: Duration) -> GapVerdict {
    if gap <= RUNNING_GAP {
        GapVerdict::Continue
    } else if policy == UnderrunPolicy::Hold && gap <= HOLD_GAP_BOUND {
        GapVerdict::Hold
    } else {
        GapVerdict::Resync
    }
}
/// Length of a gap since `observed` on both the monotonic and the wall clock
/// (a system suspend stops only the former).
fn gap_since(observed: (Instant, SystemTime), now: Instant, wall: SystemTime) -> Duration {
    now.saturating_duration_since(observed.0)
        .max(wall.duration_since(observed.1).unwrap_or_default())
}
fn invalidate(control: &mut Control, reason: PlaybackRecoveryReason, message: &str) {
    if control.snapshot.error.is_some() {
        return;
    }
    control.pcm.clear();
    control.snapshot.state = PlaybackState::Failed;
    control.snapshot.recovery_reason = Some(reason);
    control.snapshot.error = Some(message.into());
}

/// Process-unique native owner epoch, shared by every output kind.
pub(crate) fn next_generation() -> Result<u64, AudioError> {
    NEXT_GENERATION
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .map_err(|_| AudioError::Input("playback generation exhausted"))
}
/// One submitted block: finite stereo samples in `-1..=1`, at most 480 frames.
#[inline]
pub(crate) fn validate_block(samples: &[f32]) -> Result<(), AudioError> {
    if samples.is_empty()
        || samples.len() > BLOCK_SAMPLES
        || !samples.len().is_multiple_of(CHANNELS)
        || samples.iter().any(|s| !s.is_finite() || s.abs() > 1.)
    {
        return Err(AudioError::Input(
            "PCM must be finite stereo, at most 480 frames",
        ));
    }
    Ok(())
}
pub(crate) fn validate_gain(volume: f32) -> Result<(), AudioError> {
    if !volume.is_finite() || !(0.0..=1.0).contains(&volume) {
        Err(AudioError::Input("volume outside `0..=1`"))
    } else {
        Ok(())
    }
}

fn validate_group(group: &str) -> Result<(), AudioError> {
    if group.is_empty()
        || group.len() > 128
        || !group
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.:-".contains(&byte))
    {
        return Err(AudioError::Input("invalid playback group token"));
    }
    Ok(())
}
fn group_property_matches(value: Option<&[u8]>, expected: &[u8]) -> bool {
    value == Some(expected)
}
/// Minimum spacing of explicit timing requests while a held underrun is open.
const RECOVERY_POLL: Duration = Duration::from_millis(10);

/// Server evidence that a held underrun is over.
///
/// Playback resumed once a timing reply requested after the underflow shows the
/// server read index past the point where the stream ran dry: the underflow
/// index when the server reported one, otherwise the read index of the first
/// such reply. Interpolated client time is not evidence; it may keep running
/// while the server plays silence.
#[derive(Debug)]
struct UnderrunRecovery {
    baseline: Option<u64>,
}
impl UnderrunRecovery {
    fn new(underflow_index: Option<u64>) -> Self {
        let frame_bytes = (CHANNELS * std::mem::size_of::<f32>()) as u64;
        Self {
            baseline: underflow_index
                .filter(|index| *index <= i64::MAX as u64 && index.is_multiple_of(frame_bytes)),
        }
    }
    /// Feed the read index of a post-underflow timing reply; true once resumed.
    fn resumed(&mut self, read_index: u64) -> bool {
        match self.baseline {
            Some(baseline) => read_index > baseline,
            None => {
                self.baseline = Some(read_index);
                false
            }
        }
    }
}

/// The server's read position between its timing replies, which arrive up to
/// 1.5 s apart. A playing server reads in real time, never past what was written.
#[derive(Debug, Clone, Copy)]
struct ServerRead {
    frames: u64,
    playing: bool,
    at: Instant,
}
impl ServerRead {
    fn frames(self, written: u64, now: Instant) -> u64 {
        let since = if self.playing {
            saturating_frames(now.saturating_duration_since(self.at))
        } else {
            0
        };
        self.frames.saturating_add(since).min(written)
    }
}

const DESIRED_PREFILL_FRAMES: usize = SAMPLE_RATE as usize / 20;
const SHORT_SOURCE_PREFILL_WAIT: Duration = Duration::from_millis(50);

#[derive(Debug, PartialEq, Eq)]
enum PrefillGate {
    DesiredFrames,
    NegotiatedCapacity,
    /// The server's start threshold (`prebuf`) above 50 ms is written.
    ServerPrebuf,
    ShortSourceTimer,
}
impl PrefillGate {
    fn label(&self) -> &'static str {
        match self {
            Self::DesiredFrames => "50ms-written-frames",
            Self::NegotiatedCapacity => "negotiated-capacity-written-frames",
            Self::ServerPrebuf => "server-prebuf-written-frames",
            Self::ShortSourceTimer => "50ms-first-write-timer",
        }
    }
}
fn prefill_gate(
    written_frames: usize,
    target_frames: usize,
    first_write_age: Option<Duration>,
) -> Option<PrefillGate> {
    if written_frames == 0 {
        None
    } else if written_frames >= target_frames {
        Some(match target_frames.cmp(&DESIRED_PREFILL_FRAMES) {
            std::cmp::Ordering::Less => PrefillGate::NegotiatedCapacity,
            std::cmp::Ordering::Equal => PrefillGate::DesiredFrames,
            std::cmp::Ordering::Greater => PrefillGate::ServerPrebuf,
        })
    } else if first_write_age.is_some_and(|age| age >= SHORT_SOURCE_PREFILL_WAIT) {
        Some(PrefillGate::ShortSourceTimer)
    } else {
        None
    }
}

/// Audible position to publish. Under `Hold` it is frozen while an underrun is
/// open and never moves backwards after it: interpolated time that overshot
/// during the silence is absorbed instead of rewinding the consumer's clock.
fn held_played(control: &Control, estimate: Option<Duration>) -> Option<Duration> {
    if control.underrun_policy != UnderrunPolicy::Hold {
        return estimate;
    }
    if let Some(held) = control.stall {
        return held;
    }
    match (estimate, control.snapshot.played) {
        (Some(estimate), Some(previous)) => Some(estimate.max(previous)),
        (estimate, _) => estimate,
    }
}

fn check_finish_deadline(shared: &Shared) -> Result<(), AudioError> {
    let control = shared.control.lock().expect("playback lock poisoned");
    if control
        .finish
        .is_some_and(|seal| Instant::now() >= seal.deadline)
    {
        return Err(AudioError::Timeout("finishing playback"));
    }
    Ok(())
}
fn finish_ready(control: &Control) -> Option<FinishSeal> {
    control
        .finish
        .filter(|seal| control.native_written == seal.final_frame && control.pcm.is_empty())
}
fn observe_underflows(shared: &Shared, native_index: Option<u64>) {
    let notifications = shared.underflow_notifications.swap(0, Ordering::AcqRel);
    if notifications != 0 {
        let mut control = shared.control.lock().expect("playback lock poisoned");
        record_underflow(shared, &mut control, notifications, native_index);
    }
}
fn record_underflow(
    shared: &Shared,
    control: &mut Control,
    notifications: u64,
    native_index: Option<u64>,
) {
    if notifications == 0 {
        return;
    }
    control.snapshot.last_underflow_index = native_index;
    let frame_bytes = (CHANNELS * std::mem::size_of::<f32>()) as u64;
    // This independent stream starts at byte zero and uses only relative zero-
    // offset writes: no seeks/flushes/synchronization stream can shift the origin.
    // Pulse reports the server read index when the underrun happened, not the
    // current client write count when its delayed notification is dispatched.
    let terminal = notifications == 1
        && control.finish.is_some_and(|seal| {
            seal.final_frame != 0
                && control.native_written == seal.final_frame
                && seal
                    .final_frame
                    .checked_mul(frame_bytes)
                    .filter(|end| *end <= i64::MAX as u64)
                    .is_some_and(|end| {
                        native_index.is_some_and(|index| {
                            index <= i64::MAX as u64
                                && index.is_multiple_of(frame_bytes)
                                && index >= end
                        })
                    })
        });
    if terminal {
        shared.terminal_underflows.fetch_add(1, Ordering::Release);
    } else {
        // Latest-index queries cannot identify earlier notices in a batch. Unknown,
        // unaligned or unrepresentable indexes remain faults rather than guessing.
        shared.underruns.fetch_add(notifications, Ordering::Release);
    }
}
#[cfg(test)]
#[path = "playback_eos_tests.rs"]
mod playback_eos_tests;

#[cfg(test)]
mod server_read_tests {
    use super::*;

    #[test]
    fn the_server_read_position_runs_only_while_playing_and_within_the_written_pcm() {
        let at = Instant::now();
        let later = at + Duration::from_millis(100);
        let mut read = ServerRead {
            frames: 4_800,
            playing: true,
            at,
        };
        assert_eq!(read.frames(48_000, at), 4_800);
        assert_eq!(read.frames(48_000, later), 9_600);
        assert_eq!(read.frames(6_000, later), 6_000);
        read.playing = false;
        assert_eq!(read.frames(48_000, later), 4_800);
    }
}

#[cfg(test)]
mod retirement_tests {
    use super::*;

    fn worker(run: impl FnOnce() -> WorkerOutcome + Send + 'static) -> Playback {
        Playback {
            shared: Arc::new(Shared {
                control: Mutex::new(Control {
                    pcm: VecDeque::new(),
                    base_pts: None,
                    accepted: 0,
                    native_written: 0,
                    finish: None,
                    volume: 0.,
                    muted: false,
                    running: false,
                    paused_at: None,
                    policy_paused: false,
                    observed: None,
                    underrun_policy: UnderrunPolicy::Retire,
                    stall: None,
                    snapshot: PlaybackSnapshot::default(),
                }),
                cancelled: AtomicBool::new(false),
                underruns: AtomicU64::new(0),
                underflow_notifications: AtomicU64::new(0),
                terminal_underflows: AtomicU64::new(0),
            }),
            worker: Some(Worker::spawn(run).unwrap()),
            operational_fault: None,
            cleanup_fault: None,
            retirement_started: None,
            finish_fault: None,
            finish_report: None,
        }
    }
    fn fault() -> WorkerOutcome {
        WorkerOutcome::operational(Err(AudioError::Backend(
            "injected operational failure".into(),
        )))
    }
    #[test]
    fn grouped_constructor_rejects_ambiguous_tokens_without_native_work() {
        for token in ["", "with space", "/raw/path", "two\0groups", "юникод"] {
            assert!(Playback::new_grouped(PlaybackOptions::default(), token.into()).is_err());
        }
        assert!(validate_group(&"a".repeat(129)).is_err());
        assert!(validate_group(&"a".repeat(128)).is_ok());
        assert!(validate_group("lease:owned-1.test_2").is_ok());
    }
    #[test]
    fn group_fence_matches_only_the_exact_native_property() {
        assert!(group_property_matches(
            Some(b"owned-group\0"),
            b"owned-group\0"
        ));
        assert!(!group_property_matches(
            Some(b"owned-group-other\0"),
            b"owned-group\0"
        ));
        assert!(!group_property_matches(
            Some(b"owned-group"),
            b"owned-group\0"
        ));
        assert!(!group_property_matches(None, b"owned-group\0"));
    }
    #[test]
    fn default_output_policy_requires_new_epoch_for_missing_or_replaced_route() {
        assert!(!default_output_changed("owned-a", Some("owned-a")));
        assert!(default_output_changed("owned-a", Some("owned-b")));
        assert!(default_output_changed("owned-a", None));
    }
    #[test]
    fn nonblocking_retirement_retains_owner_and_rejects_producers_until_join() {
        let (release, wait) = std::sync::mpsc::channel();
        let mut playback = worker(move || {
            wait.recv().unwrap();
            WorkerOutcome::operational(Ok(()))
        });
        assert!(playback.poll_retire().unwrap().is_none());
        assert!(playback.worker.is_some());
        assert!(playback.submit(&[0.; 960], Duration::ZERO).is_err());
        playback.retirement_started = Some(Instant::now() - Duration::from_secs(4));
        assert!(matches!(
            playback.poll_retire(),
            Err(AudioError::Timeout(_))
        ));
        assert!(playback.worker.is_some());
        release.send(()).unwrap();
        playback.retire().unwrap();
        assert!(playback.poll_retire().unwrap().is_some());
    }
    #[test]
    fn stalled_dispatch_rejects_new_pcm_and_clears_old_queue() {
        let mut playback = worker(|| WorkerOutcome::operational(Ok(())));
        {
            let mut control = playback.shared.control.lock().unwrap();
            control.running = true;
            control.observed = Some((Instant::now() - Duration::from_secs(2), SystemTime::now()));
            control.pcm.extend([0.5; 960]);
        }
        assert!(playback.submit(&[0.; 960], Duration::ZERO).is_err());
        assert_eq!(
            playback.snapshot().recovery_reason,
            Some(PlaybackRecoveryReason::SuspendGap)
        );
        assert_eq!(playback.snapshot().queued_frames, 0);
        playback.retire().unwrap();
    }
    #[test]
    fn dispatch_gap_is_a_hold_under_hold_policy_up_to_its_bound() {
        use UnderrunPolicy::{Hold, Retire};
        let ms = Duration::from_millis;
        assert_eq!(gap_verdict(Retire, ms(500)), GapVerdict::Continue);
        assert_eq!(gap_verdict(Retire, ms(501)), GapVerdict::Resync);
        assert_eq!(gap_verdict(Hold, ms(500)), GapVerdict::Continue);
        assert_eq!(gap_verdict(Hold, ms(501)), GapVerdict::Hold);
        assert_eq!(gap_verdict(Hold, HOLD_GAP_BOUND), GapVerdict::Hold);
        assert_eq!(
            gap_verdict(Hold, HOLD_GAP_BOUND + ms(1)),
            GapVerdict::Resync
        );
        // The producer side defers a holdable gap to the worker: new PCM is
        // accepted and the queue kept; a gap past the bound still resyncs.
        let mut playback = worker(|| WorkerOutcome::operational(Ok(())));
        playback.set_underrun_policy(Hold);
        {
            let mut control = playback.shared.control.lock().unwrap();
            control.running = true;
            control.observed = Some((Instant::now() - ms(800), SystemTime::now()));
            control.pcm.extend([0.5; 960]);
        }
        assert_eq!(
            playback.submit(&[0.; 960], Duration::ZERO).unwrap(),
            SubmitStatus::Accepted
        );
        assert_eq!(playback.snapshot().recovery_reason, None);
        assert_eq!(playback.snapshot().queued_frames, 960);
        playback.shared.control.lock().unwrap().observed =
            Some((Instant::now() - ms(2_500), SystemTime::now()));
        assert!(playback.submit(&[0.; 960], frame_time(480)).is_err());
        assert_eq!(
            playback.snapshot().recovery_reason,
            Some(PlaybackRecoveryReason::SuspendGap)
        );
        playback.retire().unwrap();
    }
    #[test]
    fn paused_wall_time_expires_only_on_resume_and_preserves_controls() {
        let mut playback = worker(|| WorkerOutcome::operational(Ok(())));
        playback.set_volume(0.4).unwrap();
        playback.set_muted(true);
        {
            let mut control = playback.shared.control.lock().unwrap();
            control.paused_at = Some((Instant::now() - Duration::from_secs(3), SystemTime::now()));
            control.pcm.extend([0.5; 960]);
        }
        assert_eq!(playback.snapshot().recovery_reason, None);
        assert_eq!(playback.snapshot().queued_frames, 480);
        playback.start();
        assert_eq!(
            playback.snapshot().recovery_reason,
            Some(PlaybackRecoveryReason::SuspendGap)
        );
        let control = playback.shared.control.lock().unwrap();
        assert!(!control.running);
        assert_eq!(control.volume, 0.4);
        assert!(control.muted);
        drop(control);
        playback.retire().unwrap();
    }
    #[test]
    fn short_pause_preserves_queued_epoch_but_boottime_gap_requires_resync() {
        let mut playback = worker(|| WorkerOutcome::operational(Ok(())));
        {
            let mut control = playback.shared.control.lock().unwrap();
            control.running = true;
            control.pcm.extend([0.5; 960]);
        }
        playback.pause();
        playback.start();
        assert_eq!(playback.snapshot().queued_frames, 480);
        assert_eq!(playback.snapshot().recovery_reason, None);
        let now = Instant::now();
        let wall = SystemTime::now();
        assert_eq!(
            gap_since((now, wall - Duration::from_secs(3)), now, wall),
            Duration::from_secs(3)
        );
        assert_eq!(
            gap_since((now, wall), now + Duration::from_millis(100), wall),
            Duration::from_millis(100)
        );
        playback.retire().unwrap();
    }
    #[test]
    fn operational_fault_retires_successfully_and_remains_visible() {
        let mut playback = worker(fault);
        let report = playback.retire().unwrap();
        assert!(report.operational_fault.is_some());
        assert_eq!(playback.snapshot().state, PlaybackState::Failed);
        assert!(playback.snapshot().error.is_some());
        assert!(playback.retire().unwrap().operational_fault.is_some());
    }
    #[test]
    fn legacy_stop_reports_operational_fault_only_on_first_join() {
        let mut playback = worker(fault);
        assert!(playback.stop().is_err());
        playback.stop().unwrap();
        assert_eq!(playback.snapshot().state, PlaybackState::Failed);
    }
    #[test]
    fn native_disconnect_failure_is_a_cleanup_error() {
        let mut playback = worker(|| WorkerOutcome {
            operational_fault: None,
            cleanup: Err(AudioError::Backend(
                "injected native disconnect failure".into(),
            )),
            finish: None,
        });
        assert!(matches!(playback.retire(), Err(AudioError::Backend(_))));
        assert!(playback.operational_fault.is_none());
        assert!(playback.retire().is_err());
        assert_eq!(playback.snapshot().state, PlaybackState::Failed);
    }
    #[test]
    fn panicked_worker_is_a_cleanup_error() {
        let mut playback = worker(|| panic!("injected worker panic"));
        assert!(matches!(playback.retire(), Err(AudioError::Backend(_))));
        assert!(playback.retire().is_err());
        assert_eq!(playback.snapshot().state, PlaybackState::Failed);
    }
    #[test]
    fn join_timeout_preserves_worker_until_retirement() {
        let (release, wait) = std::sync::mpsc::channel();
        let mut playback = worker(move || {
            wait.recv().unwrap();
            WorkerOutcome::operational(Ok(()))
        });
        assert!(matches!(
            playback.retire_with_timeout(Duration::ZERO),
            Err(AudioError::Timeout(_))
        ));
        assert!(playback.worker.is_some());
        release.send(()).unwrap();
        playback.retire().unwrap();
    }
    #[test]
    fn policy_pause_keeps_frozen_pcm_identity_and_cannot_hide_fault_or_seal() {
        let mut playback = worker(|| WorkerOutcome::operational(Ok(())));
        {
            let mut c = playback.shared.control.lock().unwrap();
            c.running = true;
            c.pcm.extend([0.25, 0.25]);
            c.accepted = 1;
            c.base_pts = Some(Duration::from_secs(7));
            c.snapshot.generation = 42;
        }
        playback.set_policy_paused(true).unwrap();
        {
            let c = playback.shared.control.lock().unwrap();
            assert!(c.policy_paused && c.running);
            assert!(c.paused_at.is_none());
            assert_eq!(c.accepted, 1);
            assert_eq!(c.pcm.len(), 2);
            assert_eq!(c.base_pts, Some(Duration::from_secs(7)));
            assert_eq!(c.snapshot.generation, 42);
        }
        assert!(
            playback.begin_finish().is_err(),
            "intentional pause never seals queued PCM"
        );
        playback.set_policy_paused(false).unwrap();
        {
            let mut c = playback.shared.control.lock().unwrap();
            c.paused_at = Some((
                Instant::now() - Duration::from_secs(60),
                SystemTime::now() - Duration::from_secs(60),
            ));
        }
        playback.set_policy_paused(true).unwrap();
        playback.set_policy_paused(false).unwrap();
        assert!(
            playback.shared.control.lock().unwrap().paused_at.is_some(),
            "legacy pause evidence cannot be cleared by policy"
        );
        playback.start();
        assert!(
            playback.snapshot().recovery_reason.is_some(),
            "legacy long-pause semantics retained"
        );
        assert!(playback.set_policy_paused(false).is_err());
        let mut sealed = worker(|| WorkerOutcome::operational(Ok(())));
        sealed.begin_finish().unwrap();
        assert!(sealed.set_policy_paused(false).is_err());
        assert!(sealed.set_policy_paused(true).is_err());
        assert!(
            sealed.shared.cancelled.load(Ordering::Acquire),
            "post-seal pause cancels, never fakes EOS"
        );
    }
}
