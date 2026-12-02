//! Verified output-monitor capture. Native objects never leave the worker thread;
//! the native stream lives in a per-OS backend module with the same API
//! (decision `platform/cfg-module-boundary`).
// Capture policy below (halt, query progress, analyzer dispatch) is consumed only
// by a native backend; Pulse is the only one today.
#![cfg_attr(
    not(target_os = "linux"),
    allow(dead_code, reason = "capture policy has no native backend on this OS")
)]
use crate::{
    AudioError, SAMPLE_RATE, SceneSpectrumAnalyzer, SceneSpectrumSnapshot, SpectrumAnalyzer,
    SpectrumSnapshot, SpectrumState,
    monitor_trace::{MonitorRawLimits, MonitorRawRecording, MonitorRawStatus, Recorder},
    scene_spectrum::SCENE_RATE,
};
use std::{
    convert::Infallible,
    io,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU8, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// PulseAudio-compatible server (including PipeWire): monitor resolution and capture.
#[cfg(target_os = "linux")]
mod pulse;
#[cfg(target_os = "linux")]
use pulse as native;
/// No native capture backend on this OS: constructors fail closed.
#[cfg(not(target_os = "linux"))]
mod native {
    use super::{AudioError, CaptureEnd, CaptureProfile, MonitorTarget, Recorder, Shared};
    const UNSUPPORTED: &str = "output monitor capture has no native backend on this OS";
    pub(super) fn ensure_available() -> Result<(), AudioError> {
        Err(AudioError::Unsupported(UNSUPPORTED))
    }
    pub(super) fn capture<const RAW: bool>(
        _: &Shared,
        _: &MonitorTarget,
        _: u64,
        _: CaptureProfile,
        _: &mut Option<Recorder>,
    ) -> Result<CaptureEnd, AudioError> {
        Err(AudioError::Unsupported(UNSUPPORTED))
    }
}

/// Selects an output monitor; the default input source is never consulted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MonitorTarget {
    /// Follow the server's default output sink.
    DefaultSinkMonitor,
    /// Explicit source, accepted only after reciprocal sink-monitor verification.
    MonitorSource(String),
    /// Monitor of an explicit sink.
    Sink(String),
}
/// Delay between failed connection attempts; cancel and pause cut it short.
const RETRY_DELAY: Duration = Duration::from_secs(1);

/// Why the monitor cannot be read, by the step of a capture attempt that
/// failed. Stable for status codes; the English diagnostic stays beside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum MonitorFailureKind {
    /// The sound server has no default output (sink) to follow.
    NoDefaultSink,
    /// The output or its monitor could not be opened or read.
    MonitorOpenFailed,
    /// No sound server could be reached, or this OS has no capture backend.
    BackendUnavailable,
}
impl MonitorFailureKind {
    fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::NoDefaultSink,
            2 => Self::BackendUnavailable,
            _ => Self::MonitorOpenFailed,
        }
    }
}

/// The last failure of a capture: its kind and the diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorFailure {
    /// The step that failed.
    pub kind: MonitorFailureKind,
    /// English diagnostic of the error.
    pub reason: Arc<str>,
}

struct Shared {
    snapshot: Mutex<SpectrumSnapshot>,
    scene_snapshot: Mutex<SceneSpectrumSnapshot>,
    last_error: Mutex<Option<MonitorFailure>>,
    /// What an error now means: the step the capture attempt has reached
    /// (a [`MonitorFailureKind`] as `u8`), set by the native backend.
    step: AtomicU8,
    cancelled: AtomicBool,
    /// Owner-requested suspension: the worker releases its Pulse connection
    /// and parks until resumed or cancelled.
    paused: AtomicBool,
    /// Taken by every signaller between its flag store and the notify, so a
    /// worker that checked the flags under this lock cannot miss the wakeup.
    parking: Mutex<()>,
    wake: Condvar,
}
impl Shared {
    fn new() -> Self {
        Self {
            snapshot: Mutex::new(SpectrumSnapshot::zero(SpectrumState::Unavailable, 0)),
            scene_snapshot: Mutex::new(SceneSpectrumSnapshot::zero(SpectrumState::Unavailable, 0)),
            last_error: Mutex::new(None),
            step: AtomicU8::new(MonitorFailureKind::MonitorOpenFailed as u8),
            cancelled: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            parking: Mutex::new(()),
            wake: Condvar::new(),
        }
    }
    /// Marks the step the capture attempt has reached; an error from now on
    /// is reported as `kind`.
    pub(super) fn step(&self, kind: MonitorFailureKind) {
        self.step.store(kind as u8, Ordering::Release);
    }
    /// The failure an `error` at the current step means. A missing backend
    /// is always `BackendUnavailable`, whatever the step.
    fn failure(&self, error: &AudioError) -> MonitorFailure {
        let kind = match error {
            AudioError::Unsupported(_) => MonitorFailureKind::BackendUnavailable,
            _ => MonitorFailureKind::from_u8(self.step.load(Ordering::Acquire)),
        };
        MonitorFailure {
            kind,
            reason: error.to_string().into(),
        }
    }
    fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
    /// Whether the current capture must end; raw traces never honour pause.
    fn halted(&self, honor_pause: bool) -> bool {
        self.cancelled() || (honor_pause && self.paused.load(Ordering::Acquire))
    }
    fn signal(&self) {
        drop(self.parking.lock().expect("monitor parking lock poisoned"));
        self.wake.notify_all();
    }
    /// Blocks without any wakeups while paused. Returns true once cancelled.
    fn park_while_paused(&self) -> bool {
        let mut guard = self.parking.lock().expect("monitor parking lock poisoned");
        while self.paused.load(Ordering::Acquire) && !self.cancelled() {
            guard = self
                .wake
                .wait(guard)
                .expect("monitor parking lock poisoned");
        }
        self.cancelled()
    }
    /// Sleeps up to `limit`, returning early once halted.
    fn delay(&self, limit: Duration, honor_pause: bool) {
        let deadline = Instant::now() + limit;
        let mut guard = self.parking.lock().expect("monitor parking lock poisoned");
        while !self.halted(honor_pause) {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if left.is_zero() {
                break;
            }
            guard = self
                .wake
                .wait_timeout(guard, left)
                .expect("monitor parking lock poisoned")
                .0;
        }
    }
}
enum WorkerThread {
    Plain(JoinHandle<()>),
    Raw(JoinHandle<Recorder>),
}

