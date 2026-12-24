//! One shared scene source under a mutex, produced and composed inline by the
//! platform thread of each output.
//!
//! The source lock covers production, composition and its queue submit (the
//! `write_buffer` ordering of решение `shared/shared-effect-outputs`). Acquire and native present stay
//! outside it, in the output's own thread. There is no source thread, no frame
//! channel and no polling: the thread that holds the lock does the work.
//!
//! A participant is one output slot (`index < MAX_MEMBERS`), held by that
//! output's thread. Its surface attaches to and detaches from the slot (a lost
//! or reconnected surface keeps the participant); joining and leaving only change
//! a slot, and the last participant to leave retires the source. The scene is
//! installed by the first surface that admits it, so a group never migrates or
//! restarts its source when outputs come and go.
use super::canvas::{CanvasId, CanvasSet, Canvases, Current};
use super::producer::GroupProducer;
use super::{
    Completion, SourceClock, Summary, Totals, add_count, invalid,
    logic::{Budget, Progress, Receipt},
    measurement, source_should_pause, sync_source_activity,
};
use crate::{
    cleanup::Cleanup,
    live_properties,
    scene_producer::{Activity, AudioClock},
};
use std::{
    sync::{
        Arc, Mutex, MutexGuard, TryLockError,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    task::{Wake, Waker},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use wlr_render::{Gpu, RenderError, shared_scene::Publication};

/// Participant slots: the largest Shared process.
pub(super) const MAX_MEMBERS: usize = crate::config::shared::GroupLimits::MAX_MEMBERS;

/// Longest presentation interval the production rule takes from callbacks; a
/// longer gap (pause, occlusion) is not a cadence.
const MAX_CADENCE: Duration = Duration::from_secs(1);

/// Initial service interval and fallback cap when no surface is attached.
const DEFAULT_SERVICE_INTERVAL_NS: u64 = 1_000_000_000;
const DEFAULT_SERVICE_INTERVAL: Duration = Duration::from_nanos(DEFAULT_SERVICE_INTERVAL_NS);
/// The service deadline mirror of a source without a deadline.
const NO_SERVICE: u64 = u64::MAX;

/// An active output that has not presented for this many of its own intervals
/// is blocked (acquire stuck, no callbacks) and stops counting as the fastest.
const BLOCKED_INTERVALS: u32 = 3;

/// The smallest side a picture of the wallpaper shrinks to for lack of GPU memory.
const MIN_STILL_SIDE: u32 = 256;

const POISONED: &str = "shared source poisoned: an output thread panicked while it held the \
     source, so production state may be torn; the group stops (решение `shared/poisoned-lock-panics`)";

/// Observed presentation interval of one output, from its successful presents.
#[derive(Clone, Copy, Debug)]
pub(super) struct Cadence {
    cap: Duration,
    last: Option<Instant>,
    interval: Option<Duration>,
}

impl Cadence {
    pub(super) fn new(cap: Duration) -> Self {
        Self {
            cap,
            last: None,
            interval: None,
        }
    }
    /// Records an actual present. The cap bounds the rate, so the interval is
    /// never shorter than the cap interval.
    pub(super) fn presented(&mut self, at: Instant) {
        if let Some(last) = self.last {
            let observed = at.saturating_duration_since(last);
            if observed <= MAX_CADENCE {
                self.interval = Some(observed.max(self.cap));
            }
        }
        self.last = Some(at);
    }
    /// A pause, resize or fence breaks the callback chain; keep the interval.
    pub(super) fn interrupt(&mut self) {
        self.last = None;
    }
    pub(super) fn interval(&self) -> Duration {
        self.interval.unwrap_or(self.cap)
    }
    /// The interval while this output keeps presenting; `None` once it has
    /// not presented for [`BLOCKED_INTERVALS`] of its intervals.
    pub(super) fn current(&self, now: Instant) -> Option<Duration> {
        let interval = self.interval();
        match self.last {
            Some(last) if now.saturating_duration_since(last) > interval * BLOCKED_INTERVALS => {
                None
            }
            _ => Some(interval),
        }
    }
}

/// Production rule (research §4, closes П7): an output reuses the current
/// publication only when it has not composed it yet, the source has not changed
/// since, and the publication is younger than half the interval of the fastest
/// active output (paused, fenced and blocked outputs do not count). For a
/// continuous source, "changed" is not a reason to produce: it changes with
/// every service, and the age bound already limits staleness. The fastest output therefore drives production and a slower
/// one shows a frame at most one fast interval old. With one output the first
/// condition alone forces a new production for every frame.
pub(super) fn reuse_publication(
    age: Duration,
    fastest: Option<Duration>,
    composed_by_member: bool,
    source_changed: bool,
) -> bool {
    !composed_by_member && !source_changed && fastest.is_some_and(|interval| age < interval / 2)
}

/// What a frame does about the source service ([`ServiceClock::frame`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FrameService {
    /// The routine service is not due before this output's next frame.
    NotDue,
    /// Due: this frame services the source.
    Service,
    /// Due, but serviced less than half an interval ago: the frame can count
    /// that service as its own if it sampled the same scene time.
    Recent,
}

/// When the source is serviced next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Schedule {
    /// Running: routine service at `next`; `last` is the latest service of
    /// this cadence (`None` before the first one or after a restart).
    Running {
        next: Instant,
        last: Option<Instant>,
    },
    /// Paused, but the producer's own work there is not finished yet (a script
    /// reply, a first video frame): serviced at `next`, every interval.
    Settling { next: Instant },
    /// Paused with nothing left to finish: no deadline, only an event (a
    /// resume, a finished preparation) services the source.
    Paused,
}

/// What a paused producer still has to finish after a service
/// ([`GroupProducer::paused_work`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PausedWork {
    /// Nothing, or only work that wakes the source when it ends.
    Idle,
    /// Work the producer finds finished only by polling it.
    Poll,
}

/// When the source is serviced (scripts, sound, monitor). One clock for all
/// participants, under the source lock: whoever finds it due services once and
/// moves it, so a second participant at the same deadline finds it not due.
#[derive(Clone, Copy, Debug)]
pub(super) struct ServiceClock {
    schedule: Schedule,
    interval: Duration,
    member_intervals: [Option<Duration>; MAX_MEMBERS],
}

impl ServiceClock {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            schedule: Schedule::Running {
                next: now,
                last: None,
            },
            interval: DEFAULT_SERVICE_INTERVAL,
            member_intervals: [None; MAX_MEMBERS],
        }
    }
    /// The next service; `None` while paused with nothing to finish.
    pub(super) fn next(&self) -> Option<Instant> {
        match self.schedule {
            Schedule::Running { next, .. } | Schedule::Settling { next } => Some(next),
            Schedule::Paused => None,
        }
    }
    /// The latest service of the running cadence.
    pub(super) fn last(&self) -> Option<Instant> {
        match self.schedule {
            Schedule::Running { last, .. } => last,
            Schedule::Settling { .. } | Schedule::Paused => None,
        }
    }
    pub(super) fn due(&self, now: Instant) -> bool {
        self.next().is_some_and(|next| now >= next)
    }
    /// Records a running service at `now`; the next is `interval` later.
    pub(super) fn serviced(&mut self, now: Instant, interval: Duration) {
        self.interval = interval;
        self.schedule = Schedule::Running {
            next: now + interval,
            last: Some(now),
        };
    }
    /// Records a paused service at `now`: unfinished `work` is serviced again
    /// an interval later, otherwise the source sleeps until an event.
    pub(super) fn paused_serviced(&mut self, now: Instant, interval: Duration, work: PausedWork) {
        self.interval = interval;
        self.schedule = match work {
            PausedWork::Poll => Schedule::Settling {
                next: now + interval,
            },
            PausedWork::Idle => Schedule::Paused,
        };
    }
    /// A frame that serviced (or counted a recent service) re-anchors the
    /// next deadline at its end, like the ordinary path's update timeout.
    pub(super) fn reanchor(&mut self, end: Instant) {
        if let Schedule::Running { next, .. } = &mut self.schedule {
            *next = end + self.interval;
        }
    }
    /// Records the interval the platform applies to this participant.
    pub(super) fn set_member_interval(&mut self, index: usize, interval: Duration) {
        self.member_intervals[index] = Some(interval);
    }
    pub(super) fn member_interval(&self, index: usize) -> Option<Duration> {
        self.member_intervals[index]
    }
    pub(super) fn interval(&self) -> Duration {
        self.interval
    }
    /// Repacing may advance a running deadline. A longer interval leaves the
    /// pending service in place and takes effect after it; a paused schedule
    /// keeps its own deadline.
    pub(super) fn repace(&mut self, interval: Duration) {
        let previous = std::mem::replace(&mut self.interval, interval);
        if interval <= previous
            && let Schedule::Running {
                next,
                last: Some(last),
            } = &mut self.schedule
            && let Some(paced) = last.checked_add(interval)
        {
            *next = (*next).min(paced);
        }
    }
    /// After a resume edge, service at once and start a new cadence.
    pub(super) fn restart(&mut self, now: Instant) {
        self.schedule = Schedule::Running {
            next: now,
            last: None,
        };
    }
    /// After a pause edge, service once at once: that service tells the
    /// producer it is paused and learns what it still has to finish.
    pub(super) fn pause(&mut self, now: Instant) {
        self.schedule = Schedule::Settling { next: now };
    }
    /// The service decision of a frame of an output presenting every
    /// `frame_interval`: service when the routine deadline would otherwise
    /// come due before the next frame. Half, not a whole interval, bounds
    /// "recent", so frame jitter below the cap does not suppress the per-frame
    /// service of a continuous scene. A paused source has no frames.
    pub(super) fn frame(&self, now: Instant, frame_interval: Duration) -> FrameService {
        let Schedule::Running { next, last } = self.schedule else {
            return FrameService::NotDue;
        };
        if now + frame_interval < next {
            FrameService::NotDue
        } else if last.is_some_and(|last| now < last + self.interval / 2) {
            FrameService::Recent
        } else {
            FrameService::Service
        }
    }
}

