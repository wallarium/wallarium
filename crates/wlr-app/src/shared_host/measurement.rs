//! Opt-in counters and bounded actual-present timestamps; no rendering authority.
use super::{Totals, canvas::CanvasId, invalid, producer::GroupProducer};
use crate::{measurement::Clock, scene_producer::SceneProducer};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use wlr_platform::{
    MeasurementSubmission, VisualBinding,
    measurement::{
        CapturedEndpoint, ClockDomain, Fault, Loss, MAX_SUBMISSION_STAMPS, MeasurementIdentity,
        MonotonicStamp, NativeCounters, ReadBracket, SourceIdentity,
    },
};
use wlr_render::{RenderError, shared_scene::Publication};

const EXPORT_BYTES: usize = 4 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Script {
    generation: u64,
    configuration_revision: u64,
    transaction_revision: u64,
    ready: bool,
    degraded: bool,
    published: bool,
}

/// The source identity an output's canvas shows, sampled after update and
/// before preparation. A Scene shows one renderer to every output; a Web
/// source shows each output the view of its viewport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Source {
    /// Animation transaction and historical publication flags are diagnostics only.
    Scene {
        renderer: u64,
        identity: Option<SourceIdentity>,
        script: Option<Script>,
    },
    /// The identity of the paint of the view (`WebProducer::measurement_source`).
    Web(SourceIdentity),
}

impl Source {
    /// The identity `canvas` of `producer` shows; `None` for a Video, which
    /// is not measured, and for a Web canvas without an attributable paint.
    pub(super) fn capture(producer: &GroupProducer, canvas: CanvasId) -> Option<Self> {
        match producer {
            GroupProducer::Scene(scene) => Some(Self::scene(scene)),
            GroupProducer::Web(web) => web
                .measurement_source(canvas)
                .ok()
                .map(|(identity, _)| Self::Web(identity)),
            GroupProducer::Video(_) => None,
        }
    }
    fn scene(producer: &SceneProducer) -> Self {
        Self::Scene {
            renderer: producer.measurement_renderer_generation(),
            identity: producer.measurement_source_identity(),
            script: producer.measurement_script_binding().map(|binding| Script {
                generation: binding.generation,
                configuration_revision: binding.configuration_revision,
                transaction_revision: binding.transaction_revision,
                ready: binding.ready,
                degraded: binding.degraded,
                published: binding.published,
            }),
        }
    }
    fn healthy(self) -> bool {
        match self {
            Self::Scene {
                renderer,
                identity,
                script,
            } => {
                renderer != 0
                    && identity.is_some()
                    && script.is_none_or(|script| script.ready && !script.degraded)
            }
            Self::Web(_) => true,
        }
    }
    fn matches(self, other: Self) -> bool {
        let configuration = |script: Option<Script>| {
            script.map(|script| (script.generation, script.configuration_revision))
        };
        self.healthy()
            && other.healthy()
            && match (self, other) {
                (
                    Self::Scene {
                        renderer,
                        identity,
                        script,
                    },
                    Self::Scene {
                        renderer: other_renderer,
                        identity: other_identity,
                        script: other_script,
                    },
                ) => {
                    renderer == other_renderer
                        && identity == other_identity
                        && configuration(script) == configuration(other_script)
                }
                (Self::Web(identity), Self::Web(other)) => identity == other,
                (Self::Scene { .. }, Self::Web(_)) | (Self::Web(_), Self::Scene { .. }) => false,
            }
    }
    fn json(self) -> Value {
        let (renderer, identity, script) = match self {
            Self::Scene {
                renderer,
                identity,
                script,
            } => (renderer, identity, script),
            Self::Web(identity) => {
                return json!({"source":crate::measurement::source_json(identity)});
            }
        };
        let identity = match identity {
            Some(SourceIdentity::Scene { session, revision }) => {
                json!({"kind":"scene","session":session,"configuration_revision":revision})
            }
            _ => json!({"status":"UNKNOWN"}),
        };
        json!({"renderer_generation":renderer,"source":identity,
            "script_observation":script.map(|script| json!({
                "generation":script.generation,"configuration_revision":script.configuration_revision,
                "transaction_revision_diagnostic":script.transaction_revision,"ready":script.ready,
                "degraded":script.degraded,"historically_published_diagnostic":script.published,
                "binding":"observed before prepare and carried with actual output receipt; not an atomic script commit proof"}))})
    }
}

/// Existing calls only: a lifetime diagnostic, independent of endpoint validity.
#[derive(Clone, Copy)]
pub(super) enum SourceStage {
    Update = 0,
    PrepareLayers = 1,
}
#[derive(Clone, Copy)]
pub(super) enum OutputStage {
    Compose = 0,
    Acquire = 1,
    Present = 2,
}

#[derive(Clone, Copy)]
struct StageContext {
    source_before_call: Option<Source>,
    render_sample: Option<[u64; 2]>,
    lane_lifetime: Option<u64>,
    surface_generation: Option<u64>,
}

pub(super) struct StageStart {
    before: Result<MonotonicStamp, Fault>,
    context: StageContext,
}