/// The monitor thread and the channel it closes as its last action.
struct Worker {
    thread: WorkerThread,
    // Keep MonitorCapture Sync. Only its mutable owner can receive completion.
    done: Mutex<mpsc::Receiver<Infallible>>,
}
impl Worker {
    fn spawn<T: Send + 'static>(
        kind: impl FnOnce(JoinHandle<T>) -> WorkerThread,
        run: impl FnOnce() -> T + Send + 'static,
    ) -> io::Result<Self> {
        let (done_send, done) = mpsc::channel::<Infallible>();
        let thread = thread::Builder::new()
            .name("audio-monitor".into())
            .spawn(move || {
                let _done = done_send;
                run()
            })?;
        Ok(Self {
            thread: kind(thread),
            done: Mutex::new(done),
        })
    }

    fn wait_until(&mut self, deadline: Instant) -> bool {
        let done = self
            .done
            .get_mut()
            .expect("monitor completion lock poisoned");
        match done.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Err(mpsc::RecvTimeoutError::Disconnected) => true,
            Err(mpsc::RecvTimeoutError::Timeout) => false,
            Ok(never) => match never {},
        }
    }
}
struct RawOwner {
    status: Arc<Mutex<MonitorRawStatus>>,
    recording: Option<MonitorRawRecording>,
    joined: bool,
    taken: bool,
    cleanup_fault: Option<Arc<str>>,
}
pub struct MonitorCapture {
    shared: Arc<Shared>,
    worker: Option<Worker>,
    raw: Option<RawOwner>,
}
impl std::fmt::Debug for MonitorCapture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MonitorCapture")
            .field("snapshot", &self.snapshot(Instant::now()))
            .finish_non_exhaustive()
    }
}
impl MonitorCapture {
    /// Start asynchronous connection. Unavailable servers publish zero Unavailable data.
    /// # Errors
    /// Rejects malformed names or failure to spawn the worker.
    pub fn new(target: MonitorTarget) -> Result<Self, AudioError> {
        Self::with_profile(target, CaptureProfile::Web)
    }
    fn with_profile(target: MonitorTarget, profile: CaptureProfile) -> Result<Self, AudioError> {
        if let MonitorTarget::MonitorSource(name) | MonitorTarget::Sink(name) = &target
            && (name.is_empty() || name.len() > 256 || name.contains('\0'))
        {
            return Err(AudioError::Input("invalid monitor target"));
        }
        native::ensure_available()?;
        Self::spawn_plain(profile, move |shared, generation| {
            native::capture::<false>(shared, &target, generation, profile, &mut None)
        })
    }
    fn spawn_plain(
        profile: CaptureProfile,
        mut attempt: impl FnMut(&Shared, u64) -> Result<CaptureEnd, AudioError> + Send + 'static,
    ) -> Result<Self, AudioError> {
        let shared = Arc::new(Shared::new());
        let work = Arc::clone(&shared);
        let worker = Worker::spawn(WorkerThread::Plain, move || {
            run_plain(&work, profile, &mut attempt)
        })?;
        Ok(Self {
            shared,
            worker: Some(worker),
            raw: None,
        })
    }
    /// Allocate a bounded raw recorder before starting one capture worker.
    /// Raw status/bytes never come from FFT snapshots. Default `new` has no recorder.
    /// # Errors
    /// Invalid target/limits, allocation or worker creation failure.
    pub fn new_with_raw_trace(
        target: MonitorTarget,
        limits: MonitorRawLimits,
    ) -> Result<Self, AudioError> {
        if target == MonitorTarget::DefaultSinkMonitor {
            return Err(AudioError::Input(
                "raw trace requires an explicit output monitor",
            ));
        }
        if let MonitorTarget::MonitorSource(name) | MonitorTarget::Sink(name) = &target
            && (name.is_empty() || name.len() > 256 || name.contains('\0'))
        {
            return Err(AudioError::Input("invalid monitor target"));
        }
        native::ensure_available()?;
        let (recorder, status) = Recorder::allocate(limits)?;
        let shared = Arc::new(Shared::new());
        let work = Arc::clone(&shared);
        let worker = Worker::spawn(WorkerThread::Raw, move || {
            let mut raw = Some(recorder);
            let mut generation = 0_u64;
            while !work.cancelled.load(Ordering::Acquire)
                && !raw.as_mut().expect("raw recorder").expired()
            {
                let Some(next) = generation.checked_add(1) else {
                    raw.as_mut().expect("raw recorder").counter_overflow();
                    break;
                };
                generation = next;
                raw.as_mut().expect("raw recorder").attempt(generation);
                publish(
                    &work,
                    SpectrumSnapshot::zero(SpectrumState::Unavailable, generation),
                );
                let end = native::capture::<true>(
                    &work,
                    &target,
                    generation,
                    CaptureProfile::Web,
                    &mut raw,
                );
                record_raw_capture_end(&work, raw.as_mut().expect("raw recorder"), end);
                if raw.as_mut().expect("raw recorder").expired() {
                    break;
                }
                publish(
                    &work,
                    SpectrumSnapshot::zero(SpectrumState::Unavailable, generation),
                );
                work.delay(RETRY_DELAY, false);
            }
            raw.as_mut().expect("raw recorder").stopped();
            publish(
                &work,
                SpectrumSnapshot::zero(SpectrumState::Stopped, generation),
            );
            raw.expect("raw recorder")
        })?;
        Ok(Self {
            shared,
            worker: Some(worker),
            raw: Some(RawOwner {
                status,
                recording: None,
                joined: false,
                taken: false,
                cleanup_fault: None,
            }),
        })
    }
    /// Copy bounded metadata only; Ready/first-data are not sample alignment proof.
    pub fn raw_status(&self) -> Option<MonitorRawStatus> {
        self.raw
            .as_ref()
            .map(|raw| *raw.status.lock().expect("raw status lock poisoned"))
    }
    /// Move forensic storage once, only after this owner's successful explicit stop/join.
    /// Invalid recordings remain invalid. Stopped state alone cannot unlock storage.
    /// # Errors
    /// Not enabled, cleanup unconfirmed, not joined, or recording already taken.
    pub fn take_raw_recording(&mut self) -> Result<MonitorRawRecording, AudioError> {
        let raw = self
            .raw
            .as_mut()
            .ok_or(AudioError::Input("raw trace not enabled"))?;
        if let Some(fault) = &raw.cleanup_fault {
            return Err(AudioError::Backend(fault.to_string()));
        }
        if !raw.joined {
            return Err(AudioError::Input(
                "raw recording requires successful explicit stop/join",
            ));
        }
        if raw.taken {
            return Err(AudioError::Input("raw recording already taken"));
        }
        let recording = raw
            .recording
            .take()
            .ok_or(AudioError::Input("raw recording unavailable"))?;
        raw.taken = true;
        Ok(recording)
    }
    /// Copy only the latest bounded analysis, suppressing stale values.
    pub fn snapshot(&self, now: Instant) -> SpectrumSnapshot {
        self.shared
            .snapshot
            .lock()
            .expect("monitor lock poisoned")
            .at(now)
    }
    /// Most recent connection/capture failure, cleared after a fresh FFT window.
    pub fn failure_reason(&self) -> Option<Arc<str>> {
        self.failure().map(|failure| failure.reason)
    }
    /// [`Self::failure_reason`] with the step that failed.
    pub fn failure(&self) -> Option<MonitorFailure> {
        self.shared
            .last_error
            .lock()
            .expect("monitor error lock poisoned")
            .clone()
    }
    /// Suspend or resume capture without replacing the worker.
    ///
    /// While paused the worker closes its Pulse stream and connection and
    /// parks without wakeups; snapshots read Unavailable. Resuming starts a new
    /// generation, so consumers drop pre-pause history before fresh windows.
    /// Raw-trace captures keep recording: their evidence must stay contiguous.
    pub fn set_paused(&self, paused: bool) {
        if self.raw.is_some() {
            return;
        }
        if self.shared.paused.swap(paused, Ordering::AcqRel) != paused {
            self.shared.signal();
        }
    }
    /// Cancel and join within three seconds.
    /// # Errors
    /// Reports bounded shutdown timeout or worker panic.
    pub fn stop(&mut self) -> Result<(), AudioError> {
        self.shared.cancelled.store(true, Ordering::Release);
        self.shared.signal();
        let deadline = Instant::now() + Duration::from_secs(3);
        if let Some(worker) = &mut self.worker
            && !worker.wait_until(deadline)
        {
            if let Some(raw) = &mut self.raw {
                raw.cleanup_fault
                    .get_or_insert_with(|| "joining monitor deadline".into());
            }
            return Err(AudioError::Timeout("joining monitor"));
        }
        if let Some(worker) = self.worker.take() {
            match worker.thread {
                WorkerThread::Plain(worker) => worker
                    .join()
                    .map_err(|_| AudioError::Backend("monitor worker panicked".into()))?,
                WorkerThread::Raw(worker) => match worker.join() {
                    Ok(recorder) => {
                        let raw = self.raw.as_mut().expect("raw owner");
                        if raw.cleanup_fault.is_none() {
                            raw.recording = Some(recorder.joined());
                            raw.joined = true;
                        } else {
                            raw.recording = Some(recorder.unconfirmed());
                        }
                    }
                    Err(_) => {
                        let raw = self.raw.as_mut().expect("raw owner");
                        raw.cleanup_fault
                            .get_or_insert_with(|| "monitor worker panicked".into());
                    }
                },
            }
        }
        if let Some(fault) = self.raw.as_ref().and_then(|raw| raw.cleanup_fault.as_ref()) {
            return Err(AudioError::Backend(fault.to_string()));
        }
        Ok(())
    }
}
impl Drop for MonitorCapture {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}
/// Owns one Scene-profile stream; Web/raw capture remains a separate typed API.
#[derive(Debug)]
pub struct SceneMonitorCapture {
    capture: MonitorCapture,
}
impl SceneMonitorCapture {
    /// Request44100Hz stereo float capture of a verified output monitor.
    /// # Errors
    /// Rejects malformed targets or worker creation failure.
    pub fn new(target: MonitorTarget) -> Result<Self, AudioError> {
        Ok(Self {
            capture: MonitorCapture::with_profile(target, CaptureProfile::Scene)?,
        })
    }
    /// Latest Scene16 destination snapshot, with backend freshness suppression.
    pub fn snapshot(&self, now: Instant) -> SceneSpectrumSnapshot {
        self.capture
            .shared
            .scene_snapshot
            .lock()
            .expect("Scene monitor lock poisoned")
            .at(now)
    }
    /// Most recent connection failure; cleared after a completed fresh window.
    pub fn failure_reason(&self) -> Option<Arc<str>> {
        self.capture.failure_reason()
    }
    /// [`Self::failure_reason`] with the step that failed.
    pub fn failure(&self) -> Option<MonitorFailure> {
        self.capture.failure()
    }
    /// Release or reacquire the capture; see [`MonitorCapture::set_paused`].
    pub fn set_paused(&self, paused: bool) {
        self.capture.set_paused(paused);
    }
    /// Cancel and join the single owned capture worker.
    /// # Errors
    /// Reports bounded cleanup failures exactly as the shared capture owner does.
    pub fn stop(&mut self) -> Result<(), AudioError> {
        self.capture.stop()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureProfile {
    Web,
    Scene,
}
impl CaptureProfile {
    const FRAME_BYTES: usize = 8;
    fn rate(self) -> u32 {
        match self {
            Self::Web => SAMPLE_RATE,
            Self::Scene => SCENE_RATE,
        }
    }
    fn fragment_bytes(self) -> usize {
        (self.rate() / 100) as usize * Self::FRAME_BYTES
    }
    fn maximum_bytes(self) -> usize {
        (self.rate() / 4) as usize * Self::FRAME_BYTES
    }
}
// Both analyzers own preallocated bounded workspaces. No profile dispatch allocates per chunk.
enum Analyzer {
    Web(SpectrumAnalyzer),
    Scene(SceneSpectrumAnalyzer),
}
impl Analyzer {
    fn new(profile: CaptureProfile, generation: u64) -> Self {
        match profile {
            CaptureProfile::Web => Self::Web(SpectrumAnalyzer::new(generation)),
            CaptureProfile::Scene => Self::Scene(SceneSpectrumAnalyzer::new(generation)),
        }
    }
    fn reset(&mut self, shared: &Shared) {
        match self {
            Self::Web(a) => publish(shared, a.reset_history()),
            Self::Scene(a) => publish_scene(shared, a.reset_history()),
        }
    }
    fn push(&mut self, shared: &Shared, pcm: &[f32], at: Instant) -> Result<(), AudioError> {
        match self {
            Self::Web(a) => {
                if let Some(s) = a.push(pcm, at)? {
                    publish(shared, s)
                }
            }
            Self::Scene(a) => {
                if let Some(s) = a.push(pcm, at)? {
                    publish_scene(shared, s)
                }
            }
        }
        Ok(())
    }
}
/// Plain worker body: one capture attempt per generation, parked while paused.
fn run_plain(
    work: &Shared,
    profile: CaptureProfile,
    attempt: &mut impl FnMut(&Shared, u64) -> Result<CaptureEnd, AudioError>,
) {
    let mut generation = 0;
    while !work.park_while_paused() {
        generation += 1;
        publish_state(work, profile, SpectrumState::Unavailable, generation);
        // An attempt aborted by stop or pause is not a monitor failure.
        if let Err(error) = attempt(work, generation)
            && !work.halted(true)
        {
            let failure = work.failure(&error);
            *work.last_error.lock().expect("monitor error lock poisoned") = Some(failure);
        }
        publish_state(work, profile, SpectrumState::Unavailable, generation);
        work.delay(RETRY_DELAY, true);
    }
    publish_state(work, profile, SpectrumState::Stopped, generation);
}
fn publish_state(shared: &Shared, profile: CaptureProfile, state: SpectrumState, generation: u64) {
    match profile {
        CaptureProfile::Web => publish(shared, SpectrumSnapshot::zero(state, generation)),
        CaptureProfile::Scene => {
            publish_scene(shared, SceneSpectrumSnapshot::zero(state, generation))
        }
    }
}
fn publish_scene(shared: &Shared, snapshot: SceneSpectrumSnapshot) {
    if snapshot.state == SpectrumState::Fresh {
        *shared
            .last_error
            .lock()
            .expect("monitor error lock poisoned") = None;
    }
    *shared
        .scene_snapshot
        .lock()
        .expect("Scene monitor lock poisoned") = snapshot;
}
fn publish(shared: &Shared, snapshot: SpectrumSnapshot) {
    if snapshot.state == SpectrumState::Fresh {
        *shared
            .last_error
            .lock()
            .expect("monitor error lock poisoned") = None;
    }
    *shared.snapshot.lock().expect("monitor lock poisoned") = snapshot;
}

/// Stop condition of one capture attempt: cancellation, plus pause unless raw.
#[derive(Clone, Copy)]
struct Halt<'a> {
    shared: &'a Shared,
    honor_pause: bool,
}
impl Halt<'_> {
    fn now(self) -> bool {
        self.shared.halted(self.honor_pause)
    }
}
// Keep cancellation/deadline decisions shared with fault controls. Item storage
// alone is never a completion receipt, and a later Error always rejects it.
fn query_progress(
    cancelled: bool,
    completion: Option<bool>,
    expired: bool,
) -> Result<bool, AudioError> {
    if cancelled {
        return Err(AudioError::Input("monitor cancelled"));
    }
    match completion {
        Some(false) => Err(AudioError::Backend("output monitor query failed".into())),
        Some(true) => Ok(true),
        None if expired => Err(AudioError::Timeout("querying output monitor")),
        None => Ok(false),
    }
}
#[derive(Debug, PartialEq, Eq)]
enum CaptureEnd {
    RequestedStop,
    RawDeadline,
}