/// Whether a service that changed the source must wake the other
/// participants: a continuous source presents on every output's own schedule,
/// a changed static one (or a readiness edge) must be shown by all.
pub(super) fn wakes_others(ready_changed: bool, changed: bool, continuous: bool) -> bool {
    ready_changed || (changed && !continuous)
}

/// Outputs whose intervals differ by less than this share of the fastest
/// interval are equally fast for [`service_owner`]; measured cadences of
/// equal caps differ by jitter alone.
const SAME_RATE: u32 = 16;

/// The participant that owns the routine service wakeup: the fastest active
/// output, and among equally fast ones the one whose frame serviced the
/// source last (`servicer`). That frame re-anchored the deadline at its own
/// end, so only its loop is sure to reach its next frame before the deadline;
/// handing the wakeup to an equally fast neighbour by jitter woke that
/// neighbour for a deadline the servicer's frame then moved (an idle loop
/// iteration). Without an active output, the first attached surface owns it.
pub(super) fn service_owner(
    intervals: impl Iterator<Item = Option<Duration>> + Clone,
    servicer: Option<usize>,
    attached: Option<usize>,
) -> usize {
    let fastest = intervals
        .clone()
        .enumerate()
        .filter_map(|(index, interval)| Some((index, interval?)))
        .min_by_key(|(_, interval)| *interval);
    let Some((fastest, interval)) = fastest else {
        return attached.unwrap_or(0);
    };
    servicer
        .filter(|servicer| {
            intervals
                .clone()
                .nth(*servicer)
                .flatten()
                .is_some_and(|own| own <= interval + interval / SAME_RATE)
        })
        .unwrap_or(fastest)
}

/// The fastest active output among the participants composing `canvas`
/// (`canvas_of`): only they can reuse its publication ([`reuse_publication`]).
pub(super) fn fastest_interval(
    slots: &[Slot],
    canvas_of: impl Fn(usize) -> Option<CanvasId>,
    canvas: CanvasId,
    now: Instant,
) -> Option<Duration> {
    slots
        .iter()
        .enumerate()
        .filter(|(index, slot)| slot.active && canvas_of(*index) == Some(canvas))
        .filter_map(|(_, slot)| slot.cadence.current(now))
        .min()
}

/// Follows the producer's open canvases and the canvas of each participant;
/// a participant that left the canvas it composed owes a new present.
fn follow_canvases(
    producer: &GroupProducer,
    canvases: &mut Canvases,
    slots: &mut [Slot],
) -> Result<(), RenderError> {
    for index in canvases.sync(&producer.canvases()?, |slot| producer.canvas(slot))? {
        slots[index].progress.invalidate()?;
    }
    Ok(())
}

/// Reads the readiness of every open canvas; returns the canvases whose
/// readiness changed.
fn follow_readiness(
    producer: &GroupProducer,
    canvases: &mut Canvases,
) -> Result<CanvasSet, RenderError> {
    let mut changed = CanvasSet::default();
    for canvas in producer.canvases()?.iter() {
        if canvases.set_ready(canvas, producer.prepared_for_activation(canvas)) {
            changed.insert(canvas)?;
        }
    }
    Ok(changed)
}

/// The group pause request: the policy's, or no surface attached at all
/// (nothing shows the source; it resumes without a time jump).
pub(super) fn pause_requested(policy: bool, slots: &[Slot]) -> bool {
    policy || !slots.iter().any(|slot| slot.attached)
}

/// One participant's view of the source, written by its own output thread
/// under the source lock.
#[derive(Debug)]
pub(super) struct Slot {
    pub(super) progress: Progress,
    pub(super) cadence: Cadence,
    /// Owns a configured surface lifetime (not retired).
    pub(super) attached: bool,
    /// Could present soon: running, unfenced, not on a requested desktop pause.
    pub(super) bootstrap_candidate: bool,
    /// Presents now: attached, source ready, unpaused and allowed to present.
    pub(super) active: bool,
}

impl Slot {
    fn new(cap: Duration) -> Self {
        Self {
            progress: Progress::default(),
            cadence: Cadence::new(cap),
            attached: false,
            bootstrap_candidate: false,
            active: false,
        }
    }
}

/// Result of a composition: what the receipt and bench stamp need.
pub(super) struct Composed {
    pub(super) publication: Publication,
    pub(super) produced_at: Instant,
    pub(super) demand: u64,
    pub(super) is_scene: bool,
    /// Source identity captured for an opt-in measurement run.
    pub(super) measured: Option<measurement::Source>,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct FrameTime {
    /// Wall time for service scheduling and supervision.
    now: Instant,
    /// Instant sampled for this frame, including commit look-ahead when eligible.
    frame_at: Instant,
    /// Clamped visual time for the script service and the render.
    elapsed: Duration,
}

#[derive(Clone, Copy, Debug)]
#[cfg_attr(test, derive(Default))]
pub(super) enum FrameTiming {
    Reuse,
    Produce {
        time: FrameTime,
        serviced: bool,
    },
    /// Tests that compose directly without running a presenter iteration.
    #[cfg(test)]
    #[default]
    Unserviced,
}

pub(super) struct SourceCore {
    producer: Option<GroupProducer>,
    /// The preparation failed and may have left work running
    /// ([`Self::refuse`]): no producer remains to prove its end.
    preparation_unretired: bool,
    gpu_budget: Option<Arc<Mutex<Budget>>>,
    format: Option<wgpu::TextureFormat>,
    clock: SourceClock,
    mode: crate::presentation::Mode,
    management: Option<crate::manager::WorkerControl>,
    control: Option<Arc<crate::manager_runtime::group_runtime::Control>>,
    /// Effective user property values of the one source; `None`: every
    /// change needs a new preparation.
    properties: Option<crate::live_properties::LiveProperties>,
    replayed: bool,
    signals: Arc<SourceSignals>,
    service: ServiceClock,
    /// Scene time handed to the most recent producer update.
    last_service_elapsed: Option<Duration>,
    /// Furthest sampled scene time.
    last_scene_elapsed: Duration,
    /// Publication, readiness and change of each picture the participants
    /// compose (decision `shared/source-canvases`).
    canvases: Canvases,
    /// Participant whose frame serviced the source last ([`service_owner`]).
    servicer: Option<usize>,
    slots: Vec<Slot>,
    /// The fastest configured cap of the participants.
    frame_rate_cap: u32,
    totals: Totals,
    failure: Option<RenderError>,
    measurement: Option<measurement::Run>,
    /// Pins the source time for pixel comparisons with the ordinary path.
    #[cfg(test)]
    pub(super) time_override: Option<Duration>,
    #[cfg(test)]
    source_time_reads: usize,
}

pub(super) struct SourceSetup {
    pub(super) started: Instant,
    pub(super) mode: crate::presentation::Mode,
    pub(super) management: Option<crate::manager::WorkerControl>,
    pub(super) control: Option<Arc<crate::manager_runtime::group_runtime::Control>>,
    pub(super) properties: Option<crate::live_properties::LiveProperties>,
    pub(super) measurement: Option<measurement::Run>,
    /// Configured cap of every slot, in output order.
    pub(super) caps: Vec<u32>,
    pub(super) signals: Arc<SourceSignals>,
    /// The group's one playback rate (members share it, `compatible_recipe`).
    pub(super) rate: wlr_control::protocol::PlaybackRate,
    /// How the source clock starts; a group never holds.
    pub(super) clock: super::single::ClockPolicy,
}

impl SourceCore {
    /// A source without a scene: the first surface installs it ([`Self::install`]).
    pub(super) fn new(setup: SourceSetup) -> Self {
        let now = Instant::now();
        let core = Self {
            producer: None,
            preparation_unretired: false,
            gpu_budget: None,
            format: None,
            clock: SourceClock::new(setup.started, setup.clock).with_rate(setup.rate),
            mode: setup.mode,
            management: setup.management,
            control: setup.control,
            properties: setup.properties,
            replayed: false,
            signals: setup.signals,
            service: ServiceClock::new(now),
            last_service_elapsed: None,
            last_scene_elapsed: Duration::ZERO,
            canvases: Canvases::new(setup.caps.len()),
            servicer: None,
            slots: setup
                .caps
                .iter()
                .map(|fps| Slot::new(Duration::from_secs_f64(1.0 / f64::from(*fps))))
                .collect(),
            frame_rate_cap: setup
                .caps
                .iter()
                .copied()
                .max()
                .expect("a source has at least one participant: a group starts with output 0"),
            totals: Totals::default(),
            failure: None,
            measurement: setup.measurement,
            #[cfg(test)]
            time_override: None,
            #[cfg(test)]
            source_time_reads: 0,
        };
        core.publish_service();
        core
    }

