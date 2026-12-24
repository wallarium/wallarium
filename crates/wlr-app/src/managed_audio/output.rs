//! Persistent group native writer, isolated from renderer and controller IPC waits.
use anyhow::{Result, ensure};
use std::{
    collections::VecDeque,
    io::Write as _,
    num::NonZeroU64,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use wlr_audio::frames::{checked_frames, frame_time, saturating_frames};
use wlr_audio::{
    AudioError, AudioOutput, PlaybackOptions, PlaybackRecoveryReason, PlaybackSnapshot,
    PlaybackState, UnderrunPolicy,
};

use super::{
    BLOCK, CutReceipt, Gain, LOST, MAX_OUTPUT_LEAD, NATIVE_BUFFER, SERVICE_BOUND, START_FRAMES,
    SourceKey,
    ipc::{Boundary, End, MAX_PACKET, Observation, Writer},
    mixer::LayerId,
    pcm::{Admission, CarriedLayers, CutStage, Handoff, Pump, Reserve},
    producer::{Event as ProducerEvent, Recipe, Worker},
    rate::RateHint,
    reserve_cap_frames, sound_ipc,
};

#[cfg(test)]
use super::RESERVE_CAP_FRAMES;
const TICK: Duration = Duration::from_millis(5);
/// While idle on pause, only the clock publication needs a wake. A quarter
/// of the loss bound leaves room for scheduler delay and a missed observation.
const PAUSED_CLOCK_PERIOD: Duration = Duration::from_millis(LOST.as_millis() as u64 / 4);
/// Producer blocks one actor tick admits into a reserve at most (`fill`).
const FILL_BLOCKS: usize = 8;
const TERMINAL_DELIVERY_BOUND: Duration = Duration::from_millis(100);
/// At most one underrun warning per this interval per actor.
const UNDERRUN_WARN_INTERVAL: Duration = Duration::from_secs(10);

/// Starvation rule (decision `audio/stall-degradation-wallclock`): a native underrun hold up to this long is a
/// short stall — the clock holds, synchronisation first. Longer, the picture
/// detaches onto wall-clock time and the actor restarts the audio path.
/// It covers the short stalls seen live (start 80–300 ms; a 500 ms dispatch
/// gap holds only until the server's next timing reply) and keeps a still
/// picture to half a second instead of the former two.
const DEGRADE_AFTER: Duration = Duration::from_millis(500);
/// How long a presented picture stands still for its first sound
/// ([`Running::start_overdue`]). One track needs 0.12–0.17 s to its first PCM,
/// eight tracks 1.4 s (measured, cold files alike): twice the heaviest scene,
/// so that a loaded machine does not restart a source about to be ready.
const START_LIMIT: Duration = Duration::from_secs(3);
/// Consecutive failed restart attempts that end the actor's own recovery
/// with `Fault` ("attempts exhausted"); the manager then runs the group
/// without sound (decision `groups/sound-failure-keeps-picture`).
const ATTEMPT_LIMIT: usize = 3;
/// Failures older than this do not count toward `ATTEMPT_LIMIT`. It holds the
/// worst case of three attempts (3 x `ATTEMPT_BOUND` + 0.5 s + 1 s backoff = 37.5 s).
const ATTEMPT_WINDOW: Duration = Duration::from_secs(60);
/// One restart attempt that produced no running audio by then has failed.
/// Above the native open bounds (5 s connect + 5 s stream, decision `audio/open-timeouts-5s`) plus
/// the producer's restart and cleanup budget (1 s + 1 s).
const ATTEMPT_BOUND: Duration = Duration::from_secs(12);
/// Flapping bound: more than `FLAP_LIMIT` degraded episodes (entries into
/// Degraded) within `FLAP_WINDOW` mean the sound is unhealthy even though
/// each episode recovered; the actor faults with "audio flapping" and the
/// manager runs the group without sound. Five in five minutes is one every
/// minute, far above a looped track's boundary (Winter: 120 s, at most three
/// per window) and still a burst a listener hears as broken sound.
const FLAP_LIMIT: usize = 5;
const FLAP_WINDOW: Duration = Duration::from_secs(300);
/// Logical generation when the very first native open failed and no native
/// generation exists: only compared for equality by this renderer's clock.
const DETACHED_GENERATION: NonZeroU64 = NonZeroU64::MAX;

/// Rare source preparation owns paths/metadata and a renderer endpoint. Box only
/// this transaction payload; PCM blocks and the per-tick command path stay direct.
pub(crate) struct Preparation {
    pub key: SourceKey,
    pub gain: Gain,
    pub recipe: Recipe,
    pub clock: Writer,
    /// Keep the live producer and its media position across the renderer cut.
    pub continuation: bool,
    /// The source's layers from where it was shown last.
    pub layers: Option<CarriedLayers>,
}

pub(crate) enum Command {
    /// Wake an actor waiting for commands and stop it as the cancellation flag would.
    Stop,
    InitialPresented(NonZeroU64),
    Prepare(Box<Preparation>),
    CancelPreparation(NonZeroU64),
    RetireProducer(NonZeroU64),
    VisualWindow {
        request: NonZeroU64,
        deadline: Instant,
    },
    VisualWithdrawn(NonZeroU64),
    FreshSubmit(NonZeroU64),
    Pause(bool),
    SetMuted(bool),
    /// The wallpaper's own volume and mute, changed live; desktop mute
    /// (`SetMuted`) stays separate.
    SetGain(Gain),
    /// Playback rate in hundredths (`wlr_audio::tempo::MIN_RATE..=MAX_RATE`;
    /// out of range faults the actor: the manager validates first). It takes
    /// effect at the next written fragment, at most one change in flight.
    SetRate(u16),
}

pub(crate) enum Event {
    InitialReady(NonZeroU64),
    /// An empty recipe in the initial source stops the actor. A reversible
    /// replacement is cancelled and acknowledged after its producer joins.
    NoSources(NonZeroU64),
    CandidateReady(NonZeroU64),
    CandidateFailed {
        request: NonZeroU64,
        reason: String,
    },
    CandidateCancelled {
        request: NonZeroU64,
        epoch: NonZeroU64,
    },
    ProducerJoined {
        request: NonZeroU64,
        epoch: NonZeroU64,
    },
    ReserveReady(NonZeroU64),
    Cut(CutReceipt),
    Draining {
        request: NonZeroU64,
        generation: u64,
        output_frame: u64,
    },
    Ended {
        request: NonZeroU64,
        generation: u64,
        output_frame: u64,
        monotonic_ns: u64,
    },
    /// Audio health outside the short Hold: degraded (the media clock runs on
    /// wall-clock, the output plays silence, the actor restarts the audio
    /// path) or recovered (resynchronised by a seek to the clock position).
    /// `Fault` remains only for "the actor's own attempts are exhausted".
    AudioHealth {
        request: NonZeroU64,
        health: AudioHealth,
    },
    /// The audible slope changed: the media clock now runs at `rate`
    /// hundredths (`applied_playback_rate`). Sent once per change, never at
    /// a 1x start.
    RateApplied {
        request: NonZeroU64,
        rate: u16,
    },
    Fault(String),
}

/// Health of the managed audio path reported to the manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AudioHealth {
    /// Starvation past the short Hold: sent on entry and on every new restart
    /// attempt (`attempt` grows).
    Degraded {
        reason: DegradeReason,
        since_ms: u64,
        attempt: u32,
    },
    /// Audio is back and resynchronised; sent once per degraded episode.
    Recovered { degraded_ms: u64, attempts: u32 },
}

/// Why the managed audio path degraded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DegradeReason {
    /// The producer or decoder did not supply audio in time.
    Starved,
    /// The audio server did not connect or open the stream.
    BackendUnavailable,
    /// The output stream stalled (server or system suspend gap).
    SuspendGap,
    /// The decoder failed and is being reopened.
    DecoderFailed,
}

pub(crate) struct Start {
    pub key: SourceKey,
    pub gain: Gain,
    pub recipe: Recipe,
    pub group: crate::audio::GroupClient,
    pub sink: Option<String>,
    pub clock: Writer,
    /// Initial playback rate in hundredths (`wlr_audio::tempo::RATE_ONE` is 1x).
    pub rate: u16,
    /// Desktop mute from the first native open.
    pub muted: bool,
    /// The source's layers from where it was shown last.
    pub layers: Option<CarriedLayers>,
}

/// The controller retains this handle until actual output+producer joins. Saved
/// PIDs never participate in ownership. Only bounded commands cross this boundary.
pub(crate) struct Output {
    commands: SyncSender<Command>,
    events: Receiver<Event>,
    join: Option<JoinHandle<Retirement>>,
    terminal: Option<std::result::Result<Retirement, String>>,
    cancelled: Arc<AtomicBool>,
    /// Set as the actor thread returns, just before it wakes the controller.
    exiting: Arc<AtomicBool>,
}

/// Actor-side event endpoint: every delivery attempt wakes the controller,
/// whose loop otherwise sleeps until one of its fds becomes ready.
#[derive(Clone)]
struct Events {
    sender: SyncSender<Event>,
    wake: crate::wake::Waker,
}

impl Events {
    fn try_send(&self, event: Event) -> std::result::Result<(), TrySendError<Event>> {
        let sent = self.sender.try_send(event);
        self.wake.wake();
        sent
    }
}

pub(crate) struct Retirement {
    pub operational_fault: Option<String>,
    /// The layers of the source the actor played last, for its next actor.
    pub layers: Option<CarriedLayers>,
}

/// Restart of the audio path without the picture (decision `audio/stall-degradation-wallclock`).
struct Recovery {
    /// Spawns the active source's producer again, seeked to the clock.
    source: Source,
    opener: Opener,
    /// Restore desktop mute on every native output opened by this actor.
    muted: bool,
    /// The group lease token the first native output was opened with; the
    /// lease is held for the actor's lifetime, so reopening reuses it.
    token: Option<String>,
    /// A failed native stream whose release is still pending: no new stream
    /// opens in the group before it is released.
    retiring: Option<AudioOutput>,
    /// A native call failed outside `tick` (policy pause); judged next tick.
    native_error: Option<String>,
    /// Entries into Degraded within `FLAP_WINDOW`.
    entries: VecDeque<Instant>,
    #[cfg(test)]
    replacement_worker: Option<Worker>,
    #[cfg(test)]
    simulated_now: Option<Instant>,
}

impl Recovery {
    fn new(source: Source, opener: Opener) -> Self {
        Self {
            source,
            opener,
            muted: false,
            token: None,
            retiring: None,
            native_error: None,
            entries: VecDeque::new(),
            #[cfg(test)]
            replacement_worker: None,
            #[cfg(test)]
            simulated_now: None,
        }
    }
    fn open(
        &mut self,
        sink: Option<String>,
        group: &str,
    ) -> std::result::Result<AudioOutput, AudioError> {
        self.opener.open(sink, group, self.muted)
    }
    /// Test actor: producers are held workers fed by the test, native
    /// outputs come from `outputs` in order (`Err` is a failed open).
    #[cfg(test)]
    fn simulated(outputs: Vec<std::result::Result<wlr_audio::SimulatedOutput, String>>) -> Self {
        let mut recovery = Self::new(Source::Held, Opener::Simulated(outputs.into()));
        recovery.token = Some("cpu-test-only".into());
        recovery
    }
}