fn record_raw_capture_end(
    shared: &Shared,
    raw: &mut Recorder,
    end: Result<CaptureEnd, AudioError>,
) {
    match end {
        // Only the capture loop can establish a successful requested stop.
        // A later cancellation cannot relabel a native error as clean shutdown.
        Ok(CaptureEnd::RequestedStop) => {}
        Ok(CaptureEnd::RawDeadline) => raw.disconnect(),
        Err(error) => {
            raw.error();
            *shared
                .last_error
                .lock()
                .expect("monitor error lock poisoned") = Some(shared.failure(&error));
            raw.disconnect();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene_spectrum::frame_duration;

    #[test]
    fn monitor_stop_joins_without_polling() {
        for _ in 0..64 {
            let mut capture = raw_tests::owned_capture(false);
            capture.stop().unwrap();
            assert!(capture.worker.is_none());
            assert!(capture.raw_status().unwrap().joined);
        }

        let (started, ready) = mpsc::channel();
        let mut capture = MonitorCapture::spawn_plain(CaptureProfile::Web, move |shared, _| {
            started.send(()).unwrap();
            shared.delay(Duration::from_secs(10), false);
            Err(AudioError::Input("monitor cancelled"))
        })
        .unwrap();
        ready.recv_timeout(Duration::from_secs(1)).unwrap();
        let start = Instant::now();
        capture.stop().unwrap();
        assert!(start.elapsed() < Duration::from_millis(500));
        assert!(capture.worker.is_none());
    }

    #[test]
    fn capture_profiles_have_ten_millisecond_fragments_and_bounded_maximum() {
        for (profile, rate, fragment, maximum) in [
            (CaptureProfile::Web, 48000, 3840, 96000),
            (CaptureProfile::Scene, 44100, 3528, 88200),
        ] {
            assert_eq!(profile.rate(), rate);
            assert_eq!(profile.fragment_bytes(), fragment);
            assert_eq!(profile.maximum_bytes(), maximum);
            assert_eq!(
                fragment / CaptureProfile::FRAME_BYTES,
                (rate / 100) as usize
            );
            assert_eq!(maximum / CaptureProfile::FRAME_BYTES, (rate / 4) as usize);
            assert_eq!(
                frame_duration(fragment / 8, rate).unwrap(),
                Duration::from_millis(10)
            );
            assert_eq!(
                frame_duration(maximum / 8, rate).unwrap(),
                Duration::from_millis(250)
            );
        }
        assert_eq!(
            frame_duration(44101, 44100).unwrap(),
            Duration::new(1, 22675)
        );
        assert_eq!(
            frame_duration(48001, 48000).unwrap(),
            Duration::new(1, 20833)
        );
    }
    #[test]
    fn owned_query_policy_bounds_pending_and_rejects_error_receipts() {
        assert!(!query_progress(false, None, false).unwrap());
        assert!(matches!(
            query_progress(false, Some(false), false),
            Err(AudioError::Backend(_))
        ));
        assert!(matches!(
            query_progress(false, None, true),
            Err(AudioError::Timeout(_))
        ));
        assert!(matches!(
            query_progress(true, None, false),
            Err(AudioError::Input(_))
        ));
        assert!(
            query_progress(false, Some(true), true).unwrap(),
            "completed receipt precedes deadline"
        );
    }
    #[test]
    fn rejects_invalid_explicit_targets_before_spawning() {
        for name in [String::new(), "x".repeat(257), "sink\0suffix".into()] {
            assert!(MonitorCapture::new(MonitorTarget::Sink(name.clone())).is_err());
            assert!(SceneMonitorCapture::new(MonitorTarget::MonitorSource(name.clone())).is_err());
            assert!(MonitorCapture::new(MonitorTarget::MonitorSource(name)).is_err());
        }
    }
}

#[cfg(test)]
mod pause_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    const BOUND: Duration = Duration::from_millis(500);

    fn until(what: &str, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + BOUND;
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(1));
        }
    }
    #[derive(Clone, Default)]
    struct Probe {
        attempts: Arc<AtomicUsize>,
        active: Arc<AtomicBool>,
    }
    impl Probe {
        fn attempts(&self) -> usize {
            self.attempts.load(Ordering::SeqCst)
        }
        fn active(&self) -> bool {
            self.active.load(Ordering::SeqCst)
        }
        /// Stands in for `capture`: a reachable monitor publishes a fresh window
        /// and holds the stream until halted, then reports the abort as an error
        /// (as a query interrupted by stop or pause does).
        fn attempt(
            &self,
            reachable: bool,
        ) -> impl FnMut(&Shared, u64) -> Result<CaptureEnd, AudioError> + Send + 'static {
            let probe = self.clone();
            move |shared, generation| {
                probe.attempts.fetch_add(1, Ordering::SeqCst);
                if !reachable {
                    return Err(AudioError::Backend("injected unreachable server".into()));
                }
                probe.active.store(true, Ordering::SeqCst);
                publish(
                    shared,
                    SpectrumSnapshot {
                        sequence: 1,
                        captured_at: Some(Instant::now()),
                        ..SpectrumSnapshot::zero(SpectrumState::Fresh, generation)
                    },
                );
                while !shared.halted(true) {
                    thread::sleep(Duration::from_millis(1));
                }
                probe.active.store(false, Ordering::SeqCst);
                Err(AudioError::Input("monitor cancelled"))
            }
        }
    }

    #[test]
    fn stop_ends_running_capture_within_bound_without_failure() {
        let probe = Probe::default();
        let mut capture =
            MonitorCapture::spawn_plain(CaptureProfile::Web, probe.attempt(true)).unwrap();
        until("capture start", || probe.active());
        let started = Instant::now();
        capture.stop().unwrap();
        assert!(
            started.elapsed() < BOUND,
            "stop took {:?}",
            started.elapsed()
        );
        assert!(!probe.active());
        assert_eq!(probe.attempts(), 1);
        assert_eq!(
            capture.snapshot(Instant::now()).state,
            SpectrumState::Stopped
        );
        assert_eq!(capture.failure_reason(), None, "stop is not a failure");
    }
    /// The failure carries the step the attempt reached: a missing default
    /// sink, an unreachable server and a monitor that cannot be opened are
    /// told apart; a missing backend is always `BackendUnavailable`.
    #[test]
    fn failure_kind_follows_the_failed_step() {
        for (step, error, expected) in [
            (
                MonitorFailureKind::NoDefaultSink,
                AudioError::Backend("default output sink unavailable".into()),
                MonitorFailureKind::NoDefaultSink,
            ),
            (
                MonitorFailureKind::BackendUnavailable,
                AudioError::Backend("Pulse connection failed".into()),
                MonitorFailureKind::BackendUnavailable,
            ),
            (
                MonitorFailureKind::MonitorOpenFailed,
                AudioError::Backend("monitor stream failed".into()),
                MonitorFailureKind::MonitorOpenFailed,
            ),
            (
                MonitorFailureKind::MonitorOpenFailed,
                AudioError::Unsupported("no backend"),
                MonitorFailureKind::BackendUnavailable,
            ),
        ] {
            let reason = error.to_string();
            let mut error = Some(error);
            let mut capture = MonitorCapture::spawn_plain(CaptureProfile::Web, move |shared, _| {
                shared.step(step);
                Err(error.take().unwrap_or(AudioError::Input("retry")))
            })
            .unwrap();
            until("failure report", || capture.failure().is_some());
            let failure = capture.failure().unwrap();
            assert_eq!(failure.kind, expected, "{reason}");
            assert_eq!(&*failure.reason, reason.as_str());
            capture.stop().unwrap();
        }
    }
    #[test]
    fn stop_interrupts_retry_delay() {
        let probe = Probe::default();
        let mut capture =
            MonitorCapture::spawn_plain(CaptureProfile::Scene, probe.attempt(false)).unwrap();
        until("first failed attempt", || probe.attempts() == 1);
        until("failure report", || capture.failure_reason().is_some());
        let started = Instant::now();
        capture.stop().unwrap();
        // The retry delay is one second; the condvar wakeup must cut it short.
        assert!(
            started.elapsed() < BOUND,
            "stop took {:?}",
            started.elapsed()
        );
        assert_eq!(probe.attempts(), 1);
    }
    #[test]
    fn pause_releases_capture_and_resume_starts_fresh_generation() {
        let probe = Probe::default();
        let mut capture =
            MonitorCapture::spawn_plain(CaptureProfile::Web, probe.attempt(true)).unwrap();
        until("fresh generation 1", || {
            let snapshot = capture.snapshot(Instant::now());
            snapshot.state == SpectrumState::Fresh && snapshot.generation == 1
        });
        capture.set_paused(true);
        until("capture release", || !probe.active());
        until("paused snapshot", || {
            capture.snapshot(Instant::now()).state == SpectrumState::Unavailable
        });
        // Parked: no reconnect attempts while nobody consumes the spectrum.
        thread::sleep(Duration::from_millis(150));
        assert_eq!(probe.attempts(), 1);
        assert!(!probe.active());
        assert_eq!(capture.failure_reason(), None, "pause is not a failure");
        let paused = capture.snapshot(Instant::now());
        assert_eq!(
            (paused.state, paused.generation),
            (SpectrumState::Unavailable, 1)
        );
        capture.set_paused(true);
        capture.set_paused(false);
        until("fresh generation 2", || {
            let snapshot = capture.snapshot(Instant::now());
            snapshot.state == SpectrumState::Fresh && snapshot.generation == 2
        });
        assert_eq!(probe.attempts(), 2);
        // Stopping while paused also joins promptly.
        capture.set_paused(true);
        until("second release", || !probe.active());
        let started = Instant::now();
        capture.stop().unwrap();
        assert!(started.elapsed() < BOUND);
        assert_eq!(probe.attempts(), 2);
    }
    #[test]
    fn worker_paused_from_the_start_never_captures() {
        let probe = Probe::default();
        let shared = Arc::new(Shared::new());
        shared.paused.store(true, Ordering::Release);
        let work = Arc::clone(&shared);
        let mut attempt = probe.attempt(true);
        let worker = thread::spawn(move || run_plain(&work, CaptureProfile::Scene, &mut attempt));
        thread::sleep(Duration::from_millis(150));
        assert_eq!(probe.attempts(), 0);
        assert_eq!(
            shared.scene_snapshot.lock().unwrap().state,
            SpectrumState::Unavailable
        );
        shared.cancelled.store(true, Ordering::Release);
        shared.signal();
        until("worker exit", || worker.is_finished());
        worker.join().unwrap();
        assert_eq!(probe.attempts(), 0);
        let snapshot = *shared.scene_snapshot.lock().unwrap();
        assert_eq!(
            (snapshot.state, snapshot.generation),
            (SpectrumState::Stopped, 0)
        );
    }
    #[test]
    fn raw_traces_ignore_pause_but_not_cancellation() {
        let shared = Shared::new();
        assert!(!shared.halted(true) && !shared.halted(false));
        shared.paused.store(true, Ordering::Release);
        assert!(shared.halted(true) && !shared.halted(false));
        let started = Instant::now();
        shared.delay(Duration::from_secs(5), true);
        assert!(started.elapsed() < BOUND, "paused delay returns at once");
        shared.cancelled.store(true, Ordering::Release);
        assert!(shared.halted(false));
        let started = Instant::now();
        shared.delay(Duration::from_secs(5), false);
        assert!(started.elapsed() < BOUND, "cancelled delay returns at once");
    }
    #[test]
    fn delay_wakes_on_signal_from_another_thread() {
        let shared = Arc::new(Shared::new());
        let work = Arc::clone(&shared);
        let started = Instant::now();
        let sleeper = thread::spawn(move || work.delay(Duration::from_secs(5), false));
        thread::sleep(Duration::from_millis(20));
        shared.cancelled.store(true, Ordering::Release);
        shared.signal();
        sleeper.join().unwrap();
        assert!(
            started.elapsed() < BOUND,
            "delay took {:?}",
            started.elapsed()
        );
    }
}