    pub(super) fn with_gpu_budget(mut self, budget: Arc<Mutex<Budget>>) -> Self {
        self.gpu_budget = Some(budget);
        self
    }

    /// The source failed to prepare for the first admitted surface. That is
    /// the source's failure: every participant reports it and the group stops.
    /// No source was created, so its retirement is confirmed exactly when the
    /// preparation left nothing running (decision
    /// `shared/refused-source-is-not-a-doubt`).
    pub(super) fn refuse(&mut self, refusal: Cleanup) -> RenderError {
        wlr_platform::bench::count(wlr_platform::bench::Counter::SourcePreparations);
        self.preparation_unretired = !refusal.confirmed;
        if refusal.interrupted
            && let Some(control) = &self.management
        {
            control.preparation_interrupted();
        }
        self.fail(refusal.error)
    }

    /// Installs the source prepared for the first admitted surface `format`.
    /// An admission failure is the source's failure, as in [`Self::refuse`];
    /// the prepared producer is kept, so retirement still shuts it down.
    pub(super) fn install(
        &mut self,
        format: wgpu::TextureFormat,
        mut producer: GroupProducer,
        failure: Option<RenderError>,
    ) -> Result<(), RenderError> {
        wlr_platform::bench::count(wlr_platform::bench::Counter::SourcePreparations);
        self.format = Some(format);
        producer.set_playback_rate(self.clock.rate());
        producer.set_frame_interval(self.script_frame_interval());
        producer.set_preparation_waker(&self.signals.preparation_waker());
        let producer = self.producer.insert(producer);
        // The group's own clock runs at the rate; with hosted sound the
        // manager's actor reports it instead, until the sound is detached.
        if let Some(control) = &self.management {
            self.clock.report_rate(control);
        }
        if let Some(error) = failure {
            return Err(self.fail(error));
        }
        // The canvases open before the first service: a measured output
        // names its canvas's source identity before its first frame.
        follow_canvases(producer, &mut self.canvases, &mut self.slots)
            .map_err(|error| self.fail(error))
    }

    /// The fastest configured frame cap of the participants, fixed for the whole
    /// source: a page is told it, and its browser starts at it and then follows
    /// the outputs (decision `web/paint-rate-follows-outputs`).
    pub(super) fn frame_rate_cap(&self) -> u32 {
        self.frame_rate_cap
    }

    /// Format of the installed scene; `None` until the first surface admits one.
    pub(super) fn format(&self) -> Option<wgpu::TextureFormat> {
        self.format
    }

    fn source_time(&mut self, sample_at: Instant) -> Result<Duration, RenderError> {
        #[cfg(test)]
        {
            self.source_time_reads += 1;
            if let Some(time) = self.time_override {
                return Ok(time);
            }
        }
        Ok(self.clock.visual(self.management.as_ref(), sample_at))
    }

    pub(super) fn frame_time(
        &mut self,
        now: Instant,
        commit_at: Option<Instant>,
        by: usize,
    ) -> Result<FrameTime, RenderError> {
        let frame_at = self.commit_sample_at(now, commit_at, by).unwrap_or(now);
        let elapsed = self
            .source_time(frame_at)
            .map_err(|error| self.fail(error))?
            .max(self.last_scene_elapsed);
        self.last_scene_elapsed = elapsed;
        Ok(FrameTime {
            now,
            frame_at,
            elapsed,
        })
    }

    pub(super) fn frame_time_after_acquire(
        &mut self,
        now: Instant,
        commit_at: Option<Instant>,
        by: usize,
        update_service: Option<FrameTime>,
    ) -> Result<FrameTime, RenderError> {
        // Another output may advance the source while this output has no source
        // lock. Only reuse the update's sample if it still belongs to this frame.
        if let Some(time) = update_service
            && self.service.last() == Some(time.now)
            && self.last_service_elapsed == Some(time.elapsed)
            && self.last_scene_elapsed == time.elapsed
        {
            return Ok(time);
        }
        self.frame_time(now, commit_at, by)
    }

    /// Only a sole presenting member can move the source clock ahead. If a
    /// second member starts presenting, the clock keeps its last position
    /// until real time catches up, by at most the previous commit's lead
    /// (bounded by 100 ms on Wayland).
    fn commit_sample_at(&self, now: Instant, at: Option<Instant>, by: usize) -> Option<Instant> {
        let at = at?;
        let presents = |slot: &Slot| slot.attached && slot.active;
        (presents(&self.slots[by]) && self.slots.iter().filter(|slot| presents(slot)).count() == 1)
            .then_some(at.max(now))
    }