/// How a source's producer is (re)started.
enum Source {
    Recipe(Arc<Recipe>),
    /// A held worker without PCM; the test admits blocks to the reserve.
    #[cfg(test)]
    Held,
}

impl Source {
    fn spawn(&self, key: SourceKey, rate: &RateHint) -> Result<Worker> {
        match self {
            Self::Recipe(recipe) => Worker::spawn(key, Arc::clone(recipe), rate.clone()),
            // Dropping the gate lets the held thread end at once.
            #[cfg(test)]
            Self::Held => {
                let _ = rate;
                Ok(Worker::cpu_held(key).0)
            }
        }
    }
}

/// How a native output stream is opened.
enum Opener {
    Native,
    #[cfg(test)]
    Simulated(VecDeque<std::result::Result<wlr_audio::SimulatedOutput, String>>),
}

impl Opener {
    fn open(
        &mut self,
        sink: Option<String>,
        group: &str,
        muted: bool,
    ) -> std::result::Result<AudioOutput, AudioError> {
        match self {
            // All per-source master gain is already attached to the admitted
            // PCM; native gain stays unity across N so queued A cannot receive
            // B gain.
            Self::Native => AudioOutput::open(
                PlaybackOptions {
                    sink,
                    volume: 1.,
                    muted,
                },
                group.to_owned(),
                NATIVE_BUFFER,
                UNDERRUN_POLICY,
            ),
            #[cfg(test)]
            Self::Simulated(outputs) => {
                let _ = (sink, group);
                match outputs.pop_front() {
                    Some(Ok(output)) => {
                        let output =
                            AudioOutput::open_simulated(&output, NATIVE_BUFFER, UNDERRUN_POLICY)?;
                        output.set_muted(muted);
                        Ok(output)
                    }
                    Some(Err(reason)) => Err(AudioError::Backend(reason)),
                    None => Err(AudioError::Backend("no simulated output left".into())),
                }
            }
        }
    }
}

/// One degraded episode: from the first failure to resynchronised audio.
struct Episode {
    reason: DegradeReason,
    since: Instant,
    /// Restart attempts begun in this episode.
    attempt: u32,
    wall: Wall,
    phase: Phase,
    /// Consecutive failed attempts within `ATTEMPT_WINDOW`.
    failures: VecDeque<Instant>,
}

#[derive(Clone, Copy)]
enum Phase {
    Backoff { until: Instant },
    Attempt { started: Instant },
}

/// The detached media clock: logical output frames on wall-clock time,
/// monotonic, stopped while the group is policy-paused.
struct Wall {
    frame: u64,
    at: Instant,
    running: bool,
}

impl Wall {
    fn position(&self, now: Instant) -> u64 {
        if !self.running {
            return self.frame;
        }
        self.frame
            .saturating_add(saturating_frames(now.saturating_duration_since(self.at)))
    }
    fn set_running(&mut self, now: Instant, running: bool) {
        self.frame = self.position(now);
        self.at = now;
        self.running = running;
    }
}

/// Outcome of servicing the native stream for one tick.
enum Native {
    /// The audio path failed; the actor degrades (or the attempt failed).
    Failed(DegradeReason, String),
    Serviced {
        snapshot: PlaybackSnapshot,
        ended: bool,
        stage: Option<CutStage>,
        cut: Option<CutReceipt>,
        /// The native stream itself reports no playback, whatever the pause
        /// policy asks of it.
        stopped: bool,
    },
}

/// What one fill of a reserve from its producer found.
enum Fill {
    Serviced,
    NoSources,
    Fault(String),
}

fn invalidation_reason(snapshot: &PlaybackSnapshot) -> DegradeReason {
    match snapshot.recovery_reason {
        Some(PlaybackRecoveryReason::SuspendGap) => DegradeReason::SuspendGap,
        Some(PlaybackRecoveryReason::Underrun) => DegradeReason::Starved,
        _ => DegradeReason::BackendUnavailable,
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

impl Output {
    /// Longest retirement wait for a single drop or the manager's whole batch.
    /// One producer cleanup (`CLEANUP_BOUND`) and one native release fit within it.
    pub(crate) const DROP_JOIN_BOUND: Duration = Duration::from_secs(2);

    #[cfg(test)]
    pub(crate) fn cpu_channel() -> (Self, SyncSender<Event>, Receiver<Command>) {
        let (commands, receiver) = mpsc::sync_channel(8);
        let (sender, events) = mpsc::sync_channel(64);
        (
            Self {
                commands,
                events,
                join: None,
                terminal: None,
                cancelled: Arc::new(AtomicBool::new(false)),
                exiting: Arc::new(AtomicBool::new(false)),
            },
            sender,
            receiver,
        )
    }
    #[cfg(test)]
    pub(crate) fn cpu_retirement(&mut self, fault: Option<String>) {
        assert!(
            self.join.is_none() && self.terminal.is_none(),
            "no existing test actor owner"
        );
        self.join = Some(thread::spawn(move || Retirement {
            operational_fault: fault,
            layers: Some(CarriedLayers::default()),
        }));
    }

    /// CPU actor that stays blocked until its release sender is dropped.
    #[cfg(test)]
    pub(crate) fn cpu_stuck_actor() -> (Self, mpsc::Sender<()>) {
        let (mut output, _events, _commands) = Self::cpu_channel();
        let (release, stuck) = mpsc::channel();
        output.join = Some(thread::spawn(move || {
            let _ = stuck.recv();
            Retirement {
                operational_fault: None,
                layers: None,
            }
        }));
        (output, release)
    }

    #[cfg(test)]
    pub(crate) fn cpu_panicked_actor() -> Self {
        let (mut output, _events, _commands) = Self::cpu_channel();
        output.join = Some(thread::spawn(|| panic!("test audio actor panicked")));
        output
    }

    /// `wake` is woken after every event and once more as the actor ends.
    pub(crate) fn spawn(start: Start, wake: crate::wake::Waker) -> Result<Self> {
        let (commands, receiver) = mpsc::sync_channel(8);
        let (sender, events) = mpsc::sync_channel(64);
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancelled);
        let exiting = Arc::new(AtomicBool::new(false));
        let worker_exiting = Arc::clone(&exiting);
        let join = thread::Builder::new()
            .name("managed-audio-output".into())
            .spawn(move || {
                let events = Events {
                    sender,
                    wake: wake.clone(),
                };
                let retirement = run(start, receiver, events, &worker_cancel);
                worker_exiting.store(true, Ordering::Release);
                wake.wake();
                retirement
            })?;
        Ok(Self {
            commands,
            events,
            join: Some(join),
            terminal: None,
            cancelled,
            exiting,
        })
    }

    /// Full returns the original command to its owner; the controller must retain
    /// that intent and retry, never interpret backpressure as an acknowledgement.
    pub(crate) fn command(
        &self,
        command: Command,
    ) -> std::result::Result<(), TrySendError<Command>> {
        self.commands.try_send(command)
    }

    pub(crate) fn event(&self) -> Option<Event> {
        self.events.try_recv().ok()
    }
    pub(crate) fn stop(&self) {
        self.cancelled.store(true, Ordering::Release);
        // A full queue already wakes the actor, which will see the flag.
        // A disconnected receiver means the actor has already exited.
        match self.commands.try_send(Command::Stop) {
            Ok(()) | Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {}
        }
    }

    /// Cancels every output before waiting under one deadline. Returns the
    /// number of actors detached so their outputs can be dropped immediately.
    /// Producer workers belong to the actor thread, so their emergency
    /// destructors cannot hold the manager beyond this join deadline.
    pub(crate) fn release_all(outputs: &mut [Self], bound: Duration) -> usize {
        let deadline = Instant::now() + bound;
        for output in outputs.iter() {
            output.stop();
        }
        let mut detached = 0;
        for output in outputs {
            if let Some(join) = output.join.take()
                && crate::thread_stop::join_until(join, deadline).is_none()
            {
                detached += 1;
            }
        }
        detached
    }

    /// The actor thread has returned or is about to: its join is due, but
    /// [`Output::poll_join`] may still see it running for a moment.
    pub(crate) fn exiting(&self) -> bool {
        self.exiting.load(Ordering::Acquire)
    }

    pub(crate) fn poll_join(&mut self) -> Result<Option<&Retirement>> {
        if let Some(join) = self.join.take_if(|join| join.is_finished()) {
            self.terminal = Some(
                join.join()
                    .map_err(|_| "managed output actor panicked".to_owned()),
            );
        }
        match &self.terminal {
            Some(Ok(retired)) => Ok(Some(retired)),
            Some(Err(fault)) => anyhow::bail!("{fault}"),
            None => Ok(None),
        }
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        // Emergency teardown only; normal manager paths use Stop+poll_join and
        // retain quarantine. `cancelled` stops the actor; its own retirement
        // still releases every producer and native stream it owns. The dropping
        // thread waits up to `DROP_JOIN_BOUND` in case the actor is stuck in
        // quarantine or a native open.
        if let Some(join) = self.join.take() {
            self.stop();
            if crate::thread_stop::join_until(join, Instant::now() + Self::DROP_JOIN_BOUND)
                .is_none()
            {
                let _ = writeln!(
                    std::io::stderr(),
                    "managed audio: output actor still retiring {} ms after its owner went away; \
                     it finishes on its own thread",
                    Self::DROP_JOIN_BOUND.as_millis()
                );
            }
        }
    }
}

/// The desktop pause of the actor. The native output goes on playing for a
/// moment after the request, so a pause is settled only once the renderer has
/// been sent the stopped clock; until then the actor keeps its service tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pause {
    Off,
    Stopping,
    Settled,
}

struct Running {
    initial: SourceKey,
    initial_presented: bool,
    initial_ready: bool,
    /// Since when the presented picture stands for the first sound.
    standing_since: Option<Instant>,
    active: Worker,
    path: Path,
    candidate: Option<Candidate>,
    retired: Vec<Worker>,
    group: crate::audio::GroupClient,
    sink: Option<String>,
    started: bool,
    pause: Pause,
    stopped: bool,
    fault: Option<String>,
    clock_at: Option<Instant>,
    cut_deadline: Option<Instant>,
    retirement_requested: Option<NonZeroU64>,
    cancelling: Option<SourceKey>,
    last_cancelled: Option<SourceKey>,
    /// The active source's end: set once, the actor then only finishes.
    finish: Option<Finish>,
    active_request: NonZeroU64,
    active_clock: Writer,
    stall: Stall,
    clock_domain: super::clock::Domain,
    events: Events,
    sound: SoundHub,
    recovery: Recovery,
    rate: RateControl,
}

/// Where the actor's audio path is. The initial reserve and the handoff never
/// exist together, and a native stream or a degraded episode only with the
/// handoff.
enum Path {
    /// Before the first native open (or a degradation before it): the
    /// initial source fills its reserve.
    Initial(Reserve),
    /// From then on the handoff owns the reserves.
    Started(Box<Started>),
}

struct Started {
    handoff: Handoff,
    /// The current native stream. None while a degraded episode waits for
    /// its reopen, and after a finish without one.
    native: Option<AudioOutput>,
    /// The degraded episode while the audio path restarts.
    episode: Option<Episode>,
}