#[cfg(test)]
mod raw_tests {
    use super::*;
    use crate::monitor_trace::{
        MonitorRawEventKind, MonitorRawFault, MonitorRawIdentity, MonitorRawTiming,
    };
    use std::num::NonZeroU64;
    #[test]
    fn raw_capture_end_preserves_errors_and_faults_but_not_spurious_requested_disconnect() {
        for case in 0..4 {
            let shared = Shared::new();
            // Also model cancellation arriving concurrently with a native error.
            shared.cancelled.store(true, Ordering::Release);
            let (mut raw, _) =
                Recorder::allocate(MonitorRawLimits::new(NonZeroU64::new(1).unwrap()).unwrap())
                    .unwrap();
            raw.attempt(1);
            if case != 1 {
                raw.ready(Some(MonitorRawIdentity {
                    source_index: 1,
                    sink_index: 2,
                    source_output_index: 3,
                    format_code: crate::monitor_trace::FORMAT_F32LE,
                    rate: 48000,
                    channels: 2,
                    channel_map: [1, 2],
                }));
                raw.data(&[0; 8], Instant::now(), MonitorRawTiming::default());
            }
            let end = match case {
                0 | 1 => Ok(CaptureEnd::RequestedStop),
                2 => Err(AudioError::Backend("injected native disconnect".into())),
                _ => {
                    // Expiry cannot erase a previously established admission fault.
                    // The exact WallDeadline edge is separately covered by
                    // monitor_trace::tests::raw_trace_idle_hard_deadline_is_invalid_without_new_data.
                    raw.data(&[0; 8], Instant::now(), MonitorRawTiming::default());
                    Ok(CaptureEnd::RawDeadline)
                }
            };
            record_raw_capture_end(&shared, &mut raw, end);
            raw.stopped();
            let recording = raw.joined();
            let kinds: Vec<_> = recording.events.iter().map(|event| event.kind).collect();
            assert!(recording.status.joined && recording.status.stopped);
            if case != 3 {
                assert_eq!(
                    kinds.last(),
                    Some(&MonitorRawEventKind::Stopped),
                    "case {case}"
                );
            }
            assert_eq!(shared.last_error.lock().unwrap().is_some(), case == 2);
            match case {
                0 => {
                    assert_eq!(
                        kinds,
                        [
                            MonitorRawEventKind::Attempt,
                            MonitorRawEventKind::Ready,
                            MonitorRawEventKind::Data,
                            MonitorRawEventKind::Stopped
                        ]
                    );
                    assert_eq!(recording.status.first_fault, None);
                    assert_eq!(recording.bytes, [0; 8]);
                }
                1 => {
                    assert_eq!(
                        kinds,
                        [MonitorRawEventKind::Attempt, MonitorRawEventKind::Stopped]
                    );
                    assert_eq!(recording.status.first_fault, Some(MonitorRawFault::NoData));
                }
                2 => {
                    assert_eq!(
                        &kinds[kinds.len() - 3..],
                        &[
                            MonitorRawEventKind::Error,
                            MonitorRawEventKind::Disconnect,
                            MonitorRawEventKind::Stopped
                        ]
                    );
                    assert_eq!(
                        recording.status.first_fault,
                        Some(MonitorRawFault::NativeError)
                    );
                }
                _ => {
                    // Halted admission cannot invent extra terminal events.
                    assert_eq!(kinds.last(), Some(&MonitorRawEventKind::Data));
                    assert_eq!(
                        recording.status.first_fault,
                        Some(MonitorRawFault::FrameCap)
                    );
                    assert_eq!(
                        recording.status.admission_fault,
                        Some(MonitorRawFault::FrameCap)
                    );
                }
            }
        }
    }