#[derive(Clone, Copy)]
struct SlowestCall {
    bracket: ReadBracket,
    context: StageContext,
}

#[derive(Default)]
struct StageDuration {
    calls: u64,
    samples: u64,
    sum_ns: u64,
    max_ns: u64,
    slowest: Option<SlowestCall>,
    loss: Loss,
}

impl StageDuration {
    fn record(&mut self, start: StageStart, after: Result<MonotonicStamp, Fault>) {
        let Some(calls) = self.calls.checked_add(1) else {
            lose(&mut self.loss, Fault::CounterOverflow);
            return;
        };
        self.calls = calls;
        let result = (|| {
            let bracket = ReadBracket::new(start.before?, after?)?;
            let duration = bracket.after().ns() - bracket.before().ns();
            let samples = self.samples.checked_add(1).ok_or(Fault::CounterOverflow)?;
            let sum = self
                .sum_ns
                .checked_add(duration)
                .ok_or(Fault::CounterOverflow)?;
            self.samples = samples;
            self.sum_ns = sum;
            if self.slowest.is_none() || duration > self.max_ns {
                self.max_ns = duration;
                self.slowest = Some(SlowestCall {
                    bracket,
                    context: start.context,
                });
            }
            Ok(())
        })();
        if let Err(fault) = result {
            lose(&mut self.loss, fault);
        }
    }
    fn json(&self) -> Value {
        json!({"status":if self.loss.first_fault.is_some() || self.loss.count_overflow { "UNKNOWN" } else { "LIFETIME_DIAGNOSTIC_ONLY" },
            "returned_calls":self.calls,"valid_duration_samples":self.samples,"sum_ns":self.sum_ns,"max_ns":self.slowest.map(|_| self.max_ns),
            "max_call":self.slowest.map(|call| json!({
                "begin_ns":call.bracket.before().ns(),"end_ns":call.bracket.after().ns(),
                "source_before_call":call.context.source_before_call.map(Source::json),
                "render_publication_diagnostic":call.context.render_sample,
                "lane_lifetime":call.context.lane_lifetime,"lane_surface_generation":call.context.surface_generation})),
            "loss":loss_json(self.loss)})
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Counters {
    pub proxy_attempts: u64,
    pub platform_updates: u64,
    pub acquire_attempts: u64,
    pub compositions: u64,
    pub queue_submissions: u64,
    pub presented: u64,
    pub dropped: u64,
    pub stale_acquired: u64,
    pub stale_acks: u64,
    pub generation_changes: u64,
    pub timeouts: u64,
    pub occluded: u64,
    pub outdated: u64,
    pub surface_lost: u64,
    pub member_losses: u64,
}

impl Counters {
    fn values(self) -> [u64; 15] {
        [
            self.proxy_attempts,
            self.platform_updates,
            self.acquire_attempts,
            self.compositions,
            self.queue_submissions,
            self.presented,
            self.dropped,
            self.stale_acquired,
            self.stale_acks,
            self.generation_changes,
            self.timeouts,
            self.occluded,
            self.outdated,
            self.surface_lost,
            self.member_losses,
        ]
    }
    fn json(self) -> Value {
        json!({"proxy_present_attempts":self.proxy_attempts,"platform_updates":self.platform_updates,
            "native_acquire_attempts":self.acquire_attempts,"scene_compositions":self.compositions,
            "output_queue_submissions":self.queue_submissions,"native_presented_not_scanout":self.presented,
            "dropped_owned_frames":self.dropped,"stale_acquired":self.stale_acquired,
            "stale_acks":self.stale_acks,"surface_generation_changes":self.generation_changes,
            "acquire_timeouts":self.timeouts,"occluded":self.occluded,"outdated":self.outdated,
            "surface_lost":self.surface_lost,"member_losses":self.member_losses})
    }
}

#[derive(Clone, Copy, Debug)]
struct Present {
    stamp: MonotonicStamp,
    source: Source,
    visual: VisualBinding,
    lifetime: u64,
    generation: u64,
    render_sample: [u64; 2],
}

#[derive(Clone, Copy, Debug, Default)]
struct Snapshot {
    counters: Counters,
    visual: Option<VisualBinding>,
    first_present: Option<Present>,
    last_present: Option<Present>,
    loss: Loss,
    lifetime: u64,
    generation: u64,
    retired: bool,
}

struct Trace {
    snapshot: Snapshot,
    stamps: Vec<u64>,
    stages: [StageDuration; 3],
}

fn lose(loss: &mut Loss, fault: Fault) {
    loss.first_fault.get_or_insert(fault);
    match loss.fault_count.checked_add(1) {
        Some(count) => loss.fault_count = count,
        None => loss.count_overflow = true,
    }
}

/// Shared only for short counter copies/commits, never while acquire/present runs.
#[derive(Clone)]
pub(super) struct Output {
    clock: Clock,
    trace: Arc<Mutex<Trace>>,
}

impl Output {
    fn new(clock: Clock) -> Result<Self, RenderError> {
        let mut stamps = Vec::new();
        stamps
            .try_reserve_exact(MAX_SUBMISSION_STAMPS)
            .map_err(|error| invalid(&format!("measurement timestamp allocation: {error}")))?;
        Ok(Self {
            clock,
            trace: Arc::new(Mutex::new(Trace {
                snapshot: Snapshot::default(),
                stamps,
                stages: std::array::from_fn(|_| StageDuration::default()),
            })),
        })
    }
    pub(super) fn begin_stage(
        &self,
        source: Option<Source>,
        render_sample: Option<[u64; 2]>,
        lifetime: u64,
        generation: u64,
    ) -> StageStart {
        StageStart {
            before: self.clock.read(),
            context: StageContext {
                source_before_call: source,
                render_sample,
                lane_lifetime: Some(lifetime),
                surface_generation: Some(generation),
            },
        }
    }
    pub(super) fn end_stage(&self, stage: OutputStage, start: StageStart) {
        // Read before taking any measurement lock; the native call has returned.
        let after = self.clock.read();
        self.trace
            .lock()
            .expect("measurement counters poisoned")
            .stages[stage as usize]
            .record(start, after);
    }
    pub(super) fn count(&self, field: fn(&mut Counters) -> &mut u64) {
        let mut trace = self.trace.lock().expect("measurement counters poisoned");
        let value = field(&mut trace.snapshot.counters);
        match value.checked_add(1) {
            Some(next) => *value = next,
            None => lose(&mut trace.snapshot.loss, Fault::CounterOverflow),
        }
    }
    #[cfg(test)]
    pub(super) fn member_losses(&self) -> u64 {
        self.trace
            .lock()
            .expect("measurement counters poisoned")
            .snapshot
            .counters
            .member_losses
    }
    pub(super) fn invalidate(&self, fault: Fault) {
        lose(
            &mut self
                .trace
                .lock()
                .expect("measurement counters poisoned")
                .snapshot
                .loss,
            fault,
        );
    }
    pub(super) fn visual(&self, visual: VisualBinding) {
        let mut trace = self.trace.lock().expect("measurement counters poisoned");
        if trace.snapshot.visual.is_some_and(|old| old != visual) {
            lose(&mut trace.snapshot.loss, Fault::IdentityChanged);
        }
        trace.snapshot.visual = Some(visual);
    }
    pub(super) fn generation(&self, lifetime: u64, generation: u64) {
        let mut trace = self.trace.lock().expect("measurement counters poisoned");
        trace.snapshot.lifetime = lifetime;
        trace.snapshot.generation = generation;
    }
    pub(super) fn retire(&self) {
        let mut trace = self.trace.lock().expect("measurement counters poisoned");
        trace.snapshot.retired = true;
        trace.snapshot.generation = 0;
    }
    /// Called immediately after queue.present returns, on its native lane.
    pub(super) fn presented(
        &self,
        source: Option<Source>,
        publication: Publication,
        lifetime: u64,
        generation: u64,
        timing: StageStart,
    ) {
        // One immediate read is both the actual present return stamp and stage
        // end. Neither duration nor native-present time includes observer locks.
        let stamp = self.clock.read();
        let mut trace = self.trace.lock().expect("measurement counters poisoned");
        trace.stages[OutputStage::Present as usize].record(timing, stamp);
        match trace.snapshot.counters.presented.checked_add(1) {
            Some(next) => trace.snapshot.counters.presented = next,
            None => lose(&mut trace.snapshot.loss, Fault::CounterOverflow),
        }
        let result = (|| {
            let stamp = stamp?;
            let source = source.ok_or(Fault::CaptureFailed)?;
            if !source.healthy() {
                return Err(Fault::IdentityChanged);
            }
            let visual = trace.snapshot.visual.ok_or(Fault::CaptureFailed)?;
            if trace.snapshot.last_present.is_some_and(|old| {
                old.stamp.domain() != stamp.domain() || old.stamp.ns() >= stamp.ns()
            }) {
                return Err(Fault::TimeOrder);
            }
            let sample = Present {
                stamp,
                source,
                visual,
                lifetime,
                generation,
                render_sample: publication.render_sample(),
            };
            trace.snapshot.first_present.get_or_insert(sample);
            trace.snapshot.last_present = Some(sample);
            retain_stamp(&mut trace.stamps, stamp.ns())?;
            Ok(())
        })();
        if let Err(fault) = result {
            lose(&mut trace.snapshot.loss, fault);
        }
    }
}

/// The measured-run hooks of an independent output for one surface lifetime
/// (`Presenter::capture_measurement_endpoint`, `measurement_submission`).
/// The platform loop's observer session owns the evidence and reads the
/// output's endpoint and submission through these hooks.
pub(super) struct Probe {
    clock: Clock,
    /// This surface lifetime's checked renderer generation; `None` once the
    /// process counter overflowed.
    renderer_generation: Option<u64>,
    visual: Option<VisualBinding>,
    /// The source identity of the last presented (or, at attach, current) frame.
    source: Option<SourceIdentity>,
    submitted: Option<MeasurementSubmission>,
}

impl Probe {
    pub(super) fn new(clock: Clock) -> Self {
        /// Renderer generations of measured surface lifetimes in this process.
        static PROBE_RENDERER: AtomicU64 = AtomicU64::new(0);
        let renderer_generation = PROBE_RENDERER
            .try_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                value.checked_add(1)
            })
            .ok()
            .map(|value| value + 1);
        Self {
            clock,
            renderer_generation,
            visual: None,
            source: None,
            submitted: None,
        }
    }