    /// Changes the playback rate on the fly: the source's media position stays
    /// where it is and runs on at `rate` (decision `shared/source-clock-rate-clock`);
    /// the producer's wall-time budgets follow. A clock that drives the picture
    /// reports the new rate; hosted sound reports its own.
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "only continuity tests change the rate after startup"
        )
    )]
    pub(super) fn set_playback_rate(&mut self, rate: wlr_control::protocol::PlaybackRate) {
        self.clock.set_rate(Instant::now(), rate);
        if let Some(producer) = &mut self.producer {
            producer.set_playback_rate(rate);
        }
        // Before installation the rate is reported by `install`.
        if self.format.is_some()
            && let Some(control) = &self.management
        {
            self.clock.report_rate(control);
        }
    }

    fn publish_service(&self) {
        self.signals
            .publish_service(self.service.next(), self.service.interval());
    }

    pub(super) fn slot(&mut self, index: usize) -> &mut Slot {
        &mut self.slots[index]
    }
    /// Whether participant `index` has a picture to show: its canvas is ready.
    pub(super) fn ready(&self, index: usize) -> bool {
        self.canvases.ready(index)
    }
    pub(super) fn paused(&self) -> bool {
        self.clock.paused()
    }
    pub(super) fn service_due(&self, now: Instant) -> bool {
        self.service.due(now)
    }
    /// The source generation the independent output `index` prepares for
    /// ([`GroupProducer::source_generation`] of its canvas).
    pub(super) fn source_generation(&self, index: usize) -> Option<u64> {
        let canvas = self.canvases.of(index)?;
        self.producer.as_ref()?.source_generation(canvas)
    }

    pub(super) fn continuous(&self) -> bool {
        self.producer
            .as_ref()
            .is_some_and(GroupProducer::continuous)
            || self.mode == crate::presentation::Mode::Fixed
    }
    pub(super) fn check(&self) -> Result<(), RenderError> {
        match &self.failure {
            Some(error) => Err(RenderError::Source(error.to_string())),
            None => Ok(()),
        }
    }
    /// Keeps the first failure; every participant then reports it, so all are
    /// woken to see it.
    pub(super) fn fail(&mut self, error: RenderError) -> RenderError {
        let message = error.to_string();
        self.failure.get_or_insert(error);
        self.signals.notify(None);
        RenderError::Source(message)
    }

    /// Fallback service cap when no output can present. It uses every attached
    /// output's applied interval or configured cap.
    fn cap(&self) -> Duration {
        self.attached_cap().unwrap_or(DEFAULT_SERVICE_INTERVAL)
    }

    fn attached_cap(&self) -> Option<Duration> {
        self.slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| slot.attached)
            .map(|(index, slot)| self.applied_member_interval(index, slot))
            .min()
    }

    fn script_frame_interval(&self) -> Option<Duration> {
        self.slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| slot.attached && (slot.active || slot.bootstrap_candidate))
            .map(|(index, slot)| self.applied_member_interval(index, slot))
            .min()
    }

    /// Longest applied interval of the outputs that show the source: a frame
    /// comes at least this often even if the fastest one stalls.
    fn planned_interval(&self) -> Option<Duration> {
        self.slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| slot.attached && (slot.active || slot.bootstrap_candidate))
            .map(|(index, slot)| self.applied_member_interval(index, slot))
            .max()
    }

    /// A recent successful present keeps a surface in the particles' budget.
    /// Use the applied spacing so a stalled acquire cannot stretch its window.
    fn particle_frame_interval(&self, now: Instant) -> Option<Duration> {
        self.slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| slot.attached && slot.active)
            .filter_map(|(index, slot)| {
                let interval = self.applied_member_interval(index, slot);
                let last = slot.cadence.last?;
                (now.saturating_duration_since(last) <= interval.saturating_mul(BLOCKED_INTERVALS))
                    .then_some(interval)
            })
            .min()
    }

    fn applied_member_interval(&self, index: usize, slot: &Slot) -> Duration {
        self.service
            .member_interval(index)
            .unwrap_or(slot.cadence.cap)
    }

    /// Recomputes service cadence when the platform changes a member's spacing.
    pub(super) fn set_member_interval(&mut self, index: usize, interval: Duration) {
        self.service.set_member_interval(index, interval);
        let cap = self.cap();
        let frame_interval = self.script_frame_interval();
        if let Some(producer) = &mut self.producer {
            let audio = Self::audio_clock(self.management.as_ref());
            producer.set_frame_interval(frame_interval);
            let interval = producer.update_interval(audio, cap, frame_interval);
            self.service.repace(interval);
            self.publish_service();
        }
    }

    fn audio_clock(management: Option<&crate::manager::WorkerControl>) -> AudioClock {
        if management.is_some_and(crate::manager::WorkerControl::controller_audio) {
            AudioClock::Hosted
        } else {
            AudioClock::Local
        }
    }

    /// The participant whose Platform loop wakes for the routine service
    /// deadline (`SharedOutputPresenter::source_service_deadline`; the others
    /// wake one own frame later as a backstop): see [`service_owner`].
    pub(super) fn refresh_owner(&self) {
        let intervals = self
            .slots
            .iter()
            .map(|slot| slot.active.then(|| slot.cadence.interval()));
        let attached = self.slots.iter().position(|slot| slot.attached);
        self.signals
            .set_owner(service_owner(intervals, self.servicer, attached));
    }

    /// Applies the group pause policy: the source pauses only when every
    /// member is paused and no member still bootstraps (as in the group loop).
    /// A source with no attached surface pauses too: nothing shows it, and it
    /// resumes without a time jump when a surface comes back. Until then it keeps
    /// no frames prepared ahead.
    pub(super) fn sync_pause(&mut self, now: Instant) -> Result<(), RenderError> {
        let result = self.sync_pause_inner(now);
        result.map_err(|error| self.fail(error))
    }
    fn sync_pause_inner(&mut self, now: Instant) -> Result<(), RenderError> {
        // Membership and activity can change even when no service is due.
        let frame_interval = self.script_frame_interval();
        let Some(producer) = self.producer.as_mut() else {
            return Ok(());
        };
        producer.set_frame_interval(frame_interval);
        producer.sync_desktop_mute(self.management.as_ref());
        let policy = match &self.control {
            Some(control) => control.source_desktop_paused(),
            None => self
                .management
                .as_ref()
                .is_some_and(crate::manager::WorkerControl::desktop_paused),
        };
        let requested = pause_requested(policy, &self.slots);
        let waiting = self
            .slots
            .iter()
            .enumerate()
            .any(|(index, slot)| slot.bootstrap_candidate && !self.canvases.ready(index));
        let pause = source_should_pause(requested, waiting);
        let activity_changed = sync_source_activity(
            producer,
            &mut self.clock,
            self.management.as_ref(),
            pause,
            now,
        )?;
        if !self.slots.iter().any(|slot| slot.attached) {
            producer.release_prepared_frames();
        }
        let audio = Self::audio_clock(self.management.as_ref());
        let repaced = producer
            .frame_paced_service_interval(audio, frame_interval)
            .filter(|&interval| interval != self.service.interval());
        if let Some(interval) = repaced {
            self.service.repace(interval);
        }
        if activity_changed {
            // Do not replay old deadlines. A
            // resume services at once on a new cadence; a pause services once
            // to tell the producer, which then says what is left to finish.
            let paused = self.clock.paused();
            if paused {
                self.service.pause(now);
            } else {
                self.service.restart(now);
            }
            self.signals.set_paused(paused);
            self.last_service_elapsed = None;
            self.publish_service();
            for canvas in self.canvases.iter_mut() {
                canvas.current = None;
            }
            for slot in &mut self.slots {
                slot.cadence.interrupt();
            }
            self.signals.notify(None);
        } else if repaced.is_some() {
            self.publish_service();
        }
        Ok(())
    }

    /// Samples and services the source for a routine update by participant `by`.
    pub(super) fn service(
        &mut self,
        now: Instant,
        commit_at: Option<Instant>,
        by: usize,
    ) -> Result<Option<FrameTime>, RenderError> {
        if self.producer.is_none() {
            return Ok(None);
        }
        let time = self.frame_time(now, commit_at, by)?;
        self.service_at(time, by)?;
        Ok(Some(time))
    }

    /// Services scripts, sound and monitor at the iteration's sampled time.
    fn service_at(&mut self, time: FrameTime, by: usize) -> Result<(), RenderError> {
        let result = self.service_inner(time, by, Activity::Running);
        result.map_err(|error| self.fail(error))
    }
    fn service_inner(
        &mut self,
        FrameTime {
            now,
            frame_at,
            elapsed,
        }: FrameTime,
        by: usize,
        activity: Activity,
    ) -> Result<(), RenderError> {
        let cap = self.cap();
        let frame_interval = self.script_frame_interval();
        let Some(producer) = self.producer.as_mut() else {
            return Ok(());
        };
        let timing = self
            .measurement
            .as_ref()
            .map(|run| run.begin_stage(producer));
        producer.set_frame_interval(frame_interval);
        // Video can open or recover its native stream during this service.
        producer.sync_desktop_mute(self.management.as_ref());
        let updated = producer.update(
            elapsed,
            if self.clock.paused() {
                Activity::Paused
            } else {
                activity
            },
            frame_at,
            now,
        );
        if let (Some(run), Some(timing)) = (self.measurement.as_mut(), timing) {
            run.end_stage(measurement::SourceStage::Update, timing);
        }
        let mut changed = updated?;
        follow_canvases(producer, &mut self.canvases, &mut self.slots)?;
        self.last_service_elapsed = Some(elapsed);
        producer.report_missing_audio(self.management.as_ref());
        add_count(&mut self.totals.services, 1)?;
        wlr_platform::bench::count(wlr_platform::bench::Counter::SourceServices);
        let audio = Self::audio_clock(self.management.as_ref());
        let interval = producer.update_interval(audio, cap, frame_interval);
        let ready_changed = follow_readiness(producer, &mut self.canvases)?;
        if self.clock.paused() {
            self.service
                .paused_serviced(now, interval, producer.paused_work());
        } else {
            self.service.serviced(now, interval);
        }
        self.publish_service();
        for canvas in ready_changed.iter() {
            changed.insert(canvas)?;
        }
        self.announce_prepared()?;
        if !changed.is_empty() {
            self.canvases_changed(&changed)?;
            if wakes_others(!ready_changed.is_empty(), true, self.continuous()) {
                self.signals.notify(Some(by));
            }
        }
        self.poll_measurement();
        Ok(())
    }

    /// Replays the worker's applied properties once after source installation,
    /// then applies new changes from the inbox on behalf of participant `by`.
    /// An applied Scene change invalidates every output and wakes the others
    /// to show a static scene. Returns whether a Scene change was applied.
    pub(super) fn apply_properties(&mut self, gpu: &Gpu, by: usize) -> Result<bool, RenderError> {
        let result = self.apply_properties_inner(gpu, by);
        result.map_err(|error| self.fail(error))
    }
    fn apply_properties_inner(&mut self, gpu: &Gpu, by: usize) -> Result<bool, RenderError> {
        let (Some(control), Some(producer)) = (self.management.as_ref(), self.producer.as_mut())
        else {
            return Ok(false);
        };
        let properties = &mut self.properties;
        let mut apply = |name: &str, value: &wlr_content::PropertyValue| match properties {
            Some(properties) => properties.apply(producer.live_target(gpu), name, value),
            None => wlr_content::ApplyOutcome::NeedsReprepare,
        };
        let mut applied = false;
        if !self.replayed {
            applied = live_properties::replay_applied_properties(control, &mut apply);
            self.replayed = true;
        }
        applied |= live_properties::apply_property_changes(control, |change| {
            apply(&change.name, &change.value)
        });
        if !applied || producer.scene().is_none() {
            return Ok(false);
        }
        self.property_changed(by)?;
        Ok(true)
    }

    /// A change applied in place: every output composes a new production,
    /// and a static source wakes the others to show it.
    fn property_changed(&mut self, by: usize) -> Result<(), RenderError> {
        let mut all = CanvasSet::default();
        for canvas in self.canvases.ids() {
            all.insert(canvas)?;
        }
        self.canvases_changed(&all)?;
        if wakes_others(false, true, self.continuous()) {
            self.signals.notify(Some(by));
        }
        Ok(())
    }

    /// `canvases` changed: each composes a new production, and only its
    /// participants owe a new present.
    fn canvases_changed(&mut self, canvases: &CanvasSet) -> Result<(), RenderError> {
        for canvas in canvases.iter() {
            if let Some(canvas) = self.canvases.get_mut(canvas) {
                canvas.changed = true;
            }
        }
        for index in self.canvases.slots_of(canvases) {
            self.slots[index].progress.invalidate()?;
        }
        Ok(())
    }

    /// Tells the manager that every attached member whose canvas is ready
    /// has a ready source. Idempotent per binding; a rebound surface is
    /// announced again.
    pub(super) fn announce_prepared(&self) -> Result<(), RenderError> {
        let Some(control) = self.control.as_ref() else {
            return Ok(());
        };
        for (index, slot) in self.slots.iter().enumerate() {
            if slot.attached && self.canvases.ready(index) {
                control
                    .prepared(index)
                    .map_err(|error| invalid(&format!("member prepared: {error:#}")))?;
            }
        }
        Ok(())
    }

    /// Services at present time when a live tick is available or the routine
    /// service would come due before the next frame ([`ServiceClock::frame`]).
    /// Continuous scenes then service once per frame on the frame's own
    /// iteration instead of waking the loop again. A recent service at the
    /// same scene time counts as this frame's, so the frame re-anchors the next
    /// deadline at its end.
    /// An update from this platform iteration is recent even after the window
    /// expires, for example when acquiring the surface takes longer.
    ///
    /// Returns whether the source is serviced for this frame; pass it to
    /// [`Self::compose`].
    pub(super) fn service_before_frame(
        &mut self,
        time: FrameTime,
        interval: Duration,
        by: usize,
        update_service: Option<FrameTime>,
    ) -> Result<bool, RenderError> {
        let now = time.now;
        let decision = if self
            .service
            .last()
            .zip(update_service)
            .is_some_and(|(last, updated)| last >= updated.now)
        {
            FrameService::Recent
        } else {
            self.service.frame(now, interval)
        };
        let service_needed = match decision {
            FrameService::NotDue => false,
            // This frame needs its own tick if the last service used an older sample.
            FrameService::Recent => self.last_service_elapsed != Some(time.elapsed),
            FrameService::Service => true,
        };
        // A routine wakeup may have polled scripts without charging the
        // presentation slot. Check the frame even when routine service can wait.
        let serviced = if service_needed
            || (!self.clock.paused()
                && self
                    .producer
                    .as_mut()
                    .is_some_and(|producer| producer.presentation_tick_due(time.frame_at)))
        {
            let result = self.service_inner(time, by, Activity::Presenting);
            result.map_err(|error| self.fail(error))?;
            self.sync_pause(now)?;
            true
        } else {
            decision == FrameService::Recent
        };
        if serviced && self.servicer != Some(by) {
            // This frame re-anchors the deadline at its end: its loop owns
            // the next wakeup among equally fast outputs.
            self.servicer = Some(by);
            self.refresh_owner();
        }
        Ok(serviced)
    }

    /// Whether participant `index` would reuse the current publication now.
    /// A reusing frame does not service the source: the frame that produced
    /// it did, so services follow productions, not the number of outputs.
    pub(super) fn reusable(
        &self,
        index: usize,
        (lifetime, generation): (u64, u64),
        now: Instant,
    ) -> bool {
        let Some((id, canvas)) = self
            .canvases
            .of(index)
            .and_then(|id| Some((id, self.canvases.get(id)?)))
        else {
            return false;
        };
        canvas.current.as_ref().is_some_and(|current| {
            reuse_publication(
                now.saturating_duration_since(current.ready_at),
                fastest_interval(&self.slots, |slot| self.canvases.of(slot), id, now),
                !self.slots[index].progress.composition_pending(
                    lifetime,
                    generation,
                    current.publication.render_sample(),
                ),
                // A continuous source changes with every service; the age
                // bound already limits how old a reused frame is, so a
                // service between two frames must not force a production.
                canvas.changed && !self.continuous(),
            )
        })
    }

    /// Composes the current publication into `output`, producing first when the
    /// production rule says the current one cannot be reused. When the source
    /// was serviced for this frame ([`Self::service_before_frame`]), schedule
    /// the next service from the end of composition. A long production can
    /// then finish without pulling a service deadline before the next frame.
    pub(super) fn compose(
        &mut self,
        index: usize,
        gpu: &Gpu,
        output: &wgpu::Texture,
        identity: (u64, u64),
        frame: FrameTiming,
        stages: Option<&measurement::Output>,
    ) -> Result<Option<Composed>, RenderError> {
        let result = self.compose_inner(index, gpu, output, identity, frame, stages);
        result.map_err(|error| self.fail(error))
    }
    fn compose_inner(
        &mut self,
        index: usize,
        gpu: &Gpu,
        output: &wgpu::Texture,
        (lifetime, generation): (u64, u64),
        frame: FrameTiming,
        stages: Option<&measurement::Output>,
    ) -> Result<Option<Composed>, RenderError> {
        let (elapsed, serviced) = match frame {
            FrameTiming::Reuse => (None, false),
            FrameTiming::Produce { time, serviced } => (Some(time.elapsed), serviced),
            #[cfg(test)]
            FrameTiming::Unserviced => {
                let now = Instant::now();
                let time = self.frame_time(now, None, index)?;
                let reuse = self.reusable(index, (lifetime, generation), now);
                ((!reuse).then_some(time.elapsed), false)
            }
        };
        let pointer_output = self
            .camera_output()
            .then(|| [output.width(), output.height()]);
        if let Some(elapsed) = elapsed {
            self.produce(gpu, Instant::now(), elapsed, pointer_output, index)?;
        }
        let Some((canvas, current)) = self.canvases.of(index).and_then(|id| {
            let current = self.canvases.get(id)?.current.as_ref()?;
            Some((id, current))
        }) else {
            return Ok(None);
        };
        let (publication, produced_at) = (current.publication, current.produced_at);
        let measured = self
            .measurement
            .as_ref()
            .and(self.producer.as_ref())
            .and_then(|producer| measurement::Source::capture(producer, canvas));
        let producer = self
            .producer
            .as_mut()
            .expect("a current production implies a producer");
        let before = producer.production_statistics().unwrap_or_default();
        let timing = stages.map(|stages| {
            stages.begin_stage(
                measured,
                Some(publication.render_sample()),
                lifetime,
                generation,
            )
        });
        self.signals.holding(Holding::Compose);
        #[cfg(feature = "bench")]
        let started = Instant::now();
        let composed = producer.compose_current(gpu, output, publication, pointer_output, canvas);
        #[cfg(feature = "bench")]
        wlr_platform::bench::add(
            wlr_platform::bench::Counter::CompositionNanos,
            u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
        );
        self.signals.holding(Holding::Other);
        if let (Some(stages), Some(timing)) = (stages, timing) {
            stages.end_stage(measurement::OutputStage::Compose, timing);
        }
        composed?;
        let after = producer.production_statistics().unwrap_or_default();
        let compositions = after.compositions - before.compositions;
        wlr_platform::bench::add(wlr_platform::bench::Counter::Compositions, compositions);
        add_count(&mut self.totals.compositions, compositions)?;
        add_count(&mut self.totals.output_compositions[index], compositions)?;
        add_count(
            &mut self.totals.bloom_processings,
            after.bloom_processings - before.bloom_processings,
        )?;
        add_count(
            &mut self.totals.output_submissions[index],
            after.outputs - before.outputs,
        )?;
        let is_scene = matches!(producer, GroupProducer::Scene(_));
        if serviced {
            self.service.reanchor(Instant::now());
            self.publish_service();
        }
        let slot = &mut self.slots[index];
        slot.progress
            .composed(lifetime, generation, publication.render_sample());
        Ok(Some(Composed {
            publication,
            produced_at,
            demand: slot.progress.demand(),
            is_scene,
            measured,
        }))
    }

    /// Composes what participant `index` shows now once more, into a picture
    /// of `size`, and submits its copy; `None` before the first production.
    /// The source does not advance and no participant owes a present for it.
    /// A picture that does not fit beside the scene is halved until it does.
    pub(super) fn still(
        &mut self,
        index: usize,
        gpu: &Gpu,
        mut size: [u32; 2],
    ) -> Result<Option<crate::still::Still>, RenderError> {
        let (Some(producer), Some(format), Some(canvas)) =
            (self.producer.as_mut(), self.format, self.canvases.of(index))
        else {
            return Ok(None);
        };
        // The producer's own answer: a pause ends the frame the outputs
        // reuse, not the production they last composed.
        let Some(publication) = producer.publication(canvas) else {
            return Ok(None);
        };
        if let Some(budget) = &self.gpu_budget {
            let budget = budget.lock().expect("GPU reservation poisoned");
            while !budget.has_room(wlr_render::FrameReadback::gpu_bytes(size)) {
                size = size.map(|side| side / 2);
                if size.iter().any(|&side| side < MIN_STILL_SIDE) {
                    return Err(invalid("no GPU memory for a picture of the wallpaper"));
                }
            }
        }
        let picture = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("wallpaper-still"),
            size: wgpu::Extent3d {
                width: size[0],
                height: size[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        producer.compose_current(gpu, &picture, publication, None, canvas)?;
        Ok(Some(crate::still::Still {
            readback: wlr_render::FrameReadback::submit(gpu, &picture)?,
            size,
        }))
    }

    /// Produces the canvas participant `index` composes. `camera`: the size
    /// of the output whose pointer drives the camera ([`Self::camera_output`]).
    fn produce(
        &mut self,
        gpu: &Gpu,
        produced_at: Instant,
        elapsed: Duration,
        camera: Option<[u32; 2]>,
        index: usize,
    ) -> Result<(), RenderError> {
        if self.producer.is_none() {
            return Err(invalid("no shared source was admitted"));
        }
        let id = self
            .canvases
            .of(index)
            .ok_or_else(|| invalid("a shared participant without a canvas cannot produce"))?;
        let epoch = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|error| invalid(&error.to_string()))?
                .as_millis(),
        )
        .map_err(|_| invalid("scene epoch overflows milliseconds"))?;
        let frame_interval = self.particle_frame_interval(produced_at);
        let planned = self
            .planned_interval()
            .map(|wall| crate::playback_rate::media_span(self.clock.rate(), wall));
        let producer = self
            .producer
            .as_mut()
            .expect("checked above: production needs a producer");
        // Script service keeps its cadence even if the fastest surface stalls.
        if let GroupProducer::Scene(scene) = producer {
            let renderer = scene.renderer_mut();
            renderer.set_frame_interval(frame_interval);
            if let Some(planned) = planned {
                renderer.set_planned_interval(planned);
            }
        }
        let timing = self
            .measurement
            .as_ref()
            .map(|run| run.begin_stage(producer));
        let canvas = self
            .canvases
            .get_mut(id)
            .expect("a participant's canvas is open (`Canvases::sync`)");
        canvas.current = None;
        let moving = producer.continuous();
        self.signals.holding(Holding::Produce);
        #[cfg(feature = "bench")]
        let started = Instant::now();
        let production =
            producer.produce(gpu, elapsed, epoch, camera, self.gpu_budget.as_deref(), id);
        #[cfg(feature = "bench")]
        wlr_platform::bench::add(
            wlr_platform::bench::Counter::ProductionNanos,
            u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
        );
        self.signals.holding(Holding::Other);
        if let (Some(run), Some(timing)) = (self.measurement.as_mut(), timing) {
            run.end_stage(measurement::SourceStage::PrepareLayers, timing);
        }
        let Some(production) = production? else {
            // The first hardware frame was rejected. Keep servicing the source
            // while its CPU replacement warms up and leave the output untouched.
            canvas.ready = false;
            return Ok(());
        };
        let publication = production.publication;
        let statistics = production.statistics;
        add_count(&mut self.totals.productions, statistics.productions)?;
        // The shared summary counts every composition of the production:
        // the prefix here and each output composition in `compose`.
        add_count(&mut self.totals.compositions, statistics.compositions)?;
        add_count(&mut self.totals.effect_passes, statistics.effect_passes)?;
        add_count(
            &mut self.totals.particle_snapshots,
            statistics.particle_snapshots,
        )?;
        canvas.current = Some(Current {
            publication,
            #[cfg(all(test, feature = "bench"))]
            elapsed,
            produced_at,
            ready_at: Instant::now(),
        });
        canvas.changed = false;
        if moving && !self.continuous() {
            // Outputs present a continuous source on their own schedule, without
            // a demand. This frame stopped it, so each output now owes it once.
            let mut stopped = CanvasSet::default();
            stopped.insert(id)?;
            for slot in self.canvases.slots_of(&stopped) {
                self.slots[slot].progress.invalidate()?;
            }
            self.signals.notify(Some(index));
        }
        self.poll_measurement();
        Ok(())
    }

    /// An actual native present is a fact even when its publication is stale:
    /// scripts and the native counter always see it. Only the matching latest
    /// receipt clears the member's demand. Returns whether it did.
    /// `accepted`: the manager took it as the first present of the current
    /// submission identity (always for an unmanaged or group output).
    pub(super) fn presented(
        &mut self,
        index: usize,
        receipt: Receipt,
        (lifetime, generation): (u64, u64),
        at: Instant,
        accepted: bool,
    ) -> Result<bool, RenderError> {
        if let Some(producer) = self.producer.as_mut() {
            producer.presented(receipt.publication, accepted);
        }
        if let Err(error) = add_count(&mut self.totals.native_presented[index], 1) {
            return Err(self.fail(error));
        }
        let slot = &mut self.slots[index];
        slot.cadence.presented(at);
        Ok(slot.progress.acknowledge(receipt, lifetime, generation))
    }

    /// This output's observed presentation interval.
    pub(super) fn interval(&self, index: usize) -> Duration {
        self.slots[index].cadence.interval()
    }

    pub(super) fn demand(&self, index: usize) -> u64 {
        self.slots[index].progress.demand()
    }

    /// Whether the composing output drives the camera: a source of one
    /// output advances it before each production. Several outputs pass
    /// pointer input through and keep the camera centred (decision
    /// `video/parallax-in-shared-passthrough`).
    fn camera_output(&self) -> bool {
        self.slots.len() == 1
    }

    /// Surface-local pointer input of output `index` (`None`: input stopped,
    /// the held sample is dropped). Only the one output of a source of one
    /// drives a Scene camera; a Web page takes every output's pointer in the
    /// view that output composes.
    pub(super) fn surface_input(
        &mut self,
        index: usize,
        event: Option<wlr_platform::SurfaceInputEvent>,
    ) -> Result<(), RenderError> {
        let sole_output = self.camera_output();
        let Some(producer) = self.producer.as_mut() else {
            return Ok(());
        };
        let result = producer.surface_input(index, sole_output, event);
        result.map_err(|error| self.fail(error))
    }

    /// Output `index` attached or resized its surface to `size`. A Web source
    /// follows it with the view of that viewport; a change of canvases or
    /// readiness then asks the outputs composing the changed canvases for a
    /// new composition, as a service does.
    pub(super) fn surface_size(
        &mut self,
        index: usize,
        size: wlr_platform::SurfaceSize,
    ) -> Result<(), RenderError> {
        let result = self.surface_size_inner(index, size);
        result.map_err(|error| self.fail(error))
    }
    fn surface_size_inner(
        &mut self,
        index: usize,
        size: wlr_platform::SurfaceSize,
    ) -> Result<(), RenderError> {
        let Some(producer) = self.producer.as_mut() else {
            return Ok(());
        };
        if !producer.surface_size(index, size)? {
            return Ok(());
        }
        follow_canvases(producer, &mut self.canvases, &mut self.slots)?;
        let ready_changed = follow_readiness(producer, &mut self.canvases)?;
        self.canvases_changed(&ready_changed)
    }

    /// The source identity and upload count the measured independent output
    /// `index` claims for its canvas under renderer generation `renderer`
    /// (one-presenter step 3e).
    pub(super) fn measurement_source(
        &self,
        renderer: u64,
        index: usize,
    ) -> Result<(wlr_platform::measurement::SourceIdentity, u64), wlr_platform::measurement::Fault>
    {
        use wlr_platform::measurement::Fault;
        let canvas = self.canvases.of(index).ok_or(Fault::CaptureFailed)?;
        self.producer
            .as_ref()
            .ok_or(Fault::CaptureFailed)?
            .measurement_source(renderer, canvas)
    }

    /// Reads a measurement endpoint of what each output's canvas shows; the
    /// canvases are sampled only when the run reads one.
    fn poll_measurement(&mut self) {
        if let (Some(run), Some(producer)) = (self.measurement.as_mut(), self.producer.as_ref())
            && run.due()
        {
            let (sources, uploads) = measured_sources(producer, &self.canvases, self.slots.len());
            run.poll(sources, uploads, &self.totals);
        }
    }

    fn member_lost(&mut self, index: usize) {
        if let Some(run) = &mut self.measurement {
            run.member_lost(index);
        }
    }

    /// Clears the slot of a participant that left. The producer hears it
    /// first, and the canvases follow at once: a Web view nobody composes
    /// any more closes with its canvas (decision `shared/source-canvases`).
    fn detach(&mut self, index: usize, now: Instant) -> Result<(), RenderError> {
        let left = self.member_left(index);
        let slot = &mut self.slots[index];
        slot.attached = false;
        slot.bootstrap_candidate = false;
        slot.active = false;
        slot.cadence.interrupt();
        self.refresh_owner();
        let paused = self.sync_pause(now);
        left.and(paused)
    }

    /// Tells the producer that participant `index` left and follows its
    /// canvases.
    fn member_left(&mut self, index: usize) -> Result<(), RenderError> {
        let result = self.member_left_inner(index);
        result.map_err(|error| self.fail(error))
    }
    fn member_left_inner(&mut self, index: usize) -> Result<(), RenderError> {
        let Some(producer) = self.producer.as_mut() else {
            return Ok(());
        };
        producer.member_left(index)?;
        follow_canvases(producer, &mut self.canvases, &mut self.slots)
    }

    /// Retires the source after its last participant left.
    fn finish(&mut self) -> Completion {
        let members = self.slots.len();
        let mut failure = self.failure.take();
        let mut measurement = self.measurement.take();
        let mut producer = self.producer.take();
        if let (Some(run), Some(producer)) = (&mut measurement, &producer) {
            let (sources, uploads) = measured_sources(producer, &self.canvases, members);
            run.final_source(sources, uploads, &self.totals);
        }
        let cleanup = producer.as_mut().map_or(Ok(()), GroupProducer::shutdown);
        let source_cleanup_confirmed = Cleanup::retired(&cleanup) && !self.preparation_unretired;
        if let Some(group) = &self.control {
            group.source_retired(source_cleanup_confirmed);
            if let Some(control) = &self.management
                && let Err(error) = control.shared_source_retired(source_cleanup_confirmed)
            {
                failure.get_or_insert_with(|| {
                    invalid(&format!("source retirement notification: {error:#}"))
                });
            }
        }
        let summary = Summary {
            totals: self.totals,
            members,
            uploads: producer
                .as_ref()
                .and_then(GroupProducer::source_upload_count),
        };
        let result = match (failure, cleanup) {
            (None, result) => result.map_err(|cleanup| cleanup.error),
            (Some(primary), Ok(())) => Err(primary),
            (Some(primary), Err(cleanup)) => Err(RenderError::Initialization(format!(
                "{primary}; source cleanup: {}",
                cleanup.error
            ))),
        };
        Completion {
            result,
            measurement,
            cleanup_clean: source_cleanup_confirmed,
            summary,
        }
    }
}