    pub(super) fn owned_capture(panic: bool) -> MonitorCapture {
        let (mut recorder, status) =
            Recorder::allocate(MonitorRawLimits::new(NonZeroU64::new(480).unwrap()).unwrap())
                .unwrap();
        recorder.attempt(1);
        recorder.ready(Some(MonitorRawIdentity {
            source_index: 1,
            sink_index: 2,
            source_output_index: 3,
            format_code: crate::monitor_trace::FORMAT_F32LE,
            rate: 48000,
            channels: 2,
            channel_map: [1, 2],
        }));
        recorder.data(&[0; 8], Instant::now(), MonitorRawTiming::default());
        let worker = Worker::spawn(WorkerThread::Raw, move || {
            assert!(!panic, "injected raw worker panic");
            recorder.stopped();
            recorder
        })
        .unwrap();
        let shared = Shared::new();
        *shared.snapshot.lock().unwrap() = SpectrumSnapshot::zero(SpectrumState::Stopped, 1);
        MonitorCapture {
            shared: Arc::new(shared),
            worker: Some(worker),
            raw: Some(RawOwner {
                status,
                recording: None,
                joined: false,
                taken: false,
                cleanup_fault: None,
            }),
        }
    }
    #[test]
    fn raw_trace_stopped_snapshot_is_not_actual_join_or_take_permission() {
        let mut capture = owned_capture(false);
        let deadline = Instant::now() + Duration::from_secs(1);
        assert!(capture.worker.as_mut().unwrap().wait_until(deadline));
        assert_eq!(
            capture.snapshot(Instant::now()).state,
            SpectrumState::Stopped
        );
        assert!(capture.raw_status().unwrap().stopped);
        assert!(!capture.raw_status().unwrap().joined);
        assert!(capture.take_raw_recording().is_err());
        capture.stop().unwrap();
        assert!(capture.worker.is_none());
        assert!(capture.raw_status().unwrap().joined);
        let recording = capture.take_raw_recording().unwrap();
        assert_eq!(recording.bytes, [0; 8]);
        assert!(recording.status.joined);
        assert!(capture.take_raw_recording().is_err());
        capture.stop().unwrap();
    }
    #[test]
    fn raw_trace_panic_or_sticky_cleanup_failure_cannot_unlock_recording() {
        let mut panic = owned_capture(true);
        assert!(panic.stop().is_err());
        assert!(panic.stop().is_err());
        assert!(panic.take_raw_recording().is_err());
        assert!(!panic.raw_status().unwrap().joined);
        let mut failed = owned_capture(false);
        failed.raw.as_mut().unwrap().cleanup_fault = Some("injected earlier stop deadline".into());
        assert!(failed.stop().is_err());
        assert!(failed.worker.is_none());
        assert!(failed.raw.as_ref().unwrap().recording.is_some());
        assert!(!failed.raw_status().unwrap().joined);
        assert!(failed.take_raw_recording().is_err());
    }
    #[test]
    fn raw_trace_rejects_implicit_default_and_invalid_explicit_targets_before_spawn() {
        let limits = MonitorRawLimits::new(NonZeroU64::new(480).unwrap()).unwrap();
        assert!(
            MonitorCapture::new_with_raw_trace(MonitorTarget::DefaultSinkMonitor, limits).is_err()
        );
        for value in [String::new(), "x".repeat(257), "sink\0suffix".into()] {
            assert!(
                MonitorCapture::new_with_raw_trace(MonitorTarget::Sink(value), limits).is_err()
            );
        }
    }
}