impl Path {
    /// The active source's reserve, before and after the first open.
    fn active(&self) -> &Reserve {
        match self {
            Self::Initial(reserve) => reserve,
            Self::Started(started) => started.handoff.active(),
        }
    }
    fn active_mut(&mut self) -> &mut Reserve {
        match self {
            Self::Initial(reserve) => reserve,
            Self::Started(started) => started.handoff.active_mut(),
        }
    }
    fn handoff(&self) -> Option<&Handoff> {
        match self {
            Self::Initial(_) => None,
            Self::Started(started) => Some(&started.handoff),
        }
    }
    fn handoff_mut(&mut self) -> Option<&mut Handoff> {
        match self {
            Self::Initial(_) => None,
            Self::Started(started) => Some(&mut started.handoff),
        }
    }
    fn started(&self) -> Result<&Started> {
        match self {
            Self::Initial(_) => anyhow::bail!("audio path not started"),
            Self::Started(started) => Ok(started),
        }
    }
    fn started_mut(&mut self) -> Result<&mut Started> {
        match self {
            Self::Initial(_) => anyhow::bail!("audio path not started"),
            Self::Started(started) => Ok(started),
        }
    }
    fn native(&self) -> Option<&AudioOutput> {
        match self {
            Self::Initial(_) => None,
            Self::Started(started) => started.native.as_ref(),
        }
    }
    fn episode(&self) -> Option<&Episode> {
        match self {
            Self::Initial(_) => None,
            Self::Started(started) => started.episode.as_ref(),
        }
    }
    fn degraded(&self) -> bool {
        self.episode().is_some()
    }
    /// The handoff and episode of a degraded path.
    fn degraded_mut(&mut self) -> Result<(&mut Handoff, &mut Episode)> {
        if let Self::Started(started) = self
            && let Some(episode) = &mut started.episode
        {
            Ok((&mut started.handoff, episode))
        } else {
            anyhow::bail!("audio path not degraded")
        }
    }
}

/// A prepared renderer, with its own producer only for a source replacement.
struct Candidate {
    key: SourceKey,
    clock: Writer,
    replacement: Option<Replacement>,
    /// `CandidateReady` was sent.
    ready: bool,
    /// `ReserveReady` was sent.
    reserve_ready: bool,
}

struct Replacement {
    worker: Worker,
    /// Restarts the candidate's producer once it is active.
    source: Source,
}

/// How the active source ends.
enum Finish {
    /// The native stream drains its tail.
    Draining,
    /// `Ended` is sent; the terminal clock datagram is retried until `deadline`.
    Delivering { deadline: Instant },
}

/// Playback rate of the actor. The handoff owns the stretcher and the
/// output->media map. This keeps the target before the handoff exists and the
/// rate reported to the manager.
struct RateControl {
    /// The latest requested rate.
    target: u16,
    /// Shared with the producer workers (next-track lead, decision `audio/loop-boundary-last-block-swap`).
    hint: RateHint,
    /// The audible rate last reported with `Event::RateApplied`.
    announced: u16,
}

impl RateControl {
    fn new(rate: u16) -> Self {
        Self {
            target: rate,
            hint: RateHint::new(rate),
            announced: wlr_audio::tempo::RATE_ONE,
        }
    }
}

impl Default for RateControl {
    fn default() -> Self {
        Self::new(wlr_audio::tempo::RATE_ONE)
    }
}

/// Re-send interval of the natural-end table while it is not empty.
const ENDED_RESEND: Duration = Duration::from_millis(250);

/// Script sound control of the active and candidate renderers (decision `audio/control-via-renderer-clock-socket`).
#[derive(Default)]
struct SoundHub {
    sent: Vec<(u64, u32)>,
    scratch: Vec<(u64, u32)>,
    sent_at: Option<Instant>,
    sent_request: Option<NonZeroU64>,
    rejected: u64,
    warned: bool,
}

impl SoundHub {
    /// Drain sound updates the renderer sent on `clock` into `reserve`.
    fn receive(&mut self, clock: &Writer, mut reserve: Option<&mut Reserve>) -> Result<()> {
        let mut bytes = [0_u8; MAX_PACKET + 1];
        for _ in 0..32 {
            let count = match clock.socket().recv(&mut bytes) {
                Ok(0) => return Ok(()),
                Ok(count) => count,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            };
            let update = match sound_ipc::parse_update(&bytes[..count], clock.identity()) {
                Ok(Some(update)) => update,
                Ok(None) | Err(_) => {
                    self.rejected += 1;
                    continue;
                }
            };
            let Some(reserve) = reserve.as_deref_mut() else {
                // An uncut continuation renderer must leave the live layers alone.
                continue;
            };
            let played = reserve.layer_state(LayerId(update.layer), &update.state);
            if !played && !self.warned {
                self.warned = true;
                eprintln!(
                    "managed audio: SceneScript sound control of layer {} is not played by this source \
                     (mixed sound path); further commands are ignored silently",
                    update.layer
                );
            }
        }
        Ok(())
    }

    /// Publish the active source's natural ends when they change, and again
    /// periodically: the datagram may be dropped on a full socket.
    fn publish(&mut self, clock: &Writer, reserve: &Reserve, now: Instant) -> Result<()> {
        let Some(mixer) = reserve.mixer() else {
            return Ok(());
        };
        self.scratch.clear();
        self.scratch
            .extend(mixer.last_ends().map(|(id, starts)| (id.0, starts)));
        let request = clock.identity().request;
        let changed = self.scratch != self.sent || self.sent_request != Some(request);
        let due = !self.scratch.is_empty()
            && self
                .sent_at
                .is_none_or(|at| now.saturating_duration_since(at) >= ENDED_RESEND);
        if !(changed && !self.scratch.is_empty()) && !due {
            return Ok(());
        }
        let bytes = sound_ipc::encode_ended(clock.identity(), &self.scratch)?;
        if sound_ipc::send_ended(clock.socket(), &bytes)? {
            std::mem::swap(&mut self.sent, &mut self.scratch);
            self.sent_at = Some(now);
            self.sent_request = Some(request);
        }
        Ok(())
    }
}

impl Running {
    fn cut_now(&self) -> Instant {
        #[cfg(test)]
        if let Some(now) = self.recovery.simulated_now {
            return now;
        }
        Instant::now()
    }

    fn new(start: Start, events: Events) -> Result<Self> {
        ensure!(
            start.clock.identity().request == start.key.request,
            "initial clock endpoint mismatch"
        );
        let rate = RateControl::new(super::rate::validate(start.rate)?);
        let reserve = source_reserve(start.key, start.gain, rate.target, start.layers)?;
        let clock_domain = super::clock::Domain::new()?;
        let recipe = Arc::new(start.recipe);
        Ok(Self {
            initial: start.key,
            initial_presented: false,
            initial_ready: false,
            standing_since: None,
            active: Worker::spawn(start.key, Arc::clone(&recipe), rate.hint.clone())?,
            path: Path::Initial(reserve),
            candidate: None,
            retired: Vec::new(),
            group: start.group,
            sink: start.sink,
            started: false,
            pause: Pause::Off,
            stopped: false,
            fault: None,
            clock_at: None,
            cut_deadline: None,
            retirement_requested: None,
            cancelling: None,
            last_cancelled: None,
            finish: None,
            active_request: start.key.request,
            active_clock: start.clock,
            stall: Stall::default(),
            clock_domain,
            events,
            sound: SoundHub::default(),
            recovery: Recovery {
                muted: start.muted,
                ..Recovery::new(Source::Recipe(recipe), Opener::Native)
            },
            rate,
        })
    }

    /// A new handoff plays at the actor's target rate from its first fragment.
    fn new_handoff(&self, generation: NonZeroU64, reserve: Reserve) -> Handoff {
        let mut handoff = Handoff::new(generation, reserve);
        if self.rate.target != wlr_audio::tempo::RATE_ONE {
            handoff.request_rate(self.rate.target);
        }
        handoff
    }

    /// The first native open or degradation: the initial reserve becomes the
    /// handoff's active reserve. Started is the only path from then on.
    fn start_path(
        &mut self,
        generation: NonZeroU64,
        native: Option<AudioOutput>,
    ) -> Result<&mut Started> {
        let Path::Initial(initial) = &mut self.path else {
            anyhow::bail!("audio path already started");
        };
        // The reserve moves into the handoff; the empty one standing in for
        // it goes with the Initial path on the next line.
        let spare = Reserve::new(self.initial, initial.gain(), BLOCK)?;
        let reserve = std::mem::replace(initial, spare);
        self.path = Path::Started(Box::new(Started {
            handoff: self.new_handoff(generation, reserve),
            native,
            episode: None,
        }));
        self.path.started_mut()
    }

    /// The published audible frame reached the slope it plays at: drop the
    /// map's history and report a changed audible rate once.
    fn heard(&mut self, frame: u64) -> Result<()> {
        let Some(handoff) = self.path.handoff_mut() else {
            return Ok(());
        };
        handoff.hear(frame);
        let rate = handoff.audible_rate();
        if rate != self.rate.announced {
            self.rate.announced = rate;
            self.emit(Event::RateApplied {
                request: self.active_request,
                rate,
            })?;
        }
        Ok(())
    }

    /// Attach the output->media map to an observation of the active source.
    fn mapped(&self, observation: Observation) -> Observation {
        let mapping = self.path.handoff().and_then(|handoff| {
            handoff.mapping(self.active_clock.cut_receipt(), observation.frame)
        });
        Observation {
            mapping,
            ..observation
        }
    }

    /// Script sound control: updates from both renderers, ends to the active one.
    fn service_sound(&mut self, now: Instant) -> Result<()> {
        self.sound
            .receive(&self.active_clock, Some(self.path.active_mut()))?;
        if let Some(candidate) = &self.candidate {
            let reserve = self.path.handoff_mut().and_then(Handoff::candidate_mut);
            self.sound.receive(&candidate.clock, reserve)?;
        }
        self.sound
            .publish(&self.active_clock, self.path.active(), now)
    }

    fn emit(&self, event: Event) -> Result<()> {
        self.events
            .try_send(event)
            .map_err(|_| anyhow::anyhow!("managed audio event receiver stalled/closed"))
    }

    fn acknowledge_cancelled(&mut self, key: SourceKey) -> Result<()> {
        self.emit(Event::CandidateCancelled {
            request: key.request,
            epoch: key.epoch,
        })?;
        self.last_cancelled = Some(key);
        Ok(())
    }

    fn refuse_preparation(&mut self, key: SourceKey, reason: String) -> Result<()> {
        self.emit(Event::CandidateFailed {
            request: key.request,
            reason,
        })?;
        self.acknowledge_cancelled(key)
    }

    fn fail_prepared_continuation(&mut self, reason: &str) -> Result<()> {
        if let Some(candidate) = &self.candidate
            && candidate.replacement.is_none()
            && self
                .path
                .handoff()
                .is_some_and(|handoff| handoff.stage() == Some(CutStage::Preparing))
        {
            let request = candidate.key.request;
            self.emit(Event::CandidateFailed {
                request,
                reason: reason.into(),
            })?;
            self.command(Command::CancelPreparation(request))?;
        }
        Ok(())
    }