/// The identity the canvas of each of the `members` participants of
/// `producer` shows and the source's upload count, as a measurement endpoint
/// reads them.
fn measured_sources(
    producer: &GroupProducer,
    canvases: &Canvases,
    members: usize,
) -> ([Option<measurement::Source>; MAX_MEMBERS], Option<u64>) {
    let sources = std::array::from_fn(|index| {
        (index < members)
            .then(|| canvases.of(index))
            .flatten()
            .and_then(|canvas| measurement::Source::capture(producer, canvas))
    });
    (sources, producer.source_upload_count())
}

/// Lock-free signals between participants: Platform-loop wakers, per-slot
/// "source changed" marks, the service clock and its owner.
pub(super) struct SourceSignals {
    participants: Mutex<[Option<Waker>; MAX_MEMBERS]>,
    /// Set when the source changed in a way participant `i` has not exchanged
    /// yet; its next `update` then waits for the lock instead of skipping it.
    stale: [AtomicBool; MAX_MEMBERS],
    /// Mirrors of the service clock for the dispatch wait; [`NO_SERVICE`]
    /// while the source has no deadline.
    next_service: AtomicU64,
    /// A preparation the source owns ended: the next participant update
    /// services the source even without a deadline.
    service_requested: AtomicBool,
    /// Set from the pause edge to the resume: only a paused source is woken
    /// by [`Self::preparation_waker`]; a running one polls its work on its
    /// own cadence, so script events and preparation ends change nothing there.
    paused: AtomicBool,
    service_interval_ns: AtomicU64,
    owner: AtomicUsize,
    origin: Instant,
    /// What the lock holder is doing, for the bench's lock-wait attribution.
    #[cfg(feature = "bench")]
    holding: std::sync::atomic::AtomicU8,
}