    pub(super) fn renderer_generation(&self) -> Option<u64> {
        self.renderer_generation
    }

    pub(super) fn visual(&mut self, binding: VisualBinding) {
        self.visual = Some(binding);
    }

    /// The source identity of the frame being presented (`Err`: none can be
    /// claimed, such as a scene with scripts).
    pub(super) fn observed(&mut self, source: Result<SourceIdentity, Fault>) {
        self.source = source.ok();
    }

    fn identity(&self) -> Result<MeasurementIdentity, Fault> {
        Ok(MeasurementIdentity {
            visual: self.visual.ok_or(Fault::CaptureFailed)?,
            renderer_generation: self.renderer_generation.ok_or(Fault::GenerationOverflow)?,
            source: self.source.ok_or(Fault::CaptureFailed)?,
        })
    }

    /// Right after a successful native present: refreshed for every one,
    /// even a repeated frame.
    pub(super) fn submitted(&mut self) {
        self.submitted = self
            .clock
            .read()
            .and_then(|stamp| {
                Ok(MeasurementSubmission {
                    stamp,
                    identity: self.identity()?,
                })
            })
            .ok();
    }

    pub(super) fn submission(&self) -> Option<MeasurementSubmission> {
        self.submitted
    }

    /// Brackets one endpoint read. `current` gives the source identity and
    /// upload count now, for this probe's renderer generation; the identity
    /// must still be the one last presented.
    pub(super) fn endpoint(
        &self,
        native: NativeCounters,
        current: impl FnOnce(u64) -> Result<(SourceIdentity, u64), Fault>,
    ) -> Result<CapturedEndpoint, Fault> {
        let before = self.clock.read()?;
        let identity = self.identity()?;
        let (source, uploads) = current(identity.renderer_generation)?;
        if source != identity.source {
            return Err(Fault::IdentityChanged);
        }
        let after = self.clock.read()?;
        Ok(CapturedEndpoint::new(
            ReadBracket::new(before, after)?,
            identity,
            NativeCounters {
                source_uploads: uploads,
                ..native
            },
        ))
    }
}