    fn prepare_continuation(&mut self, preparation: Preparation) -> Result<()> {
        let Preparation {
            key,
            gain,
            recipe,
            clock,
            ..
        } = preparation;
        // The sound actor moves between renderers with the same playback source
        // (decision `audio/manager-sound-handover`). Match the inputs the producer opens.
        if !self.started
            || self.stopped
            || self.paused()
            || self.path.native().is_none()
            || self.path.degraded()
            || self.path.active().eof()
            || self.recovery.native_error.is_some()
            || self.recovery.retiring.is_some()
            || self.active_clock.cut_receipt().is_none()
            || self.candidate.is_some()
            || self.retirement_requested.is_some()
            || !self.retired.is_empty()
        {
            return self
                .refuse_preparation(key, "no live audio source available to continue".into());
        }
        if !matches!(&self.recovery.source, Source::Recipe(active)
            if active.assets == recipe.assets
                && active.resolved.base_root() == recipe.resolved.base_root()
                && active.resolved.project() == recipe.resolved.project())
        {
            return self
                .refuse_preparation(key, "continuation recipe differs from active source".into());
        }
        if let Err(error) = self
            .path
            .started_mut()?
            .handoff
            .prepare_continuation(key, gain)
        {
            return self.refuse_preparation(key, error.to_string());
        }
        self.candidate = Some(Candidate {
            key,
            clock,
            replacement: None,
            ready: true,
            reserve_ready: false,
        });
        self.emit(Event::CandidateReady(key.request))
    }

    fn command(&mut self, command: Command) -> Result<()> {
        match command {
            Command::Stop => self.stop(),
            Command::InitialPresented(request) => {
                ensure!(
                    request == self.initial.request && !self.initial_presented,
                    "stale initial presentation"
                );
                self.initial_presented = true;
            }
            Command::Prepare(preparation) => {
                let key = preparation.key;
                ensure!(
                    preparation.clock.identity().request == key.request,
                    "candidate clock endpoint mismatch"
                );
                if self.finish.is_some() {
                    return self.refuse_preparation(
                        key,
                        "previous source tail is finishing; retry after clean EOS".into(),
                    );
                }
                if preparation.continuation {
                    return self.prepare_continuation(*preparation);
                }
                let Preparation {
                    gain,
                    recipe,
                    clock,
                    layers,
                    ..
                } = *preparation;
                ensure!(
                    self.candidate.is_none() && self.retired.is_empty(),
                    "audio candidate/retirement already exists"
                );
                let reserve = source_reserve(key, gain, self.rate.target, layers)?;
                let handoff = self
                    .path
                    .handoff_mut()
                    .ok_or_else(|| anyhow::anyhow!("initial audio not active"))?;
                // Validate before creating a source owner. spawn failure rolls back
                // only the still-reversible candidate, preserving live A.
                handoff.prepare(reserve)?;
                let recipe = Arc::new(recipe);
                let spawn = || Worker::spawn(key, Arc::clone(&recipe), self.rate.hint.clone());
                #[cfg(not(test))]
                let worker = spawn();
                #[cfg(test)]
                let worker = self
                    .recovery
                    .replacement_worker
                    .take()
                    .map_or_else(spawn, Ok);
                match worker {
                    Ok(worker) => {
                        self.candidate = Some(Candidate {
                            key,
                            clock,
                            replacement: Some(Replacement {
                                worker,
                                source: Source::Recipe(recipe),
                            }),
                            ready: false,
                            reserve_ready: false,
                        });
                    }
                    Err(error) => {
                        handoff.cancel_preparation(key.request)?;
                        self.refuse_preparation(key, error.to_string())?;
                    }
                }
            }
            Command::CancelPreparation(request) => {
                if self.cancelling.is_some_and(|key| key.request == request)
                    || self
                        .last_cancelled
                        .is_some_and(|key| key.request == request)
                {
                    return Ok(());
                }
                self.path
                    .handoff_mut()
                    .ok_or_else(|| anyhow::anyhow!("audio not active"))?
                    .cancel_preparation(request)?;
                let Candidate {
                    key, replacement, ..
                } = self
                    .candidate
                    .take()
                    .ok_or_else(|| anyhow::anyhow!("candidate owner missing"))?;
                self.retirement_requested = None;
                if let Some(Replacement { mut worker, .. }) = replacement {
                    worker.cancel();
                    self.cancelling = Some(key);
                    self.retired.push(worker);
                } else {
                    self.acknowledge_cancelled(key)?;
                }
            }
            Command::RetireProducer(request) => {
                ensure!(
                    self.path
                        .handoff()
                        .is_some_and(|handoff| handoff.stage() == Some(CutStage::Preparing)
                            && handoff.candidate_request() == Some(request)),
                    "stale producer retirement intent"
                );
                self.retirement_requested = Some(request);
            }
            Command::VisualWithdrawn(request) => {
                self.path
                    .handoff_mut()
                    .ok_or_else(|| anyhow::anyhow!("audio not active"))?
                    .visual_withdrawn(request)?;
            }
            Command::VisualWindow { request, deadline } => {
                ensure!(
                    self.path.handoff().is_some_and(|handoff| handoff.stage()
                        == Some(CutStage::AwaitingFreshSubmit)
                        && handoff.candidate_request() == Some(request)),
                    "stale visual cut window"
                );
                let now = self.cut_now();
                ensure!(
                    deadline > now && deadline <= now + Duration::from_millis(100),
                    "invalid visual cut deadline"
                );
                self.cut_deadline = Some(deadline);
            }
            Command::FreshSubmit(request) => {
                self.path
                    .handoff_mut()
                    .ok_or_else(|| anyhow::anyhow!("audio not active"))?
                    .fresh_submit(request)?;
            }
            Command::Pause(paused) => {
                ensure!(
                    self.finish.is_none(),
                    "policy pause cannot resume a sealed native stream"
                );
                if let Some(playback) = self.path.native()
                    && let Err(error) = playback.set_policy_paused(paused)
                {
                    // Judged by the next tick like any native failure: the
                    // audio path degrades, the picture never stops (387).
                    self.recovery
                        .native_error
                        .get_or_insert_with(|| error.to_string());
                }
                self.pause = match (paused, self.pause) {
                    (false, _) => Pause::Off,
                    (true, Pause::Off) => Pause::Stopping,
                    (true, pause) => pause,
                };
                if let Some(handoff) = self.path.handoff_mut() {
                    handoff.pause(paused);
                }
            }
            Command::SetMuted(muted) => {
                self.recovery.muted = muted;
                if let Some(playback) = self.path.native() {
                    playback.set_muted(muted);
                }
            }
            Command::SetGain(gain) => match &mut self.path {
                Path::Started(started) => started.handoff.set_gain(gain),
                Path::Initial(reserve) => reserve.set_gain(gain),
            },
            Command::SetRate(rate) => {
                let rate = super::rate::validate(rate)?;
                self.rate.target = rate;
                self.rate.hint.set(rate);
                match &mut self.path {
                    Path::Started(started) => started.handoff.request_rate(rate),
                    Path::Initial(reserve) => reserve.set_cap(reserve_cap_frames(rate)),
                }
            }
        }
        Ok(())
    }

    fn stop(&mut self) {
        self.stopped = true;
        match &mut self.path {
            Path::Started(started) => started.handoff.invalidate(),
            Path::Initial(reserve) => reserve.revoke(),
        }
        self.active.cancel();
        if let Some(replacement) = self
            .candidate
            .as_mut()
            .and_then(|candidate| candidate.replacement.as_mut())
        {
            replacement.worker.cancel();
        }

        for worker in &mut self.retired {
            worker.cancel();
        }
    }

    fn fail(&mut self, error: anyhow::Error) {
        if self.fault.is_none() {
            let message = format!("{error:#}");
            let _ = self.emit(Event::Fault(message.clone()));
            self.fault = Some(message);
        }
        self.stop();
    }

    fn paused(&self) -> bool {
        self.pause != Pause::Off
    }

    fn next_wait(&self, now: Instant) -> Duration {
        // Startup, finish, handoff and retirement still need their regular
        // service tick, and so does a pause until the renderer knows that the
        // sound stopped. A pending native error is also judged on that tick.
        if self.pause != Pause::Settled
            || self.stopped
            || matches!(self.path, Path::Initial(_))
            || self.finish.is_some()
            || self.candidate.is_some()
            || !self.retired.is_empty()
            || self.cancelling.is_some()
            || self.cut_deadline.is_some()
            || self.retirement_requested.is_some()
            || self.recovery.retiring.is_some()
            || self.recovery.native_error.is_some()
        {
            return TICK;
        }

        let clock_deadline = self.clock_at.map_or(now, |at| at + PAUSED_CLOCK_PERIOD);
        // Keep a minimum wait when a clock publication is due but has not
        // been sent. A due backoff, on the other hand, advances on the tick.
        let clock_wait = clock_deadline.saturating_duration_since(now).max(TICK);
        if let Some(Episode {
            phase: Phase::Backoff { until },
            ..
        }) = self.path.episode()
        {
            return clock_wait.min(until.saturating_duration_since(now));
        }
        clock_wait
    }