/// Lock-holder activity a blocked participant's wait is attributed to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Holding {
    /// Service, exchange, ACK or teardown.
    Other = 0,
    Produce = 1,
    Compose = 2,
}

impl Default for SourceSignals {
    fn default() -> Self {
        Self {
            participants: Mutex::default(),
            stale: std::array::from_fn(|_| AtomicBool::new(false)),
            next_service: AtomicU64::new(0),
            service_requested: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            service_interval_ns: AtomicU64::new(DEFAULT_SERVICE_INTERVAL_NS),
            owner: AtomicUsize::new(0),
            origin: Instant::now(),
            #[cfg(feature = "bench")]
            holding: std::sync::atomic::AtomicU8::new(Holding::Other as u8),
        }
    }
}

impl SourceSignals {
    pub(super) fn join(&self, index: usize, waker: Waker) {
        self.participants.lock().expect("source wake list poisoned")[index] = Some(waker);
    }
    pub(super) fn leave(&self, index: usize) {
        let waker = self.participants.lock().expect("source wake list poisoned")[index].take();
        // A Waker's destructor may re-enter; never drop it under the lock.
        drop(waker);
    }

    /// Marks every participant except `except` stale and wakes it.
    pub(super) fn notify(&self, except: Option<usize>) {
        wlr_platform::bench::count(wlr_platform::bench::Counter::ControlWakes);
        for (index, stale) in self.stale.iter().enumerate() {
            if Some(index) != except {
                stale.store(true, Ordering::Release);
            }
        }
        let participants = self
            .participants
            .lock()
            .expect("source wake list poisoned")
            .clone();
        for (index, waker) in participants.iter().enumerate() {
            if Some(index) != except
                && let Some(waker) = waker
            {
                waker.wake_by_ref();
            }
        }
    }