#[derive(Clone, Copy)]
struct Endpoint {
    bracket: ReadBracket,
    /// The identity each output's canvas showed at this read.
    sources: [Option<Source>; 4],
    totals: Totals,
    uploads: Option<u64>,
    outputs: [Snapshot; 4],
}

impl Endpoint {
    fn source_values(self) -> [u64; 6] {
        [
            self.totals.services,
            self.totals.productions,
            self.totals.effect_passes,
            self.totals.particle_snapshots,
            self.totals.compositions,
            self.totals.bloom_processings,
        ]
    }
    fn json(self, count: usize) -> Value {
        json!({"before_ns":self.bracket.before().ns(),"after_ns":self.bracket.after().ns(),
            "source_bindings":self.sources[..count].iter().map(|source| source.map(Source::json)).collect::<Vec<_>>(),
            "source_counters":{
                "services":self.totals.services,"productions":self.totals.productions,
                "effect_passes":self.totals.effect_passes,"particle_snapshots":self.totals.particle_snapshots,
                "source_uploads":self.uploads,"scene_compositions":self.totals.compositions,
                "bloom_processings":self.totals.bloom_processings},
            "outputs":self.outputs[..count].iter().map(snapshot_json).collect::<Vec<_>>()})
    }
}

fn visual_json(visual: VisualBinding) -> Value {
    json!({"connection_generation":visual.connection_generation,"surface_generation":visual.surface_generation,
        "geometry_revision":visual.geometry_revision,"physical":[visual.size.physical.width,visual.size.physical.height],
        "css":visual.size.css_size,"scale120":visual.size.scale120})
}
fn present_json(present: Present) -> Value {
    json!({"actual_present_return_ns":present.stamp.ns(),"visual":visual_json(present.visual),
        "source_binding_sampled_before_prepare":present.source.json(),"lane_lifetime":present.lifetime,
        "lane_surface_generation":present.generation,"render_publication_diagnostic":present.render_sample})
}
fn loss_json(loss: Loss) -> Value {
    json!({"first_fault":loss.first_fault.map(|fault| format!("{fault:?}")),"fault_count":loss.fault_count,"count_overflow":loss.count_overflow})
}
fn snapshot_json(snapshot: &Snapshot) -> Value {
    json!({"counters":snapshot.counters.json(),"current_visual":snapshot.visual.map(visual_json),
        "lane_lifetime":snapshot.lifetime,"lane_surface_generation":snapshot.generation,"retired":snapshot.retired,
        "first_actual_present":snapshot.first_present.map(present_json),
        "last_actual_present":snapshot.last_present.map(present_json),"loss":loss_json(snapshot.loss)})
}