    fn tick(&mut self, now: Instant) -> Result<()> {
        if self.stopped {
            return Ok(());
        }
        if self.finish.is_some() {
            return self.tick_finish(now);
        }
        ensure!(
            !self.cut_deadline.is_some_and(|deadline| now >= deadline),
            "native cut window elapsed"
        );
        match &mut self.path {
            Path::Initial(reserve) => match fill(&mut self.active, reserve)? {
                Fill::Serviced if !reserve.ended_at_origin() => {}
                // Without sound, or with none left where the picture stands.
                Fill::Serviced | Fill::NoSources => return self.end_without_sources(),
                // Before the native path exists there is nothing to restart:
                // the source itself cannot be prepared.
                Fill::Fault(error) => anyhow::bail!("CPU audio producer: {error}"),
            },
            Path::Started(started) => match fill(&mut self.active, started.handoff.active_mut())? {
                Fill::Serviced => {}
                // The answer came after `START_LIMIT`: the picture runs on
                // the wall clock already, and there was nothing to wait for.
                Fill::NoSources if started.handoff.never_played() => {
                    return self.end_without_sources();
                }
                Fill::NoSources => anyhow::bail!("active CPU recipe disappeared"),
                Fill::Fault(error) => {
                    let detail = format!("CPU audio producer: {error}");
                    return if started.episode.is_some() {
                        self.attempt_failed(now, DegradeReason::DecoderFailed, detail)?;
                        self.publish_detached(now)
                    } else {
                        self.degrade(now, DegradeReason::DecoderFailed, detail)
                    };
                }
            },
        }
        if self.path.active().eof() {
            self.fail_prepared_continuation("previous source is finishing")?;
        }
        if let Some(candidate) = &mut self.candidate
            && let Some(replacement) = &mut candidate.replacement
        {
            let handoff = self
                .path
                .handoff_mut()
                .ok_or_else(|| anyhow::anyhow!("candidate reserve missing"))?;
            let preparing = handoff.stage() == Some(CutStage::Preparing);
            let reserve = handoff
                .candidate_mut()
                .ok_or_else(|| anyhow::anyhow!("candidate reserve missing"))?;
            let result = match fill(&mut replacement.worker, reserve) {
                Ok(Fill::Serviced) if !reserve.ended_at_origin() => Ok(()),
                Ok(Fill::Serviced | Fill::NoSources) if preparing => {
                    let request = candidate.key.request;
                    self.command(Command::CancelPreparation(request))?;
                    self.emit(Event::NoSources(request))?;
                    return Ok(());
                }
                Ok(Fill::Serviced | Fill::NoSources) => {
                    Err(anyhow::anyhow!("replacement has no autoplay audio"))
                }
                Ok(Fill::Fault(error)) => Err(anyhow::anyhow!("CPU audio producer: {error}")),
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                let request = candidate.key.request;
                if preparing {
                    self.command(Command::CancelPreparation(request))?;
                    self.emit(Event::CandidateFailed {
                        request,
                        reason: error.to_string(),
                    })?;
                    return Ok(());
                }
                return Err(error);
            }
            if !candidate.ready && reserve.prefix_ready() {
                candidate.ready = true;
                let request = candidate.key.request;
                self.emit(Event::CandidateReady(request))?;
            }
        }
        self.service_sound(now)?;
        if !self.initial_ready
            && let Path::Initial(reserve) = &self.path
            && reserve.prefix_ready()
        {
            self.initial_ready = true;
            self.emit(Event::InitialReady(self.initial.request))?;
        }
        let ready_to_retire = self.candidate.as_ref().is_some_and(|candidate| {
            candidate.ready
                && (candidate.replacement.is_none()
                    || self.path.handoff().is_some_and(Handoff::reserve_ready))
        });
        if let Some(candidate) = &mut self.candidate
            && ready_to_retire
            && !candidate.reserve_ready
        {
            candidate.reserve_ready = true;
            let request = candidate.key.request;
            self.emit(Event::ReserveReady(request))?;
        }
        // A destructive replacement needs a running native output: while the
        // audio path restarts, the candidate waits prepared (decision `audio/stall-degradation-wallclock`).
        if let Some(request) = self.retirement_requested
            && !self.paused()
            && !self.path.degraded()
            && ready_to_retire
            && self.probe_candidate_clock()?
            && let Some(handoff) = self.path.handoff_mut()
        {
            handoff.begin_producer_retirement(request)?;
            self.retirement_requested = None;
            if self
                .candidate
                .as_ref()
                .is_some_and(|candidate| candidate.replacement.is_none())
            {
                let epoch = handoff.active_epoch();
                self.emit(Event::ProducerJoined { request, epoch })?;
            } else {
                self.active.cancel();
            }
        }
        if self.initial_presented && self.recovery.token.is_none() {
            self.recovery.token = self.group.poll(now)?.map(str::to_owned);
        }
        if self.start_overdue(now) {
            return self.degrade(
                now,
                DegradeReason::Starved,
                format!("no sound {} s after its picture", START_LIMIT.as_secs()),
            );
        }
        if let Path::Initial(_) = self.path
            && self.initial_ready
            && self.initial_presented
            && let Some(group) = self.recovery.token.clone()
        {
            match self.recovery.open(self.sink.clone(), &group) {
                Ok(playback) => {
                    let generation = NonZeroU64::new(playback.snapshot().generation)
                        .ok_or_else(|| anyhow::anyhow!("native output generation is zero"))?;
                    if let Err(error) = playback.set_policy_paused(self.paused()) {
                        self.recovery.native_error = Some(error.to_string());
                    }
                    self.start_path(generation, Some(playback))?;
                }
                Err(error) => {
                    return self.degrade(
                        now,
                        DegradeReason::BackendUnavailable,
                        format!("opening the native output: {error}"),
                    );
                }
            }
        }
        if let Some(handoff) = self.path.handoff_mut()
            && handoff.stage() == Some(CutStage::RetiringProducer)
            && let Some(candidate) = &self.candidate
            && let Some(joined) = self.active.poll_join()?
        {
            ensure!(
                joined.operational_fault.is_none(),
                "old producer ended with an operational fault"
            );
            let request = candidate.key.request;
            handoff.producer_joined_clean(request, joined.key.epoch)?;
            let epoch = handoff.active_epoch();
            self.emit(Event::ProducerJoined { request, epoch })?;
        }
        if self.path.degraded() {
            return self.tick_degraded(now);
        }
        if self.path.native().is_none() {
            return Ok(());
        }
        let (snapshot, ended, stage, accepted_cut, stopped) = match self.service_native(now)? {
            Native::Failed(reason, detail) => return self.degrade(now, reason, detail),
            Native::Serviced {
                snapshot,
                ended,
                stage,
                cut,
                stopped,
            } => (snapshot, ended, stage, cut, stopped),
        };
        if let Some(receipt) = accepted_cut {
            self.install_cut(receipt)?;
        }
        self.publish_clock(&snapshot, stopped, now)?;
        if !self.paused() && ended {
            if let Some(candidate) = &self.candidate {
                let request = candidate.key.request;
                ensure!(
                    stage == Some(CutStage::Preparing),
                    "real reserve ended during destructive handoff"
                );
                self.command(Command::CancelPreparation(request))?;
                self.emit(Event::CandidateFailed {
                    request,
                    reason: "previous finite source ended before replacement reserve was ready"
                        .into(),
                })?;
            } else {
                let Started {
                    handoff,
                    native: Some(playback),
                    ..
                } = self.path.started_mut()?
                else {
                    anyhow::bail!("serviced audio path without a native output");
                };
                playback.begin_finish()?;
                handoff.active_mut().revoke();
                let frame = handoff.next_output_frame();
                let generation = handoff.output_generation().get();
                self.finish = Some(Finish::Draining);

                self.active.cancel();
                self.active_clock.draining(Boundary { generation, frame })?;
                let _ = self.active_clock.send(None)?;
                self.emit(Event::Draining {
                    request: self.active_request,
                    generation,
                    output_frame: frame,
                })?;
            }
        }
        Ok(())
    }

    /// The source has no sound to play: the actor ends, which is no failure.
    /// A replacement prepared next to it goes with the actor.
    fn end_without_sources(&mut self) -> Result<()> {
        if let Some(candidate) = &self.candidate {
            let request = candidate.key.request;
            self.command(Command::CancelPreparation(request))?;
            self.emit(Event::CandidateFailed {
                request,
                reason: "the running source has no sound to replace".into(),
            })?;
        }
        self.emit(Event::NoSources(self.active_request))?;
        self.stop();
        Ok(())
    }

    /// The presented picture stands on its frame until the first native clock
    /// observation. Past [`START_LIMIT`] of that — a hung or slow decoder, or
    /// an audio server that does not answer — it goes on without the sound,
    /// which joins it like after any long stall. A paused output and one whose
    /// group lease someone else holds wait for no sound of this actor.
    fn start_overdue(&mut self, now: Instant) -> bool {
        let standing = self.initial_presented
            && !self.paused()
            && self.recovery.token.is_some()
            && !self.path.degraded()
            && self.active_request == self.initial.request
            && self.active_clock.observation().is_none();
        if !standing {
            self.standing_since = None;
            return false;
        }
        let since = *self.standing_since.get_or_insert(now);
        now.saturating_duration_since(since) >= START_LIMIT
    }

    /// Feed and observe the current native stream. Every failure of the audio
    /// path itself comes back as `Native::Failed`, not as an error: the caller
    /// degrades or counts a failed restart attempt (decision `audio/stall-degradation-wallclock`).
    fn service_native(&mut self, now: Instant) -> Result<Native> {
        let paused = self.paused();
        let Started {
            handoff,
            native: Some(playback),
            ..
        } = self.path.started_mut()?
        else {
            anyhow::bail!("no native output to service");
        };
        if let Some(error) = self.recovery.native_error.take() {
            return Ok(Native::Failed(
                DegradeReason::BackendUnavailable,
                format!("native output: {error}"),
            ));
        }
        let mut snapshot = playback.snapshot();
        let stopped = !matches!(
            snapshot.state,
            PlaybackState::Playing | PlaybackState::Underrun
        );
        if paused && !stopped {
            snapshot.state = PlaybackState::Ready;
        }
        if let Some(held) = self.stall.observe(&snapshot, now)
            && held >= DEGRADE_AFTER
        {
            return Ok(Native::Failed(
                DegradeReason::Starved,
                format!(
                    "native audio absent for {} ms after an underrun: {snapshot:?}",
                    held.as_millis()
                ),
            ));
        }
        if snapshot.error.is_some()
            || snapshot.recovery_reason.is_some()
            || matches!(
                snapshot.state,
                PlaybackState::Failed | PlaybackState::Stopped
            )
        {
            return Ok(Native::Failed(
                invalidation_reason(&snapshot),
                format!("managed native generation invalidated: {snapshot:?}"),
            ));
        }
        let base = handoff.native_base();
        let replacement_cut = handoff.stage() == Some(CutStage::Eligible)
            && self
                .candidate
                .as_ref()
                .is_some_and(|candidate| candidate.replacement.is_some());

        let mut accepted_cut = None;
        let mut native_error = None;
        for _ in 0..12 {
            // A ready replacement gets one cut fragment even if the audible
            // cursor grants no lead. The native queue still bounds admission,
            // and an accepted cut ends this loop before normal filling resumes.
            if !replacement_cut
                && !lead_available_from(&snapshot, handoff.next_output_frame(), base, now)?
            {
                break;
            }
            let pumped = handoff.pump(|samples, pts| {
                playback.submit(samples, pts).map_err(|error| {
                    let message = error.to_string();
                    native_error = Some(message.clone());
                    anyhow::anyhow!(message)
                })
            });
            if let Some(error) = native_error.take() {
                return Ok(Native::Failed(
                    DegradeReason::BackendUnavailable,
                    format!("native submit: {error}"),
                ));
            }
            match pumped? {
                Pump::Full | Pump::Empty | Pump::Paused => break,
                Pump::Accepted { frames } => {
                    if handoff.next_output_frame() == frames as u64
                        && self.active_clock.cut_receipt().is_none()
                    {
                        let receipt =
                            CutReceipt::initial(self.initial, handoff.output_generation());
                        self.active_clock.cut(receipt)?;
                        let _ = self.active_clock.send(None)?;
                        self.events
                            .try_send(Event::Cut(receipt))
                            .map_err(|_| anyhow::anyhow!("initial cut receiver stalled"))?;
                    }
                }
                Pump::Cut(receipt) => {
                    accepted_cut = Some(receipt);
                    break;
                }
            }
        }
        let written = handoff.next_output_frame() - base;
        let ended = handoff.ended();
        if !self.started
            && !paused
            // Start by fill: once no further piece fits the lead. At 1x the
            // pieces are whole blocks and this is `written >= START_FRAMES`;
            // stretched pieces (hops of 512) can stop just short of it.
            && (written + BLOCK as u64 > START_FRAMES || (handoff.active().eof() && written != 0))
        {
            playback.start();
            self.started = true;
        }
        Ok(Native::Serviced {
            snapshot,
            ended,
            stage: handoff.stage(),
            cut: accepted_cut,
            stopped,
        })
    }