    /// Whether participant `index` was marked stale since its last call.
    pub(super) fn take_stale(&self, index: usize) -> bool {
        self.stale[index].swap(false, Ordering::AcqRel)
    }

    pub(super) fn mark_stale(&self, index: usize) {
        self.stale[index].store(true, Ordering::Release);
    }

    /// Wakes one participant, the service owner if it has joined, else the
    /// first that has, and marks it stale so its update takes the source.
    fn wake_one(&self) {
        let wake = {
            let participants = self.participants.lock().expect("source wake list poisoned");
            let owner = self.owner();
            participants[owner]
                .as_ref()
                .map(|waker| (owner, waker.clone()))
                .or_else(|| {
                    participants.iter().enumerate().find_map(|(index, waker)| {
                        waker.as_ref().map(|waker| (index, waker.clone()))
                    })
                })
        };
        // Woken outside the lock: a waker may re-enter the wake list.
        if let Some((index, waker)) = wake {
            self.mark_stale(index);
            waker.wake();
        }
    }

    /// One participant is enough to apply the group's mute to the source.
    pub(super) fn desktop_mute_waker(self: &Arc<Self>) -> Waker {
        struct DesktopMuteWake(Arc<SourceSignals>);
        impl Wake for DesktopMuteWake {
            fn wake(self: Arc<Self>) {
                self.wake_by_ref();
            }

            fn wake_by_ref(self: &Arc<Self>) {
                self.0.wake_one();
            }
        }
        Waker::from(Arc::new(DesktopMuteWake(Arc::clone(self))))
    }