/// The shortest and longest window a caller may request.
const WINDOW_NS: std::ops::RangeInclusive<u64> = 1_000_000_000..=3_600_000_000_000;
/// How late after its requested bound an endpoint read may begin.
const ENDPOINT_LATENESS_NS: u64 = 250_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Start,
    End,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::End => "end",
        }
    }
}

/// The caller's CLOCK_MONOTONIC window `[start, end]` and the endpoints
/// captured for it.
struct Window {
    requested: [u64; 2],
    start: Option<Endpoint>,
    end: Option<Endpoint>,
}

impl Window {
    fn new(requested: [u64; 2]) -> Self {
        Self {
            requested,
            start: None,
            end: None,
        }
    }
    /// The endpoint a read beginning at `now` captures: "start" at the first
    /// read of a ready source at or after the requested start, then "end" at
    /// the first read at or after the requested end. A completed window
    /// never opens again.
    fn due(&self, now: MonotonicStamp, ready: bool) -> Option<Phase> {
        let [start, end] = self.requested;
        match (self.start, self.end) {
            (_, Some(_)) => None,
            (Some(_), None) => (now.ns() >= end).then_some(Phase::End),
            (None, None) => (ready && now.ns() >= start).then_some(Phase::Start),
        }
    }
    /// The loss of a `phase` read beginning at `now` later than tolerated
    /// after its requested bound: a late start shortens the window, a late
    /// end exceeds it.
    fn late(&self, phase: Phase, now: MonotonicStamp) -> Option<Fault> {
        let (bound, fault) = match phase {
            Phase::Start => (self.requested[0], Fault::ShortSpan),
            Phase::End => (self.requested[1], Fault::SpanExceeded),
        };
        now.ns()
            .checked_sub(bound)
            .is_some_and(|late| late > ENDPOINT_LATENESS_NS)
            .then_some(fault)
    }
}

/// Each output's presents between the window's endpoints over the span
/// they bound.
fn window_json(start: Endpoint, end: Endpoint, count: usize) -> Value {
    let (from, to) = (start.bracket.after().ns(), end.bracket.before().ns());
    let span = to.checked_sub(from).filter(|span| *span != 0);
    let outputs: Vec<_> = start.outputs[..count]
        .iter()
        .zip(&end.outputs[..count])
        .enumerate()
        .map(|(index, (before, after))| {
            let presented = after
                .counters
                .presented
                .checked_sub(before.counters.presented);
            let per_s = presented
                .zip(span)
                .map(|(presented, span)| presented as f64 * 1e9 / span as f64);
            json!({"index":index,"presented":presented,"per_s":per_s})
        })
        .collect();
    json!({"start_ns":from,"end_ns":to,"span_ns":span,"outputs":outputs})
}

pub(super) struct Run {
    clock: Clock,
    binding: String,
    deadline: Duration,
    outputs: Vec<Output>,
    window: Window,
    baseline: Option<Endpoint>,
    retained: Vec<Vec<u64>>,
    loss: Loss,
    next_poll: Instant,
    latest: Option<Endpoint>,
    stages: [StageDuration; 2],
}