    /// Past the short hold (decision `audio/stall-degradation-wallclock`): the picture detaches onto
    /// wall-clock time, the native stream is released and the audio path
    /// restarts. Only outside a destructive replacement: its receipts need
    /// the running stream, so there the failure stays a `Fault`.
    fn degrade(&mut self, now: Instant, reason: DegradeReason, detail: String) -> Result<()> {
        ensure!(
            self.path
                .handoff()
                .is_none_or(|handoff| matches!(handoff.stage(), None | Some(CutStage::Preparing))),
            "{detail} (the audio path cannot restart during a destructive source replacement)"
        );
        self.fail_prepared_continuation(&detail)?;
        let entries = &mut self.recovery.entries;
        entries.push_back(now);
        while entries
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) > FLAP_WINDOW)
        {
            entries.pop_front();
        }
        ensure!(
            entries.len() <= FLAP_LIMIT,
            "managed audio flapping: {} degraded episodes within {} s; last ({reason:?}): {detail}",
            entries.len(),
            FLAP_WINDOW.as_secs()
        );
        eprintln!(
            "managed audio warning: {detail}; audio degraded ({reason:?}): the picture continues \
             on wall-clock time while the audio path restarts"
        );
        if let Path::Initial(_) = self.path {
            self.start_path(DETACHED_GENERATION, None)?;
        }
        self.ensure_cut()?;
        let frame = self.held_frame(now)?;
        self.release_native()?;
        self.path.started_mut()?.episode = Some(Episode {
            reason,
            since: now,
            attempt: 0,
            wall: Wall {
                frame,
                at: now,
                running: !self.paused(),
            },
            phase: Phase::Backoff { until: now },
            failures: VecDeque::new(),
        });
        self.begin_attempt(now)
    }

    /// The current native stream (if any) goes to release; nothing new opens
    /// in the group before that release is confirmed.
    fn release_native(&mut self) -> Result<()> {
        if let Path::Started(started) = &mut self.path
            && let Some(playback) = started.native.take()
        {
            ensure!(
                self.recovery.retiring.is_none(),
                "two native outputs retiring at once"
            );
            self.recovery.retiring = Some(playback);
        }
        self.recovery.native_error = None;
        self.started = false;
        self.stall.reset();
        Ok(())
    }

    /// A renderer degraded before its first native write still needs its
    /// media cut: logical frame 0 is the source's first media frame, as on a
    /// normal start.
    fn ensure_cut(&mut self) -> Result<()> {
        if self.active_clock.cut_receipt().is_some() {
            return Ok(());
        }
        let handoff = &self.path.started()?.handoff;
        let receipt = CutReceipt::initial(self.initial, handoff.output_generation());
        self.active_clock.cut(receipt)?;
        let _ = self.active_clock.send(None)?;
        self.emit(Event::Cut(receipt))
    }

    /// The logical frame the renderer may already show: the last published
    /// observation, extrapolated as the renderer does, never past accepted PCM.
    fn held_frame(&self, now: Instant) -> Result<u64> {
        let mut frame = self
            .active_clock
            .cut_receipt()
            .map_or(0, |cut| cut.output_frame);
        if let Some(observation) = self.active_clock.observation() {
            let mut held = observation.frame;
            if observation.running {
                let age = self.clock_domain.at(now)?.saturating_sub(observation.at);
                held = held
                    .saturating_add(saturating_frames(Duration::from_nanos(age)))
                    .min(observation.accepted.max(observation.frame));
            }
            frame = frame.max(held);
        }
        Ok(frame)
    }

    /// Logical frame the restarted audio starts from: the wall clock, never
    /// before PCM already written to an earlier stream.
    fn clock_target(&self, now: Instant) -> Result<u64> {
        let Some((handoff, episode)) = self.path.handoff().zip(self.path.episode()) else {
            anyhow::bail!("audio path not degraded");
        };
        Ok(episode.wall.position(now).max(handoff.next_output_frame()))
    }

    fn active_cut(&self) -> Result<CutReceipt> {
        self.active_clock
            .cut_receipt()
            .ok_or_else(|| anyhow::anyhow!("degraded renderer without a media cut"))
    }

    /// Media frame at logical output frame `logical`, through the map.
    fn media_frame(&self, logical: u64) -> Result<u64> {
        let cut = self.active_cut()?;
        ensure!(
            logical >= cut.output_frame,
            "restart position before the media cut"
        );
        Ok(self.path.started()?.handoff.media_at(logical))
    }

    /// First logical output frame that reaches media frame `media`.
    fn logical_frame(&self, media: u64) -> Result<u64> {
        let cut = self.active_cut()?;
        ensure!(
            media >= cut.media_origin_frame,
            "restarted media frame outside the cut"
        );
        self.path.started()?.handoff.output_at(media)
    }

    /// Start one restart attempt: report it, then restart the active
    /// source's producer from the clock's media position. The native stream
    /// reopens once that PCM is there (`reopen`).
    fn begin_attempt(&mut self, now: Instant) -> Result<()> {
        let media = self.media_frame(self.clock_target(now)?)?;
        let (handoff, episode) = self.path.degraded_mut()?;
        episode.attempt = episode.attempt.saturating_add(1);
        episode.phase = Phase::Attempt { started: now };
        let (reason, attempt, since) = (episode.reason, episode.attempt, episode.since);
        // Revoke before cancelling: a queued old block is never admitted.
        handoff.active_mut().revoke();
        self.emit(Event::AudioHealth {
            request: self.active_request,
            health: AudioHealth::Degraded {
                reason,
                since_ms: millis(now.saturating_duration_since(since)),
                attempt,
            },
        })?;
        let key = SourceKey {
            media_origin_frame: media,
            ..self.active.key()
        };
        let worker = match self.recovery.source.spawn(key, &self.rate.hint) {
            Ok(worker) => worker,
            Err(error) => {
                return self.attempt_failed(
                    now,
                    DegradeReason::DecoderFailed,
                    format!("restarting the producer: {error:#}"),
                );
            }
        };
        let mut old = std::mem::replace(&mut self.active, worker);
        old.cancel();
        self.retired.push(old);
        let handoff = &mut self.path.started_mut()?.handoff;
        let mut reserve = Reserve::new(
            key,
            handoff.active().gain(),
            reserve_cap_frames(self.rate.target),
        )?;
        // Layers survive the restart (layers mode, decision `audio/mixing-in-output-actor`).
        if let Some(layers) = handoff.active().carried_layers() {
            reserve.resume_layers(layers);
        }
        handoff.replace_active(reserve)
    }

    /// One restart attempt failed. `ATTEMPT_LIMIT` consecutive failures within
    /// `ATTEMPT_WINDOW` end the actor's own recovery with a fault.
    fn attempt_failed(
        &mut self,
        now: Instant,
        reason: DegradeReason,
        detail: String,
    ) -> Result<()> {
        let (_, episode) = self.path.degraded_mut()?;
        episode.failures.push_back(now);
        while episode
            .failures
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) > ATTEMPT_WINDOW)
        {
            episode.failures.pop_front();
        }
        ensure!(
            episode.failures.len() < ATTEMPT_LIMIT,
            "managed audio restart attempts exhausted: {} consecutive failures within {} s; \
             last ({reason:?}): {detail}",
            episode.failures.len(),
            ATTEMPT_WINDOW.as_secs()
        );
        episode.reason = reason;
        // The shared reopen schedule (decision `audio/one-reopen-policy`); the
        // episode's first attempt starts at once, on entry.
        let backoff = wlr_audio::reopen::delay(episode.attempt);
        episode.phase = Phase::Backoff {
            until: now + backoff,
        };
        eprintln!(
            "managed audio warning: restart attempt {} failed ({reason:?}): {detail}; \
             next attempt in {} ms",
            episode.attempt,
            backoff.as_millis()
        );
        self.release_native()
    }

    /// One tick while degraded: the wall clock publishes, the old stream is
    /// released, the attempt reopens the native stream at the clock position
    /// and recovers once the server confirms running audio.
    fn tick_degraded(&mut self, now: Instant) -> Result<()> {
        let paused = self.paused();
        let (handoff, episode) = self.path.degraded_mut()?;
        if episode.wall.running == paused {
            episode.wall.set_running(now, !paused);
        }
        if paused && let Phase::Attempt { started } = &mut episode.phase {
            // A policy-paused group plays nothing: its attempt does not age.
            *started = now;
        }
        let phase = episode.phase;
        // No stream writes: a rate change starts one native lead ahead of
        // the wall clock, as it would ahead of the audible frame.
        let switch = episode.wall.position(now).saturating_add(START_FRAMES);
        handoff.apply_rate_detached(switch);
        if let Some(old) = &mut self.recovery.retiring
            && old.poll_retire()?.is_some()
        {
            self.recovery.retiring = None;
        }
        match phase {
            Phase::Backoff { until } => {
                if now >= until {
                    self.begin_attempt(now)?;
                }
            }
            Phase::Attempt { started } => {
                if now.saturating_duration_since(started) >= ATTEMPT_BOUND {
                    let reason = if self.path.native().is_some() {
                        DegradeReason::BackendUnavailable
                    } else {
                        DegradeReason::Starved
                    };
                    self.attempt_failed(
                        now,
                        reason,
                        format!(
                            "no running audio {} s into the attempt",
                            ATTEMPT_BOUND.as_secs()
                        ),
                    )?;
                } else if self.path.native().is_none()
                    && self.recovery.retiring.is_none()
                    && !paused
                {
                    self.reopen(now)?;
                    if self.finish.is_some() {
                        return Ok(());
                    }
                }
            }
        }
        let attempting = self
            .path
            .episode()
            .is_some_and(|episode| matches!(episode.phase, Phase::Attempt { .. }));
        if attempting && self.path.native().is_some() {
            match self.service_native(now)? {
                Native::Failed(reason, detail) => self.attempt_failed(now, reason, detail)?,
                Native::Serviced {
                    snapshot, stopped, ..
                } => {
                    if self.resumed(&snapshot, now)? {
                        self.recover(now)?;
                        return self.publish_clock(&snapshot, stopped, now);
                    }
                }
            }
        }
        self.publish_detached(now)
    }

    /// Open the restarted native stream once the restarted producer holds
    /// one whole lead of PCM at the clock position. PCM behind the clock is
    /// dropped, so the first written block holds the clock's media frame.
    fn reopen(&mut self, now: Instant) -> Result<()> {
        let written = self.path.started()?.handoff.next_output_frame();
        let floor = self.media_frame(written)?;
        let target = self.media_frame(self.clock_target(now)?)?;
        let reserve = self.path.started_mut()?.handoff.active_mut();
        let Some(first) = reserve.skip_to(target, floor) else {
            if reserve.ended() {
                return self.finish_detached(now);
            }
            return Ok(());
        };
        if (reserve.frames() as u64) < START_FRAMES && !reserve.eof() {
            return Ok(());
        }
        let Some(token) = self.recovery.token.clone() else {
            return Ok(());
        };
        let start = self.logical_frame(first)?;
        let playback = match self.recovery.open(self.sink.clone(), &token) {
            Ok(playback) => playback,
            Err(error) => {
                return self.attempt_failed(
                    now,
                    DegradeReason::BackendUnavailable,
                    format!("reopening the native output: {error}"),
                );
            }
        };
        if let Err(error) = playback.set_policy_paused(self.paused()) {
            self.recovery.native_error = Some(error.to_string());
        }
        let started = self.path.started_mut()?;
        started.handoff.active_mut().seek_layers(first);
        started
            .handoff
            .rebase(start, playback.snapshot().generation)?;
        started.native = Some(playback);
        self.started = false;

        self.stall.reset();
        Ok(())
    }

    /// The restarted stream plays: started, and the server's own timing shows
    /// audio past the frame it was opened at.
    fn resumed(&self, snapshot: &PlaybackSnapshot, now: Instant) -> Result<bool> {
        let base = self.path.started()?.handoff.native_base();
        Ok(self.started
            && snapshot.state == PlaybackState::Playing
            && observed_frame(snapshot, now)?.is_some_and(|frame| frame > base))
    }

    fn recover(&mut self, now: Instant) -> Result<()> {
        let episode = self
            .path
            .started_mut()?
            .episode
            .take()
            .ok_or_else(|| anyhow::anyhow!("audio path not degraded"))?;
        let degraded = now.saturating_duration_since(episode.since);
        eprintln!(
            "managed audio: audio recovered after {} ms and {} restart attempt(s), \
             resynchronised at the media clock",
            degraded.as_millis(),
            episode.attempt
        );
        // The native clock publishes at once: the renderer leaves the wall clock.
        self.clock_at = None;
        self.emit(Event::AudioHealth {
            request: self.active_request,
            health: AudioHealth::Recovered {
                degraded_ms: millis(degraded),
                attempts: episode.attempt,
            },
        })
    }

    /// The wall clock, published like a native observation (same period,
    /// same endpoint) with the `detached` flag.
    fn publish_detached(&mut self, now: Instant) -> Result<()> {
        let Some((handoff, Episode { wall, .. })) = self.path.handoff().zip(self.path.episode())
        else {
            anyhow::bail!("audio path not degraded");
        };
        let running = wall.running;
        if !self.publication_due(now, Some(running)) {
            return Ok(());
        }
        let generation = handoff.output_generation().get();
        let mut frame = wall.position(now);
        let mut at = self.clock_domain.at(now)?;
        let mut accepted = frame;
        if let Some(old) = self.active_clock.observation() {
            // Native evidence may be newer than this tick (decision `manager/evidence-newer-than-tick-race`).
            frame = frame.max(old.frame);
            at = at.max(old.at);
            accepted = frame.max(old.accepted);
        }
        let observation = self.mapped(Observation {
            generation,
            frame,
            accepted,
            at,
            running,
            detached: true,
            mapping: None,
        });
        self.clock_at = Some(now);
        let sent = self.active_clock.send(Some(observation))?;
        self.settle_pause(sent, !running);
        self.heard(frame)?;
        self.probe_candidate_clock()?;
        Ok(())
    }

    /// The restarted finite source has nothing left at the clock position:
    /// it ended while degraded. Seal the end at the clock without a native
    /// drain; the renderer freewheels from there as after a normal EOS.
    fn finish_detached(&mut self, now: Instant) -> Result<()> {
        let frame = self.clock_target(now)?;
        let at = self.clock_domain.at(now)?;
        let started = self.path.started_mut()?;
        started.handoff.active_mut().revoke();
        let generation = started.handoff.output_generation().get();
        let boundary = Boundary { generation, frame };
        started.episode = None;
        self.active.cancel();
        self.active_clock.draining(boundary)?;
        self.active_clock.end(End { boundary, at })?;
        self.emit(Event::Draining {
            request: self.active_request,
            generation,
            output_frame: frame,
        })?;
        self.emit(Event::Ended {
            request: self.active_request,
            generation,
            output_frame: frame,
            monotonic_ns: at,
        })?;
        self.deliver_terminal_from_now()
    }

    fn tick_finish(&mut self, now: Instant) -> Result<()> {
        // Observe CPU cleanup while the native tail drains; a delayed first join
        // must not bypass its original independent retirement deadline.
        if let Some(joined) = self.active.poll_join()? {
            ensure!(
                joined.operational_fault.is_none(),
                "finite producer ended with a fault"
            );
        }
        if let Some(Finish::Delivering { deadline }) = self.finish {
            return self.deliver_terminal(deadline, Instant::now());
        }
        let Started {
            handoff,
            native: Some(playback),
            ..
        } = self.path.started_mut()?
        else {
            anyhow::bail!("native tail drains without a native output");
        };
        if let Some(report) = playback.poll_finish()? {
            // A restarted stream (decision `audio/stall-degradation-wallclock`) starts at logical frame
            // `native_base`; the renderer's boundary is logical.
            let base = handoff.native_base();
            ensure!(
                !report.empty
                    && report.drained
                    && report.base_pts == Some(frame_time(base))
                    && report.generation == handoff.native_generation()
                    && report.final_frame.checked_add(base) == Some(handoff.next_output_frame())
                    && !playback.retirement_pending(),
                "native EOS final boundary/join mismatch"
            );
            let boundary = Boundary {
                generation: handoff.output_generation().get(),
                frame: handoff.next_output_frame(),
            };
            let at = super::clock::monotonic_ns()?;
            self.active_clock.end(End { boundary, at })?;
            self.emit(Event::Ended {
                request: self.active_request,
                generation: boundary.generation,
                output_frame: boundary.frame,
                monotonic_ns: at,
            })?;
            return self.deliver_terminal_from_now();
        }
        let snapshot = playback.snapshot();
        if clock_due(self.clock_at, now) {
            let clock = native_observation(
                &snapshot,
                handoff.next_output_frame(),
                now,
                &self.clock_domain,
            )?
            .map(|clock| logical(clock, handoff));
            if clock_sendable(self.clock_at, now, clock.is_some()) {
                self.clock_at = Some(now);
                let clock = clock.map(|clock| self.mapped(clock));
                let _ = self.active_clock.send(clock)?;
                if let Some(clock) = clock {
                    self.heard(clock.frame)?;
                }
            }
        }
        Ok(())
    }

    /// `Ended` is sent: deliver the terminal clock datagram directly for up
    /// to `TERMINAL_DELIVERY_BOUND`.
    fn deliver_terminal_from_now(&mut self) -> Result<()> {
        let deadline = Instant::now() + TERMINAL_DELIVERY_BOUND;
        self.finish = Some(Finish::Delivering { deadline });
        self.deliver_terminal(deadline, Instant::now())
    }

    /// Sparse Ended is the ordered controller fallback. Keep the direct terminal
    /// publication alive across WouldBlock rather than exiting after one attempt.
    fn deliver_terminal(&mut self, deadline: Instant, now: Instant) -> Result<()> {
        ensure!(
            now < deadline,
            "direct terminal clock delivery timed out; controller EOS fallback retained"
        );
        if self.active_clock.send(None)? {
            self.stop();
        }
        Ok(())
    }

    fn install_cut(&mut self, receipt: CutReceipt) -> Result<()> {
        ensure!(
            !self
                .cut_deadline
                .is_some_and(|deadline| self.cut_now() >= deadline),
            "accepted native cut exceeded window"
        );
        self.cut_deadline = None;
        let Candidate {
            clock, replacement, ..
        } = self
            .candidate
            .take()
            .ok_or_else(|| anyhow::anyhow!("accepted cut without a candidate"))?;
        self.active_request = receipt.request;
        if let Some(Replacement { worker, source }) = replacement {
            self.recovery.source = source;
            let old = std::mem::replace(&mut self.active, worker);
            self.retired.push(old);
        } else {
            // Publish the retained timeline to the new endpoint on this tick.
            self.clock_at = None;
        }
        self.active_clock = clock;
        // Every producer is anchored in actor fields before any fallible IPC.
        // A closed B endpoint now takes the ordinary retained fail/retire path.
        self.active_clock.cut(receipt)?;
        let _ = self.active_clock.send_handoff()?;
        self.emit(Event::Cut(receipt))
    }

    fn probe_candidate_clock(&mut self) -> Result<bool> {
        let Some(candidate) = &mut self.candidate else {
            return Ok(false);
        };
        match candidate.clock.send_handoff() {
            Ok(sent) => Ok(sent),
            Err(error)
                if self
                    .path
                    .handoff()
                    .is_some_and(|handoff| handoff.stage() == Some(CutStage::Preparing)) =>
            {
                let request = candidate.clock.identity().request;
                self.emit(Event::CandidateFailed {
                    request,
                    reason: format!("candidate clock endpoint failed: {error:#}"),
                })?;
                self.command(Command::CancelPreparation(request))?;
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    /// A start or stop of the sound is published at once: until the renderer
    /// hears of it, it extrapolates the previous state.
    fn publication_due(&self, now: Instant, running: Option<bool>) -> bool {
        clock_due(self.clock_at, now)
            || running
                .zip(self.active_clock.observation())
                .is_some_and(|(running, last)| running != last.running)
    }

    /// After a publication: the pause is settled once the sound has `stopped`
    /// and the renderer does not hold a running clock.
    fn settle_pause(&mut self, sent: bool, stopped: bool) {
        if self.pause == Pause::Stopping
            && sent
            && stopped
            && self
                .active_clock
                .observation()
                .is_none_or(|last| !last.running)
        {
            self.pause = Pause::Settled;
        }
    }

    /// `stopped` is the native stream's own state, see [`Native::Serviced`].
    fn publish_clock(
        &mut self,
        snapshot: &PlaybackSnapshot,
        stopped: bool,
        now: Instant,
    ) -> Result<()> {
        let handoff = &self.path.started()?.handoff;
        let clock = native_observation(
            snapshot,
            handoff.next_output_frame(),
            now,
            &self.clock_domain,
        )?
        .map(|clock| logical(clock, handoff));
        if !self.publication_due(now, clock.map(|clock| clock.running))
            || !clock_sendable(self.clock_at, now, clock.is_some())
        {
            return Ok(());
        }
        self.clock_at = Some(now);
        let clock = clock.map(|clock| self.mapped(clock));
        let sent = self.active_clock.send(clock)?;
        self.settle_pause(sent, stopped);
        if let Some(clock) = clock {
            self.heard(clock.frame)?;
        }
        self.probe_candidate_clock()?;
        Ok(())
    }

    fn reap_retired(&mut self) -> Result<()> {
        let mut index = 0;
        while index < self.retired.len() {
            if let Some(joined) = self.retired[index].poll_join()? {
                if self.cancelling == Some(joined.key) {
                    self.emit(Event::CandidateCancelled {
                        request: joined.key.request,
                        epoch: joined.key.epoch,
                    })?;
                    self.last_cancelled = self.cancelling.take();
                }
                self.retired.swap_remove(index);
            } else {
                index += 1;
            }
        }
        Ok(())
    }

    fn retire(&mut self) -> Result<bool> {
        let native = match &mut self.path {
            Path::Started(started) => started.native.as_mut().map_or(Ok(true), |playback| {
                playback.poll_retire().map(|result| result.is_some())
            }),
            Path::Initial(_) => Ok(true),
        };
        // A stream released by a restart (decision `audio/stall-degradation-wallclock`) is owned until released.
        let restarted = match &mut self.recovery.retiring {
            Some(playback) => playback.poll_retire().map(|result| result.is_some()),
            None => Ok(true),
        };
        if matches!(restarted, Ok(true)) {
            self.recovery.retiring = None;
        }
        // Attempt all owners even after a fault. Each worker retains a sticky
        // failed ACK and actual JoinHandle; it is never detached on timeout.
        let active = self.active.poll_join();
        let candidate: Result<bool> = self
            .candidate
            .as_mut()
            .and_then(|candidate| candidate.replacement.as_mut())
            .map_or(Ok(true), |replacement| {
                Ok(replacement.worker.poll_join()?.is_some())
            });

        let retired = self.reap_retired();
        let all =
            native? && restarted? && active?.is_some() && candidate? && self.retired.is_empty();
        retired?;
        Ok(all)
    }
}

fn run(
    start: Start,
    commands: Receiver<Command>,
    events: Events,
    cancelled: &AtomicBool,
) -> Retirement {
    // One extra sender is a setup-failure reporting capability, not another
    // output owner. No worker/native resource exists if construction fails.
    let setup_events = events.clone();
    let mut actor = match Running::new(start, events) {
        Ok(actor) => actor,
        Err(error) => {
            let _ = setup_events.try_send(Event::Fault(error.to_string()));
            return Retirement {
                operational_fault: Some(error.to_string()),
                layers: None,
            };
        }
    };
    loop {
        if cancelled.load(Ordering::Acquire) {
            actor.stop();
        }
        match commands.recv_timeout(actor.next_wait(Instant::now())) {
            Ok(command) if !actor.stopped => {
                if let Err(error) = actor.command(command) {
                    actor.fail(error);
                }
            }
            Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => actor.stop(),
        }
        // The cancellation flag bypasses queued commands even if the wake
        // could not be enqueued. Each wake services or retires the output once.
        if !actor.stopped {
            if let Err(error) = actor
                .tick(Instant::now())
                .and_then(|()| actor.reap_retired())
            {
                actor.fail(error);
            }
        } else {
            match actor.retire() {
                Ok(true) => {
                    actor.group.finish(false);
                    return Retirement {
                        layers: actor.path.active().carried_layers(),
                        operational_fault: actor.fault,
                    };
                }
                Ok(false) => {}
                Err(error) => {
                    actor.fail(error);
                    // Quarantine remains alive. No successor/native generation is
                    // opened and the manager retains its owned thread.
                }
            }
        }
    }
}

/// A native underrun is a hold, not a fault: the native generation keeps its
/// PTS mapping, reports `Underrun` and holds `played`, so the published clock
/// stops (`running: false`) instead of running ahead of silent output.
const UNDERRUN_POLICY: UnderrunPolicy = UnderrunPolicy::Hold;

/// Native underrun holds (decision `audio/underrun-holds-clock`): silence with a held clock and a
/// rate-limited warning. A hold of `DEGRADE_AFTER` degrades the audio path
/// (decision `audio/stall-degradation-wallclock`); it is never a fault by itself.
#[derive(Default)]
struct Stall {
    since: Option<Instant>,
    episodes: u64,
    warned_at: Option<Instant>,
}

impl Stall {
    /// Length of the current hold, if the stream is in one.
    fn observe(&mut self, snapshot: &PlaybackSnapshot, now: Instant) -> Option<Duration> {
        if snapshot.state != PlaybackState::Underrun {
            if let Some(since) = self.since.take()
                && self.warned_at.is_some_and(|at| at >= since)
            {
                eprintln!(
                    "managed audio: native output resumed after a {} ms underrun hold",
                    now.saturating_duration_since(since).as_millis()
                );
            }
            return None;
        }
        let since = match self.since {
            Some(since) => since,
            None => {
                self.episodes += 1;
                if self
                    .warned_at
                    .is_none_or(|at| now.saturating_duration_since(at) >= UNDERRUN_WARN_INTERVAL)
                {
                    self.warned_at = Some(now);
                    eprintln!(
                        "managed audio warning: native output underrun #{} (generation {}, \
                         played {:?}); silence, media clock held until refill, degraded after {} ms",
                        self.episodes,
                        snapshot.generation,
                        snapshot.played,
                        DEGRADE_AFTER.as_millis()
                    );
                }
                *self.since.insert(now)
            }
        };
        Some(now.saturating_duration_since(since))
    }
    /// A new native stream starts without a hold.
    fn reset(&mut self) {
        self.since = None;
    }
}

/// The empty reserve of a source that starts at `key`'s media frame, its
/// layers resumed there.
fn source_reserve(
    key: SourceKey,
    gain: Gain,
    rate: u16,
    layers: Option<CarriedLayers>,
) -> Result<Reserve> {
    let mut reserve = Reserve::new(key, gain, reserve_cap_frames(rate))?;
    if let Some(layers) = layers {
        reserve.resume_layers(layers);
        reserve.seek_layers(key.media_origin_frame);
    }
    Ok(reserve)
}

fn fill(worker: &mut Worker, reserve: &mut Reserve) -> Result<Fill> {
    while let Some(event) = worker.poll_event()? {
        match event {
            ProducerEvent::Fault(error) => return Ok(Fill::Fault(error)),
            ProducerEvent::NoSources => return Ok(Fill::NoSources),
            ProducerEvent::Eof => reserve.mark_eof(),
            ProducerEvent::Layers(setup) => reserve.attach_layers(setup),
            ProducerEvent::Ready => reserve.settle_layers(),
        }
    }
    if let Some(mixer) = reserve.mixer_mut() {
        mixer.service();
    }
    for _ in 0..FILL_BLOCKS {
        if !reserve.has_credit() {
            break;
        }
        let Some(block) = worker.poll_block() else {
            break;
        };
        match reserve.admit(block)? {
            Admission::Accepted | Admission::Stale => {}
            Admission::Full(block) => {
                // has_credit reserves a whole maximum-sized block before polling
                // the producer. Full here is an invariant fault, not admission or
                // a dropped-success retry. Report the returned ownership identity
                // and let the actor fail/retire every source; never invent PCM.
                anyhow::bail!(
                    "reserve credit disagreed with returned epoch={} ordinal={} media_frame={} frames={}",
                    block.epoch,
                    block.ordinal,
                    block.first_media_frame,
                    block.samples.len() / 2
                )
            }
        }
    }
    Ok(Fill::Serviced)
}

/// A native observation on the renderer's (logical) timeline: the frames
/// already are, through the stream's base PTS; the generation is the
/// handoff's, unchanged by restarts. Identical to the native one until then.
fn logical(clock: Observation, handoff: &Handoff) -> Observation {
    Observation {
        generation: handoff.output_generation().get(),
        ..clock
    }
}

/// The audible frame.
fn observed_frame(snapshot: &PlaybackSnapshot, now: Instant) -> Result<Option<u64>> {
    frame_now(snapshot.played, snapshot, now)
}

/// The frame a position of the snapshot has reached by `now`.
fn frame_now(
    position: Option<Duration>,
    snapshot: &PlaybackSnapshot,
    now: Instant,
) -> Result<Option<u64>> {
    let Some((position, at)) = position.zip(snapshot.timing_at) else {
        return Ok(None);
    };
    let Some(age) = evidence_age(now, at) else {
        return Ok(None);
    };
    let position = if snapshot.state == PlaybackState::Playing {
        position.checked_add(age)
    } else {
        Some(position)
    }
    .ok_or_else(|| anyhow::anyhow!("native clock overflow"))?;
    checked_frames(position)
        .map(Some)
        .ok_or_else(|| anyhow::anyhow!("native clock frame overflow"))
}

/// Age of native timing evidence relative to the actor tick, if still usable.
///
/// The tick's `now` is read before `Playback::snapshot()`, and the native
/// thread refreshes `timing_at` concurrently, so evidence may be up to one
/// native iteration newer than `now`. That is the freshest possible evidence
/// (age zero), not a missing or invalid observation. Treating it as missing
/// dropped the due publication and left the renderer a >100 ms old clock.
fn evidence_age(now: Instant, at: Instant) -> Option<Duration> {
    Some(wlr_audio::observation_age(now, at)).filter(|age| *age <= SERVICE_BOUND)
}

/// One fresh native observation is published per `SERVICE_BOUND`, and one more
/// when the sound starts or stops (`Running::publication_due`).
fn clock_due(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|last| now.saturating_duration_since(last) >= SERVICE_BOUND)
}

/// A due tick without fresh native evidence does not spend the period: the
/// actor retries on its next `TICK` instead of re-sending the retained (old)
/// observation and waiting another whole `SERVICE_BOUND`. Re-sending is only a
/// keepalive once evidence has been missing for a second period.
fn clock_sendable(last: Option<Instant>, now: Instant, fresh: bool) -> bool {
    fresh || last.is_none_or(|last| now.saturating_duration_since(last) >= 2 * SERVICE_BOUND)
}

fn native_observation(
    snapshot: &PlaybackSnapshot,
    accepted: u64,
    now: Instant,
    domain: &super::clock::Domain,
) -> Result<Option<Observation>> {
    let Some((played, at)) = snapshot.played.zip(snapshot.timing_at) else {
        return Ok(None);
    };
    if evidence_age(now, at).is_none() {
        return Ok(None);
    }
    let frame =
        checked_frames(played).ok_or_else(|| anyhow::anyhow!("native clock frame overflow"))?;
    // Preserve the native evidence time. Never attach a fresh receive/send time
    // to an old played cursor, including after WouldBlock/coalescing.
    let source_at = domain.at(at)?;
    Ok(Some(Observation {
        generation: snapshot.generation,
        frame: frame.min(accepted),
        accepted,
        at: source_at,
        running: snapshot.state == PlaybackState::Playing,
        detached: false,
        mapping: None,
    }))
}

#[cfg(test)]
fn lead_available(snapshot: &PlaybackSnapshot, accepted: u64, now: Instant) -> Result<bool> {
    lead_available_from(snapshot, accepted, 0, now)
}

/// Whether one more block fits the lead over what the server has taken. The
/// device's own latency is not part of the lead: media it already holds cannot
/// feed the server (decision `audio/lead-from-server-read`).
///
/// `base`: logical frame the native stream started at (0 until a restart).
fn lead_available_from(
    snapshot: &PlaybackSnapshot,
    accepted: u64,
    base: u64,
    now: Instant,
) -> Result<bool> {
    // In an underrun the server holds nothing: every natively written frame
    // was consumed, so the lead is only the application queue. Measuring it
    // from an older timing reply would refuse the very refill that ends the
    // hold.
    //
    // A running stream before its first timing reply has no known position at
    // all. Refusing PCM until it arrives starved the server on start (the
    // 100 ms prefix played out first); the lead is counted from the written
    // frames there too, so the application queue stays one lead deep and the
    // native buffer is bounded by the server's own request.
    let written = accepted.saturating_sub(snapshot.queued_frames as u64);
    let taken = match frame_now(snapshot.consumed, snapshot, now)? {
        _ if snapshot.state == PlaybackState::Underrun => written,
        // The server cannot have taken what the application queue still holds.
        Some(frame) => frame.min(written),
        None if snapshot.consumed.is_none() => {
            if snapshot.state == PlaybackState::Playing {
                written
            } else {
                base
            }
        }
        None => return Ok(false),
    };
    let next = accepted
        .checked_add(BLOCK as u64)
        .ok_or_else(|| anyhow::anyhow!("native lead overflow"))?;
    Ok(frame_time(next - taken) <= MAX_OUTPUT_LEAD)
}

#[cfg(test)]
#[path = "../../tests/managed_audio/output.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/managed_audio/output_clock_sim.rs"]
mod clock_sim;

#[cfg(test)]
#[path = "../../tests/managed_audio/output_underrun_live.rs"]
mod underrun_live;

#[cfg(test)]
#[path = "../../tests/managed_audio/layers_sim.rs"]
mod layers_sim;

#[cfg(test)]
#[path = "../../tests/managed_audio/output_degrade_sim.rs"]
mod degrade_sim;

#[cfg(test)]
#[path = "../../tests/managed_audio/output_rate_sim.rs"]
mod rate_sim;