    /// On a paused source, requests one service and wakes every participant:
    /// paused work the source does not poll has ended (a preparation, a script
    /// event). Whichever participant updates first services it; one whose
    /// surface is lost leaves the request to the others. On a running source
    /// it does nothing. Work that ended before the pause edge is taken by the
    /// edge's own service, so nothing is lost while it is disarmed.
    pub(super) fn preparation_waker(self: &Arc<Self>) -> Waker {
        struct PreparationWake(Arc<SourceSignals>);
        impl Wake for PreparationWake {
            fn wake(self: Arc<Self>) {
                self.wake_by_ref();
            }

            fn wake_by_ref(self: &Arc<Self>) {
                if !self.0.paused.load(Ordering::Acquire) {
                    return;
                }
                self.0.service_requested.store(true, Ordering::Release);
                self.0.notify(None);
            }
        }
        Waker::from(Arc::new(PreparationWake(Arc::clone(self))))
    }

    /// Arms the preparation waker from the pause edge (before its service)
    /// and disarms it with its request on the resume.
    fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
        if !paused {
            self.service_requested.store(false, Ordering::Release);
        }
    }

    /// Whether a service was requested since the last call.
    pub(super) fn take_service_request(&self) -> bool {
        self.service_requested.swap(false, Ordering::AcqRel)
    }

    pub(super) fn publish_service(&self, deadline: Option<Instant>, interval: Duration) {
        let interval_ns = u64::try_from(interval.as_nanos()).unwrap_or(u64::MAX);
        // A deadline beyond the mirror's range is as far as no deadline.
        let deadline_ns = deadline.map_or(NO_SERVICE, |deadline| {
            u64::try_from(deadline.saturating_duration_since(self.origin).as_nanos())
                .unwrap_or(NO_SERVICE)
        });
        self.service_interval_ns
            .store(interval_ns, Ordering::Release);
        self.next_service.store(deadline_ns, Ordering::Release);
    }

    /// The mirrored service deadline; `None` while the source sleeps.
    pub(super) fn next_service(&self) -> Option<Instant> {
        match self.next_service.load(Ordering::Acquire) {
            NO_SERVICE => None,
            deadline_ns => Some(self.origin + Duration::from_nanos(deadline_ns)),
        }
    }

    pub(super) fn service_interval(&self) -> Duration {
        Duration::from_nanos(self.service_interval_ns.load(Ordering::Acquire))
    }

    fn set_owner(&self, index: usize) {
        self.owner.store(index, Ordering::Relaxed);
    }

    pub(super) fn owner(&self) -> usize {
        self.owner.load(Ordering::Relaxed)
    }

    /// Records what the lock holder does now (bench builds only).
    #[inline(always)]
    pub(super) fn holding(&self, activity: Holding) {
        #[cfg(feature = "bench")]
        self.holding.store(activity as u8, Ordering::Relaxed);
        #[cfg(not(feature = "bench"))]
        let _ = activity;
    }

    #[cfg(feature = "bench")]
    fn holder(&self) -> Holding {
        match self.holding.load(Ordering::Relaxed) {
            1 => Holding::Produce,
            2 => Holding::Compose,
            _ => Holding::Other,
        }
    }
}

/// Source-level edges (stop, group policy) wake every participant's loop and
/// mark it stale, so each services the source or its own state.
impl Wake for SourceSignals {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.notify(None);
    }
}

/// The shared source handle every participant holds.
pub(super) struct SharedSource {
    core: Mutex<SourceCore>,
    signals: Arc<SourceSignals>,
    members: Mutex<Membership>,
    /// Set once by the retiring participant; the run owner takes it.
    completion: Mutex<Option<Completion>>,
}

#[derive(Default)]
struct Membership {
    joined: [bool; MAX_MEMBERS],
    retired: bool,
}

impl SharedSource {
    pub(super) fn new(core: SourceCore) -> Self {
        let signals = Arc::clone(&core.signals);
        Self {
            core: Mutex::new(core),
            signals,
            members: Mutex::default(),
            completion: Mutex::new(None),
        }
    }

    pub(super) fn signals(&self) -> &SourceSignals {
        &self.signals
    }

    /// Blocks for the source. In bench builds the wait is counted; production
    /// builds take the plain lock.
    pub(super) fn lock(&self) -> MutexGuard<'_, SourceCore> {
        #[cfg(feature = "bench")]
        {
            use wlr_platform::bench::{Counter, add, count};
            count(Counter::RendererLockWaits);
            match self.core.try_lock() {
                Ok(core) => return core,
                Err(TryLockError::Poisoned(_)) => panic!("{POISONED}"),
                Err(TryLockError::WouldBlock) => {}
            }
            // The activity seen when the wait begins is its cause.
            let cause = self.signals.holder();
            let started = Instant::now();
            let core = self.core.lock().expect(POISONED);
            let waited = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
            add(Counter::RendererLockWaitNanos, waited);
            match cause {
                Holding::Produce => add(Counter::RendererLockWaitProduceNanos, waited),
                Holding::Compose => add(Counter::RendererLockWaitComposeNanos, waited),
                Holding::Other => {}
            }
            count(wlr_platform::bench::lock_wait_bucket(waited));
            core
        }
        #[cfg(not(feature = "bench"))]
        self.core.lock().expect(POISONED)
    }

    /// `None` when another participant holds the source; it does the work.
    pub(super) fn try_lock(&self) -> Option<MutexGuard<'_, SourceCore>> {
        match self.core.try_lock() {
            Ok(core) => Some(core),
            Err(TryLockError::WouldBlock) => None,
            Err(TryLockError::Poisoned(_)) => panic!("{POISONED}"),
        }
    }

    /// Blocks for the source unless it is poisoned. Only for teardown that
    /// must not panic (a participant dropped during unwinding).
    pub(super) fn lock_unless_poisoned(&self) -> Option<MutexGuard<'_, SourceCore>> {
        self.core.lock().ok()
    }

    pub(super) fn poisoned(&self) -> bool {
        self.core.is_poisoned()
    }

    pub(super) fn next_service(&self) -> Option<Instant> {
        self.signals.next_service()
    }

    /// Takes slot `index` for one participant (an output thread). A source
    /// that already retired takes no new participant: the group has ended.
    pub(super) fn join(&self, index: usize) -> Result<(), RenderError> {
        let mut members = self.members.lock().expect("source membership poisoned");
        if members.retired {
            return Err(invalid("shared source already retired"));
        }
        let slot = members
            .joined
            .get_mut(index)
            .ok_or_else(|| invalid("shared output index exceeds four outputs"))?;
        if std::mem::replace(slot, true) {
            return Err(invalid("shared output slot already has a participant"));
        }
        Ok(())
    }

    /// Leaves the source: the participant's loss is counted and its slot
    /// cleared. The last participant retires the source; the completion is kept
    /// for the run owner. During unwinding a poisoned source is left alone
    /// (решение `shared/poisoned-lock-panics`: the group falls anyway, and a second panic would abort).
    pub(super) fn leave(&self, index: usize) -> Result<(), RenderError> {
        let unwinding = std::thread::panicking();
        {
            let mut core = if unwinding {
                match self.lock_unless_poisoned() {
                    Some(core) => core,
                    None => return Ok(()),
                }
            } else {
                self.lock()
            };
            core.member_lost(index);
            // A producer or pause failure here is the source's failure (kept by `fail`)
            // and reaches the completion; the slot must still be freed, or
            // the source would never retire.
            let _ = core.detach(index, Instant::now());
        }
        self.signals.leave(index);
        let last = {
            let mut members = self.members.lock().expect("source membership poisoned");
            members.joined[index] = false;
            let last = !members.joined.iter().any(|member| *member);
            if last {
                members.retired = true;
            }
            last
        };
        if last { self.retire(unwinding) } else { Ok(()) }
    }

    fn retire(&self, unwinding: bool) -> Result<(), RenderError> {
        let completion = {
            let mut core = if unwinding {
                match self.lock_unless_poisoned() {
                    Some(core) => core,
                    None => return Ok(()),
                }
            } else {
                self.lock()
            };
            core.finish()
        };
        let result = completion
            .result
            .as_ref()
            .map(|_| ())
            .map_err(|error| invalid(&error.to_string()));
        *self.completion.lock().expect("source completion poisoned") = Some(completion);
        result
    }

    pub(super) fn take_completion(&self) -> Option<Completion> {
        self.completion
            .lock()
            .expect("source completion poisoned")
            .take()
    }
}

#[cfg(test)]
#[path = "source_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/shared_host/live_script.rs"]
mod live_script_tests;