impl Run {
    /// A run over `count` outputs measuring the CLOCK_MONOTONIC `window`
    /// `[start, end]`, which spans 1..=3600 seconds and ends within
    /// `deadline` of now.
    pub(super) fn new(
        binding: &str,
        count: usize,
        window: [u64; 2],
        deadline: Duration,
    ) -> Result<Self, RenderError> {
        if binding.len() != 64
            || !binding
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(invalid(
                "measurement source binding must be 64 lowercase hexadecimal digits",
            ));
        }
        let [start, end] = window;
        if !end
            .checked_sub(start)
            .is_some_and(|span| WINDOW_NS.contains(&span))
        {
            return Err(invalid("measurement window must span 1..=3600 seconds"));
        }
        let clock = crate::measurement::kernel_clock()
            .map_err(|error| invalid(&format!("measurement kernel clock: {error:#}")))?;
        let now = clock
            .read()
            .map_err(|fault| invalid(&format!("measurement clock read: {fault:?}")))?;
        if u64::try_from(deadline.as_nanos())
            .ok()
            .and_then(|deadline| now.ns().checked_add(deadline))
            .is_none_or(|limit| end > limit)
        {
            return Err(invalid(
                "measurement window must end within the run deadline",
            ));
        }
        let outputs = (0..count)
            .map(|_| Output::new(clock))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            clock,
            binding: binding.into(),
            deadline,
            outputs,
            window: Window::new(window),
            baseline: None,
            retained: Vec::new(),
            loss: Loss::default(),
            next_poll: Instant::now(),
            latest: None,
            stages: std::array::from_fn(|_| StageDuration::default()),
        })
    }
    /// Times a source stage of `producer`. A Web source has no one identity
    /// for its views, so its stages carry none.
    pub(super) fn begin_stage(&self, producer: &GroupProducer) -> StageStart {
        StageStart {
            before: self.clock.read(),
            context: StageContext {
                source_before_call: producer.scene().map(Source::scene),
                render_sample: None,
                lane_lifetime: None,
                surface_generation: None,
            },
        }
    }
    pub(super) fn end_stage(&mut self, stage: SourceStage, start: StageStart) {
        let after = self.clock.read();
        self.stages[stage as usize].record(start, after);
    }
    fn stage_diagnostics(&self) -> Value {
        let outputs: Vec<_> = self.outputs.iter().enumerate().map(|(index, output)| {
            let trace = output.trace.lock().expect("measurement counters poisoned");
            json!({"output_index":index,"compose":trace.stages[OutputStage::Compose as usize].json(),
                "acquire":trace.stages[OutputStage::Acquire as usize].json(),
                "present":trace.stages[OutputStage::Present as usize].json()})
        }).collect();
        json!({"scope":"lifetime returned calls, including errors; not the requested window",
            "clock_domain":crate::measurement::domain_json(self.clock.domain()),
            "boundary":"CPU elapsed across existing calls; includes internal waits, not GPU execution time or scanout",
            "missing_source":"null means no prepared source is available for that call or the source has no one identity: Web is per view",
            "update":self.stages[SourceStage::Update as usize].json(),
            "prepare_layers":self.stages[SourceStage::PrepareLayers as usize].json(),"outputs":outputs})
    }
    pub(super) fn output(&self, index: usize) -> Output {
        self.outputs[index].clone()
    }
    pub(super) fn member_lost(&mut self, index: usize) {
        self.outputs[index].count(|counts| &mut counts.member_losses);
        if self.window.end.is_none() {
            lose(&mut self.loss, Fault::IdentityChanged);
        }
    }
    /// Whether [`Self::poll`] reads an endpoint now: at most every 10 ms,
    /// and never after the window ended. The caller samples the sources only
    /// then.
    pub(super) fn due(&self) -> bool {
        self.window.end.is_none() && Instant::now() >= self.next_poll
    }
    /// Reads an endpoint when [`Self::due`]. `sources`: the identity each
    /// output's canvas shows; `uploads`: the source's upload count.
    pub(super) fn poll(
        &mut self,
        sources: [Option<Source>; 4],
        uploads: Option<u64>,
        totals: &Totals,
    ) {
        if !self.due() {
            return;
        }
        self.next_poll = Instant::now() + Duration::from_millis(10);
        match self.capture(sources, uploads, totals) {
            Ok(endpoint) => self.observe(endpoint),
            Err(fault) => lose(&mut self.loss, fault),
        }
    }

    fn observe(&mut self, endpoint: Endpoint) {
        if self.latest.is_some_and(|previous| {
            previous.bracket.after().domain() != endpoint.bracket.before().domain()
                || previous.bracket.after().ns() > endpoint.bracket.before().ns()
        }) {
            lose(&mut self.loss, Fault::TimeOrder);
        }
        self.latest = Some(endpoint);
        if endpoint.uploads.is_none() {
            lose(&mut self.loss, Fault::CounterOverflow);
        }
        let ready = ready(endpoint, self.outputs.len(), self.clock.domain());
        if let Some(baseline) = self.baseline {
            if let Err(fault) = validate_continuity(baseline, endpoint, self.outputs.len()) {
                lose(&mut self.loss, fault);
            }
        } else if ready {
            self.baseline = Some(endpoint);
        }
        let now = endpoint.bracket.before();
        let Some(phase) = self.window.due(now, ready) else {
            return;
        };
        if let Some(fault) = self.window.late(phase, now) {
            lose(&mut self.loss, fault);
        }
        if phase == Phase::End {
            let start = self.window.start.expect("end follows captured start");
            self.retained = self
                .outputs
                .iter()
                .map(|output| {
                    let trace = output.trace.lock().expect("measurement counters poisoned");
                    trace
                        .stamps
                        .iter()
                        .copied()
                        .filter(|stamp| {
                            *stamp >= start.bracket.after().ns()
                                && *stamp <= endpoint.bracket.before().ns()
                        })
                        .collect()
                })
                .collect();
            for (index, stamps) in self.retained.iter().enumerate() {
                let before = start.outputs[index].counters;
                let after = endpoint.outputs[index].counters;
                if after
                    .values()
                    .into_iter()
                    .zip(before.values())
                    .any(|(after, before)| after < before)
                {
                    lose(&mut self.loss, Fault::CounterReset);
                }
                if after.presented.checked_sub(before.presented) != Some(stamps.len() as u64) {
                    // A cross-thread commit straddling an endpoint cannot be
                    // silently aligned to the timestamp-selected window.
                    lose(&mut self.loss, Fault::CountMismatch);
                }
            }
            self.window.end = Some(endpoint);
        } else {
            self.window.start = Some(endpoint);
        }
        self.emit_phase(phase);
    }

    fn capture(
        &self,
        sources: [Option<Source>; 4],
        uploads: Option<u64>,
        totals: &Totals,
    ) -> Result<Endpoint, Fault> {
        let before = self.clock.read()?;
        let totals = *totals;
        // Freeze all dedicated measurement counters through the closing read.
        // Capture never enters a desired/native gate. Output commits acquire
        // these short locks only after their GPU call has returned.
        let mut guards: [Option<std::sync::MutexGuard<'_, Trace>>; 4] =
            std::array::from_fn(|_| None);
        for (guard, output) in guards.iter_mut().zip(&self.outputs) {
            *guard = Some(output.trace.lock().expect("measurement counters poisoned"));
        }
        let mut outputs = [Snapshot::default(); 4];
        for (output, trace) in outputs.iter_mut().zip(&guards).take(self.outputs.len()) {
            *output = trace
                .as_ref()
                .expect("admitted measurement output")
                .snapshot;
        }
        let after = self.clock.read()?;
        let bracket = ReadBracket::new(before, after)?;
        drop(guards);
        Ok(Endpoint {
            bracket,
            sources,
            totals,
            uploads,
            outputs,
        })
    }

    pub(super) fn final_source(
        &mut self,
        sources: [Option<Source>; 4],
        uploads: Option<u64>,
        totals: &Totals,
    ) {
        match self.capture(sources, uploads, totals) {
            Ok(endpoint) => self.latest = Some(endpoint),
            Err(fault) => lose(&mut self.loss, fault),
        }
    }

    fn phase_json(&self, phase: Phase) -> Value {
        let count = self.outputs.len();
        let (endpoint, start) = match phase {
            Phase::Start => (self.window.start, None),
            Phase::End => (self.window.end, self.window.start),
        };
        let endpoint = endpoint.expect("a phase is reported once its endpoint is captured");
        let output_loss = endpoint.outputs[..count]
            .iter()
            .any(|output| output.loss.first_fault.is_some() || output.loss.count_overflow);
        json!({"schema":1,"event":"shared-mirror-measurement","phase":phase.name(),
            "status":if self.loss.first_fault.is_some() || self.loss.count_overflow || output_loss { "UNKNOWN" } else { "UNVERIFIED_REQUIRE_EXTERNAL_BINDING" },
            "source_binding_label":self.binding,"source_binding_label_kind":"supplied manifest label; not ELF/source proof",
            "clock_domain":crate::measurement::domain_json(self.clock.domain()),
            "requested_window_ns":self.window.requested,"deadline_seconds":self.deadline.as_secs_f64(),
            "endpoint":endpoint.json(count),"start_endpoint":start.map(|endpoint| endpoint.json(count)),
            "window":start.map(|start| window_json(start, endpoint, count)),
            "submission_timestamps_ns":if phase == Phase::End { Some(&self.retained) } else { None },
            "loss":loss_json(self.loss),"retirement":"NOT_YET_OBSERVED; process retained until explicit bounded deadline",
            "scanout":"UNKNOWN","first_valid_image":"UNKNOWN_REQUIRE_EXTERNAL_QUALITY",
            "external_resource_window_alignment":"UNKNOWN_REQUIRE_OBSERVER_BINDING",
            "submission_gap_quantiles":"UNKNOWN_UNTIL_RETIREMENT"})
    }

    fn emit_phase(&mut self, phase: Phase) {
        if let Err(error) = emit_bounded(self.phase_json(phase)) {
            lose(&mut self.loss, Fault::ControlIo);
            eprintln!("shared measurement export failed: {error}");
        }
    }

    pub(super) fn finish(mut self, retired: bool) {
        if self.window.start.is_none() {
            lose(&mut self.loss, Fault::MissingStart);
        }
        if self.window.end.is_none() {
            lose(&mut self.loss, Fault::MissingEnd);
        }
        if !retired {
            lose(&mut self.loss, Fault::RetirementUnconfirmed);
        }
        let retired_at = if retired {
            self.clock.read().ok()
        } else {
            None
        };
        if retired && retired_at.is_none() {
            lose(&mut self.loss, Fault::CaptureFailed);
        }
        let output_loss = self.window.end.is_some_and(|end| {
            end.outputs[..self.outputs.len()]
                .iter()
                .any(|output| output.loss.first_fault.is_some() || output.loss.count_overflow)
        });
        let invalid = self.loss.first_fault.is_some() || self.loss.count_overflow || output_loss;
        let quantiles: Vec<_> = self
            .retained
            .iter()
            .map(|stamps| {
                if invalid {
                    json!({"status":"UNKNOWN","reason":"measurement evidence incomplete"})
                } else {
                    quantiles_json(stamps)
                }
            })
            .collect();
        let final_outputs: Vec<_> = self
            .outputs
            .iter()
            .map(|output| {
                snapshot_json(
                    &output
                        .trace
                        .lock()
                        .expect("measurement counters poisoned")
                        .snapshot,
                )
            })
            .collect();
        let value = json!({"schema":1,"event":"shared-mirror-measurement","phase":"retired",
            "status":if invalid { "UNKNOWN" } else { "UNVERIFIED_REQUIRE_EXTERNAL_BINDING" },
            "source_binding_label":self.binding,"source_binding_label_kind":"supplied manifest label; not ELF/source proof",
            "clock_domain":crate::measurement::domain_json(self.clock.domain()),"retired_at_ns":retired_at.map(MonotonicStamp::ns),
            "start_bracket":self.window.start.map(|endpoint| [endpoint.bracket.before().ns(),endpoint.bracket.after().ns()]),
            "end_bracket":self.window.end.map(|endpoint| [endpoint.bracket.before().ns(),endpoint.bracket.after().ns()]),
            "submission_gap_quantiles_not_scanout":quantiles,"loss":loss_json(self.loss),
            "final_diagnostic_source_snapshot":self.latest.map(|endpoint| endpoint.json(self.outputs.len())),
            "final_diagnostic_outputs":final_outputs,
            "stage_duration_diagnostics":self.stage_diagnostics(),
            "scanout":"UNKNOWN","first_valid_image":"UNKNOWN_REQUIRE_EXTERNAL_QUALITY",
            "external_resource_window_alignment":"UNKNOWN_REQUIRE_OBSERVER_BINDING"});
        if let Err(error) = emit_bounded(value) {
            eprintln!("shared measurement retirement export failed: {error}");
        }
    }
}

