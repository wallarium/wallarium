//! Opt-in counters and bounded actual-present timestamps; no rendering authority.
use super::{Totals, invalid};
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

const WARMUP_NS: u64 = 30_000_000_000;
const OBSERVATION_NS: u64 = 120_000_000_000;
const EXPORT_BYTES: usize = 4 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Script {
    generation: u64,
    configuration_revision: u64,
    transaction_revision: u64,
    ready: bool,
    degraded: bool,
    published: bool,
}

/// A source configuration observation sampled after update and before preparation.
/// Animation transaction and historical publication flags are diagnostics only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Source {
    renderer: u64,
    identity: Option<SourceIdentity>,
    script: Option<Script>,
}

impl Source {
    pub(super) fn capture(producer: &SceneProducer) -> Self {
        Self {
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
        self.renderer != 0
            && self.identity.is_some()
            && self
                .script
                .is_none_or(|script| script.ready && !script.degraded)
    }
    fn matches(self, other: Self) -> bool {
        self.healthy()
            && other.healthy()
            && self.renderer == other.renderer
            && self.identity == other.identity
            && self
                .script
                .map(|script| (script.generation, script.configuration_revision))
                == other
                    .script
                    .map(|script| (script.generation, script.configuration_revision))
    }
    fn json(self) -> Value {
        let identity = match self.identity {
            Some(SourceIdentity::Scene { session, revision }) => {
                json!({"kind":"scene","session":session,"configuration_revision":revision})
            }
            _ => json!({"status":"UNKNOWN"}),
        };
        json!({"renderer_generation":self.renderer,"source":identity,
            "script_observation":self.script.map(|script| json!({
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
    source: Source,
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
            "source_binding":self.source.json(),"source_counters":{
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

#[derive(Default)]
struct Window {
    warmup: Option<MonotonicStamp>,
    start: Option<ReadBracket>,
    end: Option<ReadBracket>,
}

impl Window {
    fn due(&self, now: MonotonicStamp) -> Option<&'static str> {
        if self.end.is_some() {
            return None;
        }
        if let Some(start) = self.start {
            (now.domain() == start.after().domain()
                && now
                    .ns()
                    .checked_sub(start.after().ns())
                    .is_some_and(|span| span >= OBSERVATION_NS))
            .then_some("end")
        } else {
            self.warmup
                .filter(|warmup| {
                    now.domain() == warmup.domain()
                        && now
                            .ns()
                            .checked_sub(warmup.ns())
                            .is_some_and(|span| span >= WARMUP_NS)
                })
                .map(|_| "start")
        }
    }
}

pub(super) struct Run {
    clock: Clock,
    binding: String,
    outputs: Vec<Output>,
    window: Window,
    baseline: Option<Endpoint>,
    start: Option<Endpoint>,
    end: Option<Endpoint>,
    retained: Vec<Vec<u64>>,
    loss: Loss,
    next_poll: Instant,
    latest: Option<Endpoint>,
    stages: [StageDuration; 2],
}

impl Run {
    pub(super) fn new(binding: &str, count: usize) -> Result<Self, RenderError> {
        if binding.len() != 64
            || !binding
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(invalid(
                "measurement source binding must be 64 lowercase hexadecimal digits",
            ));
        }
        let clock = crate::measurement::kernel_clock()
            .map_err(|error| invalid(&format!("measurement kernel clock: {error:#}")))?;
        let outputs = (0..count)
            .map(|_| Output::new(clock))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            clock,
            binding: binding.into(),
            outputs,
            window: Window::default(),
            baseline: None,
            start: None,
            end: None,
            retained: Vec::new(),
            loss: Loss::default(),
            next_poll: Instant::now(),
            latest: None,
            stages: std::array::from_fn(|_| StageDuration::default()),
        })
    }
    pub(super) fn begin_stage(&self, source: Source) -> StageStart {
        StageStart {
            before: self.clock.read(),
            context: StageContext {
                source_before_call: Some(source),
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
        json!({"scope":"lifetime returned calls, including errors; not the 120 second observation window",
            "clock_domain":crate::measurement::domain_json(self.clock.domain()),
            "boundary":"CPU elapsed across existing calls; includes internal waits, not GPU execution time or scanout",
            "missing_source":"null means no prepared source is available for that call",
            "update":self.stages[SourceStage::Update as usize].json(),
            "prepare_layers":self.stages[SourceStage::PrepareLayers as usize].json(),"outputs":outputs})
    }
    pub(super) fn output(&self, index: usize) -> Output {
        self.outputs[index].clone()
    }
    pub(super) fn member_lost(&mut self, index: usize) {
        self.outputs[index].count(|counts| &mut counts.member_losses);
        if self.end.is_none() {
            lose(&mut self.loss, Fault::IdentityChanged);
        }
    }
    pub(super) fn poll(&mut self, producer: &SceneProducer, totals: &Totals) {
        if self.end.is_some() || Instant::now() < self.next_poll {
            return;
        }
        self.next_poll = Instant::now() + Duration::from_millis(10);
        let capture = self.capture(producer, totals);
        let endpoint = match capture {
            Ok(endpoint) => endpoint,
            Err(fault) => {
                lose(&mut self.loss, fault);
                return;
            }
        };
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
            self.window.warmup = Some(endpoint.bracket.after());
            self.baseline = Some(endpoint);
        }
        if let Some(phase) = self.window.due(endpoint.bracket.before()) {
            if phase == "start" {
                self.window.start = Some(endpoint.bracket);
                self.start = Some(endpoint);
                self.emit_phase("start", endpoint, None);
            } else {
                let start = self.start.expect("end follows captured start");
                if endpoint
                    .bracket
                    .before()
                    .ns()
                    .checked_sub(start.bracket.after().ns())
                    .is_none_or(|span| span < OBSERVATION_NS)
                {
                    lose(&mut self.loss, Fault::ShortSpan);
                }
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
                self.window.end = Some(endpoint.bracket);
                self.end = Some(endpoint);
                self.emit_phase("end", endpoint, Some(start));
            }
        }
    }

    fn capture(&self, producer: &SceneProducer, totals: &Totals) -> Result<Endpoint, Fault> {
        let before = self.clock.read()?;
        let totals = *totals;
        let source = Source::capture(producer);
        let uploads = producer.source_upload_count();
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
            source,
            totals,
            uploads,
            outputs,
        })
    }

    pub(super) fn final_source(&mut self, producer: &SceneProducer, totals: &Totals) {
        match self.capture(producer, totals) {
            Ok(endpoint) => self.latest = Some(endpoint),
            Err(fault) => lose(&mut self.loss, fault),
        }
    }

    fn emit_phase(&mut self, phase: &str, endpoint: Endpoint, start: Option<Endpoint>) {
        let output_loss = endpoint.outputs[..self.outputs.len()]
            .iter()
            .any(|output| output.loss.first_fault.is_some() || output.loss.count_overflow);
        let value = json!({"schema":1,"event":"shared-mirror-measurement","phase":phase,
            "status":if self.loss.first_fault.is_some() || self.loss.count_overflow || output_loss { "UNKNOWN" } else { "UNVERIFIED_REQUIRE_EXTERNAL_BINDING" },
            "source_binding_label":self.binding,"source_binding_label_kind":"supplied manifest label; not ELF/source proof",
            "clock_domain":crate::measurement::domain_json(self.clock.domain()),
            "warmup_started_ns":self.window.warmup.map(MonotonicStamp::ns),
            "warmup_seconds_required":30,"observation_seconds_required":120,"max_run_seconds":180,
            "endpoint":endpoint.json(self.outputs.len()),"start_endpoint":start.map(|endpoint| endpoint.json(self.outputs.len())),
            "submission_timestamps_ns":if phase == "end" { Some(&self.retained) } else { None },
            "loss":loss_json(self.loss),"retirement":"NOT_YET_OBSERVED; process retained until explicit bounded deadline",
            "scanout":"UNKNOWN","first_valid_image":"UNKNOWN_REQUIRE_EXTERNAL_QUALITY",
            "external_resource_window_alignment":"UNKNOWN_REQUIRE_OBSERVER_BINDING",
            "submission_gap_quantiles":"UNKNOWN_UNTIL_RETIREMENT"});
        if let Err(error) = emit_bounded(value) {
            lose(&mut self.loss, Fault::ControlIo);
            eprintln!("shared measurement export failed: {error}");
        }
    }

    pub(super) fn finish(mut self, retired: bool) {
        if self.start.is_none() {
            lose(&mut self.loss, Fault::MissingStart);
        }
        if self.end.is_none() {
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
        let output_loss = self.end.is_some_and(|end| {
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
            "start_bracket":self.start.map(|endpoint| [endpoint.bracket.before().ns(),endpoint.bracket.after().ns()]),
            "end_bracket":self.end.map(|endpoint| [endpoint.bracket.before().ns(),endpoint.bracket.after().ns()]),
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

fn validate_continuity(before: Endpoint, after: Endpoint, count: usize) -> Result<(), Fault> {
    if before.bracket.after().domain() != after.bracket.before().domain() {
        return Err(Fault::ClockDomain);
    }
    if !before.source.matches(after.source) {
        return Err(Fault::IdentityChanged);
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
    let current_source = after.source;
    for (before, after) in before.outputs[..count].iter().zip(&after.outputs[..count]) {
        let old = before.last_present.ok_or(Fault::CaptureFailed)?;
        let new = after.last_present.ok_or(Fault::CaptureFailed)?;
        if after.retired
            || after.visual != Some(new.visual)
            || before.visual != after.visual
            || new.lifetime != after.lifetime
            || new.generation != after.generation
            || old.lifetime != new.lifetime
            || old.generation != new.generation
            || !current_source.matches(new.source)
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

fn ready(endpoint: Endpoint, count: usize, domain: ClockDomain) -> bool {
    endpoint.source.healthy()
        && endpoint.uploads.is_some()
        && endpoint.outputs[..count].iter().all(|output| {
            !output.retired
                && output.last_present.is_some_and(|last| {
                    last.source.matches(endpoint.source)
                        && last.lifetime == output.lifetime
                        && last.generation == output.generation
                        && output.visual == Some(last.visual)
                        && last.stamp.domain() == domain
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
mod tests {
    use super::*;

    fn domain() -> ClockDomain {
        ClockDomain {
            boot_id: [1; 16],
            namespace_dev: 2,
            namespace_ino: 3,
            monotonic_offset_ns: 0,
            boottime_offset_ns: 0,
        }
    }
    fn stamp(ns: u64) -> MonotonicStamp {
        MonotonicStamp::from_clock_monotonic_ns(domain(), ns)
    }

    /// An independent output's probe reports nothing before the surface
    /// is bound and the source known; then a submission bound to the visual
    /// and source identity, and an endpoint carrying the source's uploads that
    /// refuses a source whose identity changed since the presented frame.
    #[test]
    fn probe_answers_the_measured_run_like_the_window_presenter() {
        let mut probe = Probe::new(Clock::synthetic(domain()));
        let renderer = probe.renderer_generation().expect("no overflow");
        let scene = SourceIdentity::Scene {
            session: renderer,
            revision: 0,
        };
        let native = NativeCounters {
            attempts: 3,
            successful_submissions: 2,
            source_uploads: 0,
            updates: 4,
        };
        let current = |identity: SourceIdentity| move |_: u64| Ok::<_, Fault>((identity, 7_u64));
        probe.submitted();
        assert!(probe.submission().is_none(), "no visual, no source yet");
        assert!(matches!(
            probe.endpoint(native, current(scene)),
            Err(Fault::CaptureFailed)
        ));
        let visual = VisualBinding {
            connection_generation: 1,
            surface_generation: 1,
            geometry_revision: 1,
            size: wlr_platform::SurfaceSize {
                physical: wlr_platform::PhysicalSize {
                    width: 640,
                    height: 480,
                },
                css_size: [640, 480],
                scale120: 120,
            },
        };
        probe.visual(visual);
        probe.observed(Ok(scene));
        probe.submitted();
        let submission = probe.submission().expect("submitted frame");
        assert_eq!(submission.identity.visual, visual);
        assert_eq!(submission.identity.source, scene);
        assert_eq!(submission.identity.renderer_generation, renderer);
        let endpoint = probe
            .endpoint(native, current(scene))
            .expect("endpoint of the presented source");
        assert_eq!(
            endpoint.counters(),
            NativeCounters {
                source_uploads: 7,
                ..native
            }
        );
        let changed = SourceIdentity::Scene {
            session: renderer,
            revision: 1,
        };
        assert!(matches!(
            probe.endpoint(native, current(changed)),
            Err(Fault::IdentityChanged)
        ));
        // A source that cannot claim an identity (scripts) clears it.
        probe.observed(Err(Fault::CaptureFailed));
        probe.submitted();
        assert!(probe.submission().is_none());
    }
    fn source() -> Source {
        Source {
            renderer: 9,
            identity: Some(SourceIdentity::Scene {
                session: 5,
                revision: 0,
            }),
            script: Some(Script {
                generation: 5,
                configuration_revision: 0,
                transaction_revision: 1,
                ready: true,
                degraded: false,
                published: false,
            }),
        }
    }
    fn endpoint(source: Source) -> Endpoint {
        let visual = VisualBinding {
            connection_generation: 1,
            surface_generation: 1,
            geometry_revision: 1,
            size: wlr_platform::SurfaceSize {
                physical: wlr_platform::PhysicalSize {
                    width: 640,
                    height: 480,
                },
                css_size: [640, 480],
                scale120: 120,
            },
        };
        let present = Present {
            stamp: stamp(9),
            source,
            visual,
            lifetime: 1,
            generation: 1,
            render_sample: [9, 1],
        };
        let mut outputs = [Snapshot::default(); 4];
        outputs[0] = Snapshot {
            counters: Counters {
                acquire_attempts: 1,
                queue_submissions: 1,
                presented: 1,
                ..Counters::default()
            },
            visual: Some(visual),
            first_present: Some(present),
            last_present: Some(present),
            lifetime: 1,
            generation: 1,
            ..Snapshot::default()
        };
        Endpoint {
            bracket: ReadBracket::new(stamp(10), stamp(11)).expect("synthetic read bracket"),
            source,
            totals: Totals::default(),
            uploads: Some(1),
            outputs,
        }
    }

    fn stage_start(before: u64, source: Option<Source>) -> StageStart {
        StageStart {
            before: Ok(stamp(before)),
            context: StageContext {
                source_before_call: source,
                render_sample: Some([9, before]),
                lane_lifetime: Some(7),
                surface_generation: Some(3),
            },
        }
    }

    #[test]
    fn stage_duration_keeps_max_call_context_and_reports_clock_and_overflow_loss() {
        let mut duration = StageDuration::default();
        duration.record(stage_start(10, Some(source())), Ok(stamp(20)));
        let mut next = source();
        next.renderer = 42;
        duration.record(stage_start(30, Some(next)), Ok(stamp(100)));
        assert_eq!(
            (
                duration.calls,
                duration.samples,
                duration.sum_ns,
                duration.max_ns
            ),
            (2, 2, 80, 70)
        );
        let slowest = duration.slowest.expect("longest returned call retained");
        assert_eq!(
            (slowest.bracket.before().ns(), slowest.bracket.after().ns()),
            (30, 100)
        );
        assert_eq!(slowest.context.source_before_call, Some(next));
        assert_eq!(slowest.context.render_sample, Some([9, 30]));
        assert_eq!(slowest.context.lane_lifetime, Some(7));
        assert_eq!(slowest.context.surface_generation, Some(3));

        let mut other_domain = domain();
        other_domain.namespace_ino += 1;
        duration.record(
            stage_start(110, None),
            Ok(MonotonicStamp::from_clock_monotonic_ns(other_domain, 120)),
        );
        assert_eq!(duration.loss.first_fault, Some(Fault::ClockDomain));
        assert_eq!(
            (duration.calls, duration.samples, duration.sum_ns),
            (3, 2, 80)
        );
        duration.record(stage_start(130, None), Err(Fault::CaptureFailed));
        assert_eq!(
            (duration.calls, duration.samples, duration.loss.fault_count),
            (4, 2, 2)
        );
        assert_eq!(duration.json()["status"], "UNKNOWN");

        let mut overflow = StageDuration {
            sum_ns: u64::MAX - 5,
            ..StageDuration::default()
        };
        overflow.record(stage_start(10, None), Ok(stamp(20)));
        assert_eq!(overflow.loss.first_fault, Some(Fault::CounterOverflow));
        assert_eq!(
            (overflow.calls, overflow.samples, overflow.sum_ns),
            (1, 0, u64::MAX - 5)
        );
        assert!(
            overflow.slowest.is_none(),
            "overflow cannot publish a partial valid aggregate"
        );
        overflow.calls = u64::MAX;
        overflow.record(stage_start(30, None), Ok(stamp(31)));
        assert_eq!(overflow.calls, u64::MAX, "call counts never wrap");
        assert_eq!(overflow.loss.fault_count, 2);
    }

    #[test]
    fn lifetime_stage_diagnostics_remain_available_without_start_or_end() {
        let clock = Clock::synthetic(domain());
        let mut trace = Trace {
            snapshot: Snapshot::default(),
            stamps: Vec::new(),
            stages: std::array::from_fn(|_| StageDuration::default()),
        };
        for (index, stage) in trace.stages.iter_mut().enumerate() {
            // Acquisition has no prepared source; null must survive export.
            let source = (index != OutputStage::Acquire as usize).then(source);
            stage.record(stage_start(10, source), Ok(stamp(30 + index as u64)));
        }
        let mut run = Run {
            clock,
            binding: "0".repeat(64),
            outputs: vec![Output {
                clock,
                trace: Arc::new(Mutex::new(trace)),
            }],
            window: Window::default(),
            baseline: None,
            start: None,
            end: None,
            retained: Vec::new(),
            loss: Loss::default(),
            next_poll: Instant::now(),
            latest: None,
            stages: std::array::from_fn(|_| StageDuration::default()),
        };
        for stage in &mut run.stages {
            stage.record(stage_start(1, Some(source())), Ok(stamp(6)));
        }
        // Missing observation endpoints remain a measurement failure, while
        // returned-call diagnostics retain their independently valid evidence.
        lose(&mut run.loss, Fault::MissingStart);
        lose(&mut run.loss, Fault::MissingEnd);
        let diagnostics = run.stage_diagnostics();
        for name in ["update", "prepare_layers"] {
            assert_eq!(diagnostics[name]["returned_calls"], 1);
            assert_eq!(diagnostics[name]["status"], "LIFETIME_DIAGNOSTIC_ONLY");
        }
        for name in ["compose", "acquire", "present"] {
            assert_eq!(diagnostics["outputs"][0][name]["returned_calls"], 1);
            assert_eq!(
                diagnostics["outputs"][0][name]["status"],
                "LIFETIME_DIAGNOSTIC_ONLY"
            );
        }
        assert_eq!(diagnostics["outputs"][0]["output_index"], 0);
        assert!(diagnostics["outputs"][0]["acquire"]["max_call"]["source_before_call"].is_null());
        assert!(run.start.is_none() && run.end.is_none());
        assert_eq!(run.loss.first_fault, Some(Fault::MissingStart));
        assert_eq!(run.loss.fault_count, 2);
    }

    #[test]
    fn warmup_and_observation_use_complete_conservative_read_brackets() {
        let mut window = Window {
            warmup: Some(stamp(10_000_000_000)),
            ..Window::default()
        };
        assert_eq!(window.due(stamp(39_999_999_999)), None);
        assert_eq!(window.due(stamp(40_000_000_000)), Some("start"));
        // A slow three-second Start capture cannot enter the 120-second span.
        window.start = Some(
            ReadBracket::new(stamp(40_000_000_000), stamp(43_000_000_000)).expect("start bracket"),
        );
        assert_eq!(window.due(stamp(162_999_999_999)), None);
        assert_eq!(window.due(stamp(163_000_000_000)), Some("end"));
        window.end = Some(
            ReadBracket::new(stamp(163_000_000_000), stamp(163_000_000_001)).expect("end bracket"),
        );
        assert_eq!(
            window.due(stamp(170_000_000_000)),
            None,
            "completed windows never restart"
        );
    }

    #[test]
    fn healthy_observed_generation_cannot_substitute_for_last_actual_frame_binding() {
        let original = source();
        assert!(
            ready(endpoint(original), 1, domain()),
            "matching current and actually presented bindings may arm warmup"
        );
        let mut animated = original;
        let script = animated.script.as_mut().expect("script diagnostic");
        script.transaction_revision = 999;
        script.published = true;
        assert!(
            original.matches(animated),
            "animation transactions and historical publication are not configuration revisions"
        );
        let mut future = original;
        future.identity = Some(SourceIdentity::Scene {
            session: 6,
            revision: 0,
        });
        future
            .script
            .as_mut()
            .expect("script diagnostic")
            .generation = 6;
        let mut observed = endpoint(original);
        observed.source = future;
        assert!(future.healthy());
        assert!(
            !ready(observed, 1, domain()),
            "current ready getter does not bind a retained old-generation frame"
        );
        assert_eq!(
            validate_continuity(endpoint(original), observed, 1),
            Err(Fault::IdentityChanged)
        );
        let mut changed_visual = endpoint(original);
        changed_visual.outputs[0].generation = 2;
        assert!(
            !ready(changed_visual, 1, domain()),
            "unpresented surface generation is not steady state"
        );
    }

    #[test]
    fn full_timestamp_storage_reports_loss_without_growing_or_truncating() {
        let mut stamps = vec![1; MAX_SUBMISSION_STAMPS];
        let fault =
            retain_stamp(&mut stamps, 2).expect_err("bounded storage rejects one more event");
        assert_eq!(fault, Fault::TimestampOverflow);
        assert_eq!(stamps.len(), MAX_SUBMISSION_STAMPS);
        assert!(stamps.iter().all(|stamp| *stamp == 1));
        let mut loss = Loss::default();
        lose(&mut loss, fault);
        assert_eq!(loss.first_fault, Some(Fault::TimestampOverflow));
        assert_eq!(loss.fault_count, 1);
    }

    #[test]
    fn gap_statistics_use_exact_retained_gaps_and_reject_invalid_time_order() {
        let value = quantiles_json(&[100, 110, 130, 160]);
        assert_eq!(value["gap_count"], 3);
        assert_eq!(value["p50_ns"], 20);
        assert_eq!(value["p95_ns"], 30);
        assert_eq!(value["p99_ns"], 30);
        assert_eq!(quantiles_json(&[110, 100])["status"], "UNKNOWN");
    }
}