/// Each output's canvas keeps showing the identity it showed at `before`,
/// and its last present shows that identity.
fn validate_continuity(before: Endpoint, after: Endpoint, count: usize) -> Result<(), Fault> {
    if before.bracket.after().domain() != after.bracket.before().domain() {
        return Err(Fault::ClockDomain);
    }
    if after
        .source_values()
        .into_iter()
        .zip(before.source_values())
        .any(|(after, before)| after < before)
    {
        return Err(Fault::CounterReset);
    }
    if after
        .uploads
        .zip(before.uploads)
        .is_none_or(|(after, before)| after < before)
    {
        return Err(Fault::CounterReset);
    }
    for index in 0..count {
        let current = match (before.sources[index], after.sources[index]) {
            (Some(old), Some(current)) if old.matches(current) => current,
            _ => return Err(Fault::IdentityChanged),
        };
        let (before, after) = (&before.outputs[index], &after.outputs[index]);
        let old = before.last_present.ok_or(Fault::CaptureFailed)?;
        let new = after.last_present.ok_or(Fault::CaptureFailed)?;
        if after.retired
            || after.visual != Some(new.visual)
            || before.visual != after.visual
            || new.lifetime != after.lifetime
            || new.generation != after.generation
            || old.lifetime != new.lifetime
            || old.generation != new.generation
            || !current.matches(new.source)
            || !old.source.matches(new.source)
        {
            return Err(Fault::IdentityChanged);
        }
        if after
            .counters
            .values()
            .into_iter()
            .zip(before.counters.values())
            .any(|(after, before)| after < before)
        {
            return Err(Fault::CounterReset);
        }
    }
    Ok(())
}

fn quantiles_json(stamps: &[u64]) -> Value {
    if stamps.len() < 2 {
        return json!({"status":"UNKNOWN","reason":"fewer than two submissions"});
    }
    let Some(mut gaps) = stamps
        .windows(2)
        .map(|pair| pair[1].checked_sub(pair[0]).filter(|gap| *gap != 0))
        .collect::<Option<Vec<_>>>()
    else {
        return json!({"status":"UNKNOWN","reason":"submission timestamp order invalid"});
    };
    gaps.sort_unstable();
    let rank = |percent: usize| gaps[(gaps.len() * percent).div_ceil(100) - 1];
    json!({"gap_count":gaps.len(),"p50_ns":rank(50),"p95_ns":rank(95),"p99_ns":rank(99),"method":"exact nearest rank; successful native presentation calls only"})
}

fn retain_stamp(stamps: &mut Vec<u64>, stamp: u64) -> Result<(), Fault> {
    if stamps.len() >= MAX_SUBMISSION_STAMPS {
        return Err(Fault::TimestampOverflow);
    }
    stamps.push(stamp);
    Ok(())
}

/// Every output's canvas shows a healthy identity, and the output's last
/// present on its current surface showed that identity.
fn ready(endpoint: Endpoint, count: usize, domain: ClockDomain) -> bool {
    endpoint.uploads.is_some()
        && endpoint.outputs[..count]
            .iter()
            .zip(endpoint.sources)
            .all(|(output, source)| {
                source.is_some_and(|source| {
                    source.healthy()
                        && !output.retired
                        && output.last_present.is_some_and(|last| {
                            last.source.matches(source)
                                && last.lifetime == output.lifetime
                                && last.generation == output.generation
                                && output.visual == Some(last.visual)
                                && last.stamp.domain() == domain
                        })
                })
            })
}

fn emit_bounded(value: Value) -> anyhow::Result<()> {
    let bytes = serde_json::to_vec(&value)?;
    if bytes.len() > EXPORT_BYTES {
        crate::measurement::emit(
            json!({"schema":1,"event":"shared-mirror-measurement-export-loss","status":"UNKNOWN",
            "export_fault":"MeasurementEnvelopeOverflow","required_json_bytes":bytes.len(),"measurement_evidence":"NOT_EXPORTED"}),
        )?;
        anyhow::bail!("measurement evidence exceeded bounded export envelope");
    }
    crate::measurement::emit(value)
}

#[cfg(test)]
#[path = "measurement_tests.rs"]
mod tests;
