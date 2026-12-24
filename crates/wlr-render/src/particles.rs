//! Deterministic native simulation for bounded sprite particle profiles.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BinaryHeap},
    f32::consts::TAU,
    time::{Duration, Instant},
};

use bytemuck::{Pod, Zeroable};
use wlr_content::{
    ParticleAlpha, ParticleAlphaComposition, ParticleAlphaOscillation, ParticleAngularMotion,
    ParticleBlend, ParticleColorChange, ParticleEmitterShape, ParticleSizeChange,
    ParticleSizeOscillation, ParticleSystem, Scene,
};
use wlr_cpu::{
    budget::FrameBudget,
    frame_pool::{self, PoolTiming},
};

use crate::{
    EntryPoint, Gpu, ImageTarget, Pipeline, RenderError,
    gpu_timing::Timing,
    pipeline_builds::{Builds, BuiltPipeline},
    preparation::buffer_init,
};

#[path = "particle_atlas.rs"]
mod atlas;
#[path = "particles/continuous.rs"]
mod continuous;
#[path = "particles/event_death.rs"]
mod event_death;
#[cfg(test)]
#[path = "particles/fade_tests.rs"]
mod fade_tests;
#[cfg(test)]
#[path = "particles/fireworks_tests.rs"]
mod fireworks_tests;
#[cfg(test)]
#[path = "particles/frame_blend_tests.rs"]
mod frame_blend_tests;
#[cfg(test)]
#[path = "particles/late_frame_tests.rs"]
mod late_frame_tests;
#[cfg(test)]
#[path = "particles/orientation_tests.rs"]
mod orientation_tests;
#[path = "particles/rope.rs"]
mod rope;
#[path = "particles/scene_clock.rs"]
mod scene_clock;
#[path = "particles/turbulence.rs"]
mod turbulence;
#[path = "particles/worldspace.rs"]
mod worldspace;

const MAX_PARTICLES: u32 = wlr_content::PARTICLE_MAX_CAPACITY;
// Retain only small ordinary windows. Larger systems keep the old transient
// evaluator/storage instead of multiplying retained CPU memory by64 systems.
const MAX_RETAINED_BIRTHS: usize = 1024;
const MAX_SYSTEMS: usize = 64;
const MAX_SIZE_CHANGES: usize = 64;
const MAX_HALF_SIZE: f64 = 500_000_000_000.;
/// Small batches prepare locally to avoid dispatching short jobs to the pool.
const PARALLEL_MIN_PARTICLES: usize = 512;
/// Simulation work one prepared particle frame may spend across all systems of
/// a scene (decision `particles/shared-limits-frame-budget`): pool admission/expiry steps, continuous grid steps,
/// ropetrail samples, pointer force evaluations and event-graph evaluations, one unit each. A live frame
/// spends thousands; only a cold seek (capture at `t`, the first frame after a
/// long prewarm) replays history. A seek whose history exceeds the budget
/// fails explicitly instead of stalling proportional to uptime.
const MAX_FRAME_WORK: usize = 4_194_304;

/// Part of [`MAX_FRAME_WORK`] the steps of a live frame may take with every
/// particle alive; the rest is for births and followers.
const MAX_STEP_WORK: usize = MAX_FRAME_WORK / 4 * 3;

/// Charges `amount` units of [`MAX_FRAME_WORK`] to one frame's counter.
fn charge(work: &mut usize, amount: usize) -> Result<(), RenderError> {
    *work = work
        .checked_add(amount)
        .filter(|total| *total <= MAX_FRAME_WORK)
        .ok_or_else(frame_work_error)?;
    Ok(())
}

fn frame_work_error() -> RenderError {
    RenderError::Input(format!(
        "particle frame work exceeds {MAX_FRAME_WORK} units"
    ))
}
// A fixed seed makes captures independent of process addresses and frame cadence.
const SEED: u64 = 0x57e1_9a4b_d13c_6027;
// Independent stream of the sphere emitter's radial speed draw.
const EMITTER_SPEED_DOMAIN: u64 = 0x3c6e_f372_fe94_f82b;
const RANDOM_FRAME_DOMAIN: u64 = 0xa54f_f53a_5f1d_36f1;

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable, PartialEq)]
struct Instance {
    // Position and velocity use scene axes when the system is worldspace.
    position_size: [f32; 4],
    color: [f32; 4],
    rotation: [f32; 4],
    uv_origin_x: [f32; 4],
    uv_y: [f32; 4],
    velocity: [f32; 4],
    birth_model: [[f32; 4]; 4],
    // Next frame UV origin (xy) and blend weight (z).
    uv_next: [f32; 4],
    // Next frame UV axes, packed as basis_x (xy) and basis_y (zw).
    uv_next_basis: [f32; 4],
}

impl Instance {
    fn apply_frame(&mut self, frame: Option<atlas::FrameSample>) -> Option<usize> {
        let selected = frame.unwrap_or_else(|| atlas::FrameSample::single(atlas::FrameUv::STATIC));
        let current = selected.current;
        self.uv_origin_x = [
            current.origin[0],
            current.origin[1],
            current.basis_x[0],
            current.basis_x[1],
        ];
        self.uv_y = [current.basis_y[0], current.basis_y[1], 0., 0.];
        let next = selected.next;
        self.uv_next = [next.origin[0], next.origin[1], selected.blend, 0.];
        frame.map(|_| {
            self.uv_next_basis = [
                next.basis_x[0],
                next.basis_x[1],
                next.basis_y[0],
                next.basis_y[1],
            ];
            current.page
        })
    }
}

#[derive(Debug, Default)]
struct Snapshot {
    instances: Vec<Instance>,
    // Parallel only for atlases; preserves birth order, never page-regroups.
    pages: Vec<usize>,
    // Ropetrail only: (birth, born, age) of each living instance, in order.
    sources: Vec<(u64, Duration, Duration)>,
}
impl Snapshot {
    /// Empties every buffer, keeping its capacity for the next frame.
    fn cleared(mut self) -> Self {
        self.instances.clear();
        self.pages.clear();
        self.sources.clear();
        self
    }

    fn push(&mut self, instance: Option<Instance>, frame: Option<atlas::FrameSample>) {
        if let Some(mut instance) = instance {
            if let Some(page) = instance.apply_frame(frame) {
                self.pages.push(page);
            }
            self.instances.push(instance);
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct Uniform {
    model: [[f32; 4]; 4],
    // x = aspect, y = cot(fov/2), z = near, w = far.
    projection: [f32; 4],
    texture_ratio: [f32; 4],
    atlas_format: [u32; 4],
    trail: [f32; 4],
    eye_local: [f32; 4],
    refraction: [f32; 4],
    worldspace_camera: [f32; 4],
    raster_shift: [f32; 4],
    /// Sprite orientation basis in the system's local frame (decision `particles/upright-fixed-orientation-basis`):
    /// right, up, forward; `orientation[0][3] = 1` enables it, zero keeps
    /// the screen path untouched.
    orientation: [[f32; 4]; 3],
}
// Existing per-system reservation covers the expanded 240-byte pose uniform.
const UNIFORM_RESERVATION: u64 = 256;
const _: () = assert!(std::mem::size_of::<Uniform>() <= UNIFORM_RESERVATION as usize);

#[derive(Debug, Clone, Copy)]
struct NaturalDeath {
    birth: u64,
    born: Duration,
    at: Duration,
}

/// Lifetime initializer: uniform range, optionally biased by `u^exponent`.
#[derive(Debug, Clone, Copy)]
struct Lifetime {
    range: [f32; 2],
    exponent: f32,
}
impl From<[f32; 2]> for Lifetime {
    fn from(range: [f32; 2]) -> Self {
        Self {
            range,
            exponent: 1.,
        }
    }
}
impl Lifetime {
    /// One draw at the established lifetime RNG position; exponent one keeps the
    /// exact legacy uniform sampling (including unordered endpoints).
    fn draw(self, rng: &mut Random) -> f32 {
        if self.exponent == 1. {
            rng.range(self.range)
        } else {
            biased_size(self.range, self.exponent, rng.unit())
        }
    }
}

#[derive(Debug, Default)]
struct EmissionPool {
    next_tick: u64,
    admitted: u64,
    living: BTreeMap<u64, Duration>,
    deaths: BinaryHeap<Reverse<(Duration, u64)>>,
    last_time: Option<Duration>,
    /// Local end of emission (exclusive): the followed parent's death for a
    /// continuous `eventfollow` child; `None` emits forever.
    end: Option<Duration>,
    /// Audio-driven emitter: emissions accumulated up to `last_time`.
    emitted: f64,
}

impl EmissionPool {
    /// Audio-driven emission (decision `particles/sound-emitter-pulse-law`): over `(last, now]` the emitter
    /// runs at the constant `slope = rate · response` sampled for this frame,
    /// so the n-th birth happens where the accumulated count crosses n.
    /// Silence (`slope == 0`) emits nothing; ticks found full are dropped.
    fn advance_warped(
        &mut self,
        now: Duration,
        slope: f64,
        capacity: u32,
        lifetime: Lifetime,
        seed: u64,
        work: &mut usize,
    ) -> Result<(), RenderError> {
        if self.last_time.is_some_and(|previous| previous > now) {
            *self = self.restarted();
        }
        let result = self.advance_warped_inner(now, slope, capacity, lifetime, seed, work);
        if result.is_err() {
            *self = self.restarted();
        }
        result
    }

    fn advance_warped_inner(
        &mut self,
        now: Duration,
        slope: f64,
        capacity: u32,
        lifetime: Lifetime,
        seed: u64,
        work: &mut usize,
    ) -> Result<(), RenderError> {
        let last = self.last_time.unwrap_or(Duration::ZERO);
        let start = self.emitted;
        let end = start + slope * (now - last).as_secs_f64();
        if !end.is_finite() || end >= u64::MAX as f64 {
            return Err(RenderError::Input(
                "particle audio emission count exceeds supported range".into(),
            ));
        }
        self.next_tick = self.next_tick.max(1);
        while self.next_tick as f64 <= end {
            charge(work, 1)?;
            let offset = (self.next_tick as f64 - start) / slope;
            let birth_time = last
                .checked_add(Duration::try_from_secs_f64(offset.max(0.)).map_err(|_| {
                    RenderError::Input("particle audio birth timestamp overflow".into())
                })?)
                .ok_or_else(|| RenderError::Input("particle audio birth clock overflow".into()))?
                .min(now);
            self.expire(birth_time);
            if self.living.len() < capacity as usize {
                self.admitted = self.admitted.checked_add(1).ok_or_else(|| {
                    RenderError::Input("particle admitted sequence overflow".into())
                })?;
                let mut rng = random_for_birth(seed, self.admitted);
                let death = birth_time
                    .checked_add(Duration::from_secs_f32(lifetime.draw(&mut rng)))
                    .ok_or_else(|| RenderError::Input("particle expiry overflow".into()))?;
                self.living.insert(self.admitted, birth_time);
                self.deaths.push(Reverse((death, self.admitted)));
            }
            self.next_tick += 1;
        }
        self.expire(now);
        self.emitted = end;
        self.last_time = Some(now);
        Ok(())
    }

    /// Removes every particle expired at or before `time`.
    fn expire(&mut self, time: Duration) {
        while let Some(Reverse((death, id))) = self.deaths.peek().copied() {
            if death > time {
                break;
            }
            self.deaths.pop();
            self.living.remove(&id);
        }
    }
}

/// Optional natural-death and birth event outputs of one pool advance.
#[derive(Default)]
struct PoolSinks<'a> {
    deaths: Option<&'a mut Vec<NaturalDeath>>,
    births: Option<&'a mut Vec<NaturalDeath>>,
}

impl EmissionPool {
    fn tick_time(tick: u64, rate: f64) -> Result<Duration, RenderError> {
        Duration::try_from_secs_f64(tick as f64 / rate)
            .map_err(|_| RenderError::Input("particle emission timestamp overflow".into()))
    }

    #[cfg(test)]
    fn advance(
        &mut self,
        now: Duration,
        rate: f32,
        capacity: u32,
        lifetime: impl Into<Lifetime>,
        seed: u64,
    ) -> Result<usize, RenderError> {
        self.advance_events(
            now,
            rate,
            capacity,
            lifetime.into(),
            seed,
            PoolSinks::default(),
            &mut 0,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one pool clock step with optional event sinks and the frame work counter"
    )]
    fn advance_events(
        &mut self,
        now: Duration,
        rate: f32,
        capacity: u32,
        lifetime: Lifetime,
        seed: u64,
        sinks: PoolSinks<'_>,
        work: &mut usize,
    ) -> Result<usize, RenderError> {
        if self.last_time.is_some_and(|previous| previous > now) {
            *self = self.restarted();
        }
        let rate = f64::from(rate);
        if now.as_secs_f64() * rate >= u64::MAX as f64 {
            return Err(RenderError::Input(
                "particle emission clock exceeds supported tick range".into(),
            ));
        }
        self.next_tick = self.next_tick.max(1);
        let result = self.advance_inner(now, rate, capacity, lifetime, seed, sinks, work);
        if result.is_err() {
            // A failed replay cannot turn into an apparently successful partial scene.
            *self = self.restarted();
        }
        result
    }

    /// An empty pool with the same emission window.
    fn restarted(&self) -> Self {
        Self {
            end: self.end,
            ..Self::default()
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one pool clock step with optional event sinks and the frame work counter"
    )]
    fn advance_inner(
        &mut self,
        now: Duration,
        rate: f64,
        capacity: u32,
        lifetime: Lifetime,
        seed: u64,
        sinks: PoolSinks<'_>,
        work: &mut usize,
    ) -> Result<usize, RenderError> {
        let PoolSinks {
            mut deaths,
            mut births,
        } = sinks;
        let mut events = 0;
        loop {
            let birth_time = Self::tick_time(self.next_tick, rate)?;
            // A bounded emission window (continuous event child) admits no
            // births at or after its end; expiries continue below.
            if birth_time > now || self.end.is_some_and(|end| birth_time >= end) {
                break;
            }
            events += 1;
            charge(work, 1)?;
            while let Some(Reverse((death, id))) = self.deaths.peek().copied() {
                if death > birth_time {
                    break;
                }
                self.deaths.pop();
                let born = self
                    .living
                    .remove(&id)
                    .expect("natural death belongs to a live admission");
                if let Some(events) = deaths.as_deref_mut() {
                    events.push(NaturalDeath {
                        birth: id,
                        born,
                        at: death,
                    });
                }
            }
            if self.living.len() == capacity as usize {
                let Reverse((death, _)) = *self.deaths.peek().expect("full pool has an expiry");
                if death > now {
                    break;
                }
                // Full-pool ticks are dropped, never accumulated as an emission burst.
                // Jump directly to the first tick at/after the earliest expiry.
                let mut next = (death.as_secs_f64() * rate).ceil() as u64;
                next = next.max(self.next_tick + 1);
                while Self::tick_time(next, rate)? < death {
                    next += 1;
                }
                while next > self.next_tick + 1 && Self::tick_time(next - 1, rate)? >= death {
                    next -= 1;
                }
                self.next_tick = next;
                continue;
            }
            self.admitted = self
                .admitted
                .checked_add(1)
                .ok_or_else(|| RenderError::Input("particle admitted sequence overflow".into()))?;
            let mut rng = random_for_birth(seed, self.admitted);
            let lifetime = Duration::from_secs_f32(lifetime.draw(&mut rng));
            let death = birth_time
                .checked_add(lifetime)
                .ok_or_else(|| RenderError::Input("particle expiry overflow".into()))?;
            self.living.insert(self.admitted, birth_time);
            if let Some(events) = births.as_deref_mut() {
                events.push(NaturalDeath {
                    birth: self.admitted,
                    born: birth_time,
                    at: birth_time,
                });
            }
            self.deaths.push(Reverse((death, self.admitted)));
            self.next_tick += 1;
        }
        while let Some(Reverse((death, id))) = self.deaths.peek().copied() {
            if death > now {
                break;
            }
            self.deaths.pop();
            let born = self
                .living
                .remove(&id)
                .expect("natural death belongs to a live admission");
            if let Some(events) = deaths.as_deref_mut() {
                events.push(NaturalDeath {
                    birth: id,
                    born,
                    at: death,
                });
            }
        }
        self.last_time = Some(now);
        Ok(events)
    }
}

fn random_for_birth(seed: u64, birth: u64) -> Random {
    Random(seed ^ birth.wrapping_mul(0x9e37_79b9_7f4a_7c15))
}

#[derive(Debug)]
struct SampleMotion {
    initial: continuous::Initial,
    velocity: [f64; 3],
    /// Per-axis `oscillateposition` draws: frequency, amplitude (times mask
    /// and speed) and phase.
    oscillation: [[f32; 3]; 3],
    lifetime: f32,
}

#[derive(Debug)]
struct LocalSample {
    instance: Instance,
    motion: SampleMotion,
}

#[derive(Debug, Clone, Copy)]
struct NoiseBirthClockOverflow;

impl NoiseBirthClockOverflow {
    fn into_render(self) -> RenderError {
        RenderError::Input("particle birth noise source clock overflow".into())
    }
}

#[derive(Debug)]
struct SnapshotParticle {
    birth: u64,
    born: Duration,
    age: Duration,
    frame: Option<atlas::FrameSample>,
}

#[derive(Debug)]
struct PendingSample {
    instance: Instance,
    request: continuous::Request,
    clock: Result<continuous::Clock, continuous::ClockError>,
    frame: Option<atlas::FrameSample>,
    known_basis: Option<worldspace::Matrix>,
    lifetime: f32,
}

type PreparedSample = Result<Option<PendingSample>, (u64, NoiseBirthClockOverflow)>;

impl PendingSample {
    fn admitted(sample: &PreparedSample) -> &Self {
        let Ok(Some(entry)) = sample else {
            unreachable!("ordered admission retains only admitted samples");
        };
        entry
    }

    fn admitted_mut(sample: &mut PreparedSample) -> &mut Self {
        let Ok(Some(entry)) = sample else {
            unreachable!("ordered admission retains only admitted samples");
        };
        entry
    }
}

#[derive(Debug)]
struct Simulation {
    birth_cache: Vec<Option<(u64, birth_cache::Birth)>>,
    allow_birth_cache: bool,
    #[cfg(test)]
    birth_work: birth_cache::Work,
    #[cfg(test)]
    reference_births: bool,
    worldspace: Option<worldspace::State>,
    angular_motion: Option<ParticleAngularMotion>,
    trail: Option<wlr_content::ParticleTrail>,
    rope: Option<wlr_content::ParticleRope>,
    perspective: bool,
    rotation_min: [f32; 3],
    rotation_max: [f32; 3],
    max_count: u32,
    rate: f32,
    emission_burst: Option<u32>,
    /// Audio-driven rate (decision `particles/sound-emitter-pulse-law`) and the response of the frame being
    /// prepared (set by [`ParticleRenderer::set_audio_spectrum`]).
    audio: Option<wlr_content::ParticleAudioResponse>,
    audio_response: f32,
    burst_finished: bool,
    track_deaths: bool,
    track_births: bool,
    event_clock: Option<Duration>,
    pending_deaths: Vec<NaturalDeath>,
    pending_births: Vec<NaturalDeath>,
    /// Speed of this system's clock against the scene clock.
    playback_rate: f64,
    start_time: f32,
    sequence_multiplier: f32,
    random_frame: bool,
    frame_blend: bool,
    speed: f32,
    size_multiplier: f32,
    color_multiplier: [f32; 3],
    emitter_origin: [f32; 3],
    emitter_shape: ParticleEmitterShape,
    emitter_speed: [f32; 2],
    sequence: Option<wlr_content::ParticleSequence>,
    alpha: Option<ParticleAlpha>,
    alpha_oscillation: Option<ParticleAlphaOscillation>,
    alpha_change: Option<wlr_content::ParticleAlphaChange>,
    alpha_composition: ParticleAlphaComposition,
    size_oscillation: Option<ParticleSizeOscillation>,
    color_change: Option<ParticleColorChange>,
    turbulent_velocity: Option<turbulence::Field>,
    /// Shared continuous solver, including pointer attraction when authored.
    turbulence: Option<continuous::Field>,
    source_origin: Duration,
    continuous_time: Option<Duration>,
    alpha_multiplier: f32,
    directions: [f32; 3],
    sign: [f32; 3],
    lifetime: [f32; 2],
    lifetime_exponent: f32,
    size: [f32; 2],
    size_exponent: f32,
    size_changes: Vec<ParticleSizeChange>,
    velocity_min: [f32; 3],
    velocity_max: [f32; 3],
    color_min: [f32; 3],
    color_max: [f32; 3],
    gravity: [f32; 3],
    linear_drag: f32,
    frequency: [f32; 2],
    phase: [f32; 2],
    amplitude: [f32; 2],
    mask: [f32; 3],
    fade_in: f32,
    fade_out: f32,
    seed: u64,
    pool: Option<EmissionPool>,
    /// Buffers of the last consumed snapshot, refilled by the next one so a
    /// steady frame does not allocate (see [`Simulation::recycle`]).
    spare: Snapshot,
    /// Second buffer set for rope rebuilds: input particles vs output segments.
    rope_spare: Snapshot,
    snapshot_inputs: Vec<SnapshotParticle>,
    prepared_samples: Vec<PreparedSample>,
    continuous_batch: continuous::Batch,
    #[cfg(test)]
    unbatched_continuous: bool,
}

impl Simulation {
    /// One draw picks a point between both colours for all channels: a range of
    /// greys stays grey (decision `particles/colorrandom-one-draw`).
    fn birth_color(&self, axis: usize, tint: f32) -> f32 {
        let (min, max) = (self.color_min[axis], self.color_max[axis]);
        (min + (max - min) * tint) * self.color_multiplier[axis]
    }

    const SNAPSHOT_SLOT_BYTES: u64 = (std::mem::size_of::<SnapshotParticle>()
        + std::mem::size_of::<PreparedSample>()) as u64
        + continuous::Batch::SLOT_BYTES;

    fn rate_birth_window(&self) -> u64 {
        (self.rate * self.lifetime[0].max(self.lifetime[1])).ceil() as u64
    }

    fn max_snapshot_batch(&self, event_child: bool) -> usize {
        if self.turbulence.is_none() {
            0
        } else if let Some(count) = self.emission_burst {
            count.min(self.max_count) as usize
        } else if self.rate == 0. {
            0
        } else if self.pool.is_some() || event_child {
            // Continuous event children use a pool once their slot is admitted.
            self.max_count as usize
        } else {
            // The analytic loop visits the full window. Pool selection uses the
            // f64 product, and the valid integer cap is exactly representable in
            // f32, so rounding the product for the loop cannot exceed that cap.
            self.rate_birth_window() as usize
        }
    }

    /// Retained buffers. The scene also charges temporary broadcast records.
    fn snapshot_reservation(max_batch: usize) -> Option<u64> {
        (max_batch as u64)
            .checked_mul(Self::SNAPSHOT_SLOT_BYTES)?
            .checked_add(
                continuous::Batch::prefix_capacity(max_batch) as u64
                    * std::mem::size_of::<usize>() as u64,
            )
    }

    #[cfg(test)]
    fn new(system: &ParticleSystem, seed: u64) -> Result<Self, RenderError> {
        Self::new_for_slot(system, seed, false)
    }

    fn new_for_slot(
        system: &ParticleSystem,
        seed: u64,
        event_child: bool,
    ) -> Result<Self, RenderError> {
        let mut simulation = Self::validated(system, seed)?;
        let max_batch = simulation.max_snapshot_batch(event_child);
        simulation.snapshot_inputs = Vec::with_capacity(max_batch);
        simulation.prepared_samples = Vec::with_capacity(max_batch);
        simulation.continuous_batch = continuous::Batch::with_capacity(max_batch);
        Ok(simulation)
    }

    // Scene reservation validates the same configuration before allocating scratch buffers.
    fn validated(system: &ParticleSystem, seed: u64) -> Result<Self, RenderError> {
        if system.size_changes.len() > MAX_SIZE_CHANGES {
            return Err(RenderError::Input(
                "particle sizechange count exceeds 64".into(),
            ));
        }
        let result = Self {
            birth_cache: Vec::new(),
            allow_birth_cache: true,
            #[cfg(test)]
            birth_work: birth_cache::Work::default(),
            #[cfg(test)]
            reference_births: false,
            worldspace: system
                .placement
                .worldspace
                .then(|| worldspace::State::new(system.placement.model))
                .transpose()?,
            angular_motion: system.angular_motion,
            trail: system.trail,
            rope: system.rope,
            perspective: system.perspective,
            rotation_min: system.rotation_min,
            rotation_max: system.rotation_max,
            max_count: system.max_count,
            rate: system.rate,
            emission_burst: system.emission_burst,
            burst_finished: false,
            track_deaths: system
                .event_children
                .iter()
                .any(|child| child.trigger == wlr_content::ParticleEventTrigger::Death),
            track_births: system
                .event_children
                .iter()
                .any(|child| child.trigger != wlr_content::ParticleEventTrigger::Death),
            event_clock: None,
            pending_deaths: Vec::new(),
            pending_births: Vec::new(),
            playback_rate: f64::from(system.playback_rate),
            start_time: system.start_time,
            sequence_multiplier: system.sequence_multiplier,
            random_frame: system.random_frame,
            frame_blend: system.frame_blend,
            speed: system.speed,
            size_multiplier: system.size_multiplier,
            color_multiplier: system.color_multiplier,
            emitter_origin: system.emitter_origin,
            emitter_shape: system.emitter_shape,
            emitter_speed: system.emitter_speed,
            sequence: system.sequence,
            alpha: system.alpha,
            alpha_oscillation: system.alpha_oscillation,
            alpha_change: system.alpha_change,
            alpha_composition: system.alpha_composition,
            size_oscillation: system.size_oscillation,
            color_change: system.color_change,
            turbulent_velocity: system.turbulent_velocity.map(turbulence::Field::new),
            turbulence: continuous::Field::for_system(system, seed)?,
            source_origin: Duration::ZERO,
            continuous_time: None,
            alpha_multiplier: system.alpha_multiplier,
            directions: system.directions,
            sign: system.sign,
            lifetime: system.lifetime,
            lifetime_exponent: system.lifetime_exponent,
            size: system.size,
            size_exponent: system.size_exponent,
            // Simulation owns this bounded list independently of the loaded Scene.
            // This setup copy never runs in snapshot/particle hot paths.
            size_changes: system.size_changes.clone(),
            velocity_min: system.velocity_min,
            velocity_max: system.velocity_max,
            color_min: system.color_min,
            color_max: system.color_max,
            gravity: system.gravity,
            linear_drag: system.linear_drag,
            frequency: system.oscillation_frequency,
            phase: system.oscillation_phase,
            amplitude: system.oscillation_scale,
            mask: system.oscillation_mask,
            fade_in: system.fade_in,
            fade_out: system.fade_out,
            seed,
            audio: system.audio_emission,
            audio_response: 0.,
            pool: (((!system.event_children.is_empty()
                || system.placement.worldspace
                || system.audio_emission.is_some())
                && system.emission_burst.is_none())
                || (system.rate as f64 * system.lifetime[0].max(system.lifetime[1]) as f64).ceil()
                    > f64::from(system.max_count))
            .then(EmissionPool::default),
            spare: Snapshot::default(),
            rope_spare: Snapshot::default(),
            snapshot_inputs: Vec::new(),
            prepared_samples: Vec::new(),
            continuous_batch: continuous::Batch::default(),
            #[cfg(test)]
            unbatched_continuous: false,
        };
        result.validate(&system.control_points)?;
        Ok(result)
    }

    fn validate(&self, control: &wlr_content::ParticleControlPoints) -> Result<(), RenderError> {
        let wlr_content::ParticleControlPoints {
            attractions,
            vortices,
            ..
        } = control;
        let values = [
            self.rate,
            self.start_time,
            self.speed,
            self.size_multiplier,
            self.size_exponent,
            self.lifetime_exponent,
            self.alpha_multiplier,
            self.fade_in,
            self.fade_out,
            self.linear_drag,
        ];
        let vectors: &[&[f32]] = &[
            &self.rotation_min,
            &self.rotation_max,
            &self.color_multiplier,
            &self.emitter_origin,
            &self.directions,
            &self.sign,
            &self.lifetime,
            &self.size,
            &self.emitter_speed,
            &self.sequence.map_or([0.; 3], |sequence| sequence.start),
            &self.sequence.map_or([0.; 3], |sequence| sequence.end),
            &self.velocity_min,
            &self.velocity_max,
            &self.color_min,
            &self.color_max,
            &self.gravity,
            &self.frequency,
            &self.phase,
            &self.amplitude,
            &self.mask,
        ];
        if values
            .iter()
            .chain(vectors.iter().flat_map(|v| v.iter()))
            .any(|v| !v.is_finite() || v.abs() > 1_000_000.0)
            || self
                .turbulent_velocity
                .as_ref()
                .is_some_and(|field| !field.settings.is_valid())
            || self.trail.is_some_and(|trail| !trail.is_valid())
            || self.rope.is_some_and(|shape| {
                !rope::rope_is_valid(shape, self.max_count) || self.trail.is_some()
            })
            || self.color_change.is_some_and(|change| !change.is_valid())
            || (self.alpha_change.is_some()
                != matches!(
                    self.alpha_composition,
                    ParticleAlphaComposition::ChangeThenOscillation
                        | ParticleAlphaComposition::OscillationThenChange
                ))
            || self.alpha_change.is_some_and(|change| {
                !change.is_valid() || self.fade_in != 0. || self.fade_out != 1.
            })
            || self
                .alpha_oscillation
                .is_some_and(|envelope| !envelope.is_valid())
            || (matches!(
                self.alpha_composition,
                ParticleAlphaComposition::OscillationThenFade
                    | ParticleAlphaComposition::OscillationThenChange
            ) && self.alpha_oscillation.is_none())
            || self.size_oscillation.is_some_and(|envelope| {
                let max = f64::from(self.size[0].max(self.size[1]))
                    * f64::from(self.size_multiplier)
                    * 0.5
                    * f64::from(envelope.scale[1]);
                !envelope.is_valid()
                    || !self.size_changes.is_empty()
                    || !max.is_finite()
                    || max > MAX_HALF_SIZE
            })
            || self.angular_motion.is_some_and(|motion| {
                motion
                    .velocity_min
                    .iter()
                    .chain(&motion.velocity_max)
                    .chain(&motion.acceleration)
                    .any(|value| !value.is_finite() || value.abs() > 1_000_000.)
                    || !motion.drag.is_finite()
                    || motion.drag.abs() > 1_000_000.
            })
            || self.audio.is_some_and(|audio| {
                !audio.is_valid()
                    || self.emission_burst.is_some()
                    || self.track_deaths
                    || self.track_births
            })
            || self.emission_burst.is_some_and(|count| {
                count == 0 || count > MAX_PARTICLES || self.rate != 0. || self.start_time != 0.
            })
            || !(1..=MAX_PARTICLES).contains(&self.max_count)
            || !(0.0..=wlr_content::PARTICLE_MAX_RATE).contains(&self.rate)
            || !self.sequence_multiplier.is_finite()
            || !(0.0..=1024.0).contains(&self.sequence_multiplier)
            || !(0. ..=wlr_content::PARTICLE_MAX_PREWARM * wlr_content::PARTICLE_MAX_PLAYBACK_RATE)
                .contains(&self.start_time)
            || !(0. ..=f64::from(wlr_content::PARTICLE_MAX_PLAYBACK_RATE))
                .contains(&self.playback_rate)
            || self.lifetime.iter().any(|v| *v <= 0.0 || *v > 3600.0)
            || match self.emitter_shape {
                ParticleEmitterShape::Sphere { distance } => distance
                    .iter()
                    .any(|value| !value.is_finite() || !(0. ..=1_000_000.).contains(value)),
                ParticleEmitterShape::Box {
                    distance_min,
                    distance_max,
                } => {
                    distance_min
                        .iter()
                        .chain(&distance_max)
                        .any(|value| !value.is_finite() || !(0. ..=1_000_000.).contains(value))
                        || self.sign != [0.; 3]
                }
            }
            || self.alpha.is_some_and(|alpha| {
                !(0. ..=1.).contains(&alpha.min)
                    || !(0. ..=1.).contains(&alpha.max)
                    || !alpha.exponent.is_finite()
                    || !(0. ..=1_000_000.).contains(&alpha.exponent)
                    || alpha.exponent == 0.
            })
            || self.alpha_multiplier < 0.
            || self
                .sequence
                .is_some_and(|sequence| !(2..=1024).contains(&sequence.count))
            || self.lifetime_exponent <= 0.
            || (self.lifetime_exponent != 1. && self.lifetime[0] > self.lifetime[1])
            || (self.emitter_speed != [0.; 2]
                && !matches!(self.emitter_shape, ParticleEmitterShape::Sphere { .. }))
            || self.size.iter().any(|v| *v <= 0.0)
            || self.size_multiplier <= 0.0
            || self.size_exponent <= 0.
            || (self.size_exponent != 1. && self.size[0] > self.size[1])
            || self.size_changes.iter().any(|change| {
                let max_birth_size = f64::from(self.size[0].max(self.size[1]))
                    * f64::from(self.size_multiplier)
                    * 0.5;
                !(0. ..=1.).contains(&change.start_time)
                    || !(change.start_time..=1.).contains(&change.end_time)
                    || [change.start_value, change.end_value]
                        .into_iter()
                        .any(|value| {
                            !(0. ..=1_000_000.).contains(&value)
                                || !(max_birth_size * f64::from(value)).is_finite()
                                || max_birth_size * f64::from(value) > MAX_HALF_SIZE
                        })
            })
            || !(0.0..=1.0).contains(&self.fade_in)
            // A fade-out start before the fade-in end is valid: the fade-in
            // branch wins up to its end, as in upstream `alphafade`
            // (3047405322 Rain_Splash: in 0.5, out 0.01; decision `particles/eventspawn-continuous-child`).
            || !(0.0..=1.0).contains(&self.fade_out)
            || self.sign.iter().any(|v| ![-1.0, 0.0, 1.0].contains(v))
        {
            return Err(RenderError::Input(
                "invalid bounded particle parameters".into(),
            ));
        }
        let max_life = self.lifetime[0].max(self.lifetime[1]);
        let operator_acceleration_bound: f64 = attractions
            .iter()
            .map(|attraction| f64::from(attraction.scale.abs()))
            .chain(
                vortices
                    .iter()
                    .map(|vortex| f64::from(vortex.speed[0].abs().max(vortex.speed[1].abs()))),
            )
            .sum();
        if !drag_fits_f32(
            self.linear_drag,
            self.speed,
            max_life,
            self.velocity_min.map(|v| {
                v - self
                    .turbulent_velocity
                    .as_ref()
                    .map_or(0., |field| field.settings.speed[1])
                    - self.emitter_speed[0].abs().max(self.emitter_speed[1].abs())
            }),
            self.velocity_max.map(|v| {
                v + self
                    .turbulent_velocity
                    .as_ref()
                    .map_or(0., |field| field.settings.speed[1])
                    + self.emitter_speed[0].abs().max(self.emitter_speed[1].abs())
            }),
            self.gravity
                .map(|axis| f64::from(axis.abs()) + operator_acceleration_bound),
            !attractions.is_empty() || !vortices.is_empty(),
        ) || self.angular_motion.is_some_and(|motion| {
            !drag_fits_f32(
                motion.drag,
                self.speed,
                max_life,
                motion.velocity_min,
                motion.velocity_max,
                motion.acceleration.map(|axis| f64::from(axis.abs())),
                false,
            )
        }) {
            return Err(RenderError::Input(
                "particle drag exceeds finite lifetime motion envelope".into(),
            ));
        }
        Ok(())
    }

    #[cfg(test)]
    fn snapshot(&mut self, time: Duration) -> Result<Vec<Instance>, RenderError> {
        self.snapshot_with_atlas(time, None)
            .map(|snapshot| snapshot.instances)
    }

    #[cfg(test)]
    fn snapshot_with_atlas(
        &mut self,
        time: Duration,
        atlas: Option<&atlas::Playback>,
    ) -> Result<Snapshot, RenderError> {
        let mut work = 0;
        let result = self.snapshot_with_atlas_budget(time, atlas, &mut work);
        if result.is_err() {
            self.reset_temporal();
        }
        result
    }

    fn snapshot_with_atlas_budget(
        &mut self,
        time: Duration,
        atlas: Option<&atlas::Playback>,
        work: &mut usize,
    ) -> Result<Snapshot, RenderError> {
        self.snapshot_reusing(time, atlas, work, None)
    }

    /// The system's own clock at a scene time: birth, life, motion and
    /// operators run on it (decision `particles/instance-rate-is-playback`).
    fn clock(&self, scene: Duration) -> Duration {
        scene.mul_f64(self.playback_rate)
    }

    fn has_continuous_motion(&self) -> bool {
        self.turbulence
            .as_ref()
            .is_some_and(continuous::Field::is_active)
    }

    #[cfg(test)]
    fn set_continuous_parallelism(&mut self, parallelism: continuous::Parallelism) {
        self.turbulence
            .as_mut()
            .unwrap()
            .set_parallelism(parallelism);
    }

    fn ordinary_births(&self) -> bool {
        self.allow_birth_cache
            && (self.rate * self.lifetime[0].max(self.lifetime[1])).ceil() as usize
                <= MAX_RETAINED_BIRTHS
            && self.pool.is_none()
            && self.emission_burst.is_none()
            && !self.track_deaths
            && !self.track_births
            && self.worldspace.is_none()
            && !self.has_continuous_motion()
            && self.trail.is_none()
            && self.turbulent_velocity.is_none()
            && self.emitter_speed == [0.; 2]
            && self.rope.is_none()
            && self.sequence.is_none()
    }

    fn lifetime_law(&self) -> Lifetime {
        Lifetime {
            range: self.lifetime,
            exponent: self.lifetime_exponent,
        }
    }

    fn snapshot_reusing(
        &mut self,
        time: Duration,
        atlas: Option<&atlas::Playback>,
        work: &mut usize,
        reuse: Option<Vec<Instance>>,
    ) -> Result<Snapshot, RenderError> {
        let snapshot = self.snapshot_particles(time, atlas, work, reuse)?;
        match self.rope {
            None => Ok(snapshot),
            Some(rope) => self.rope_snapshot(rope, snapshot, work),
        }
    }

    /// Storage for a new snapshot: `reuse` instances if given, otherwise the
    /// spare buffers returned by [`Simulation::recycle`]; always empty.
    fn fresh_snapshot(&mut self, reuse: Option<Vec<Instance>>) -> Snapshot {
        let mut result = std::mem::take(&mut self.spare).cleared();
        if let Some(mut instances) = reuse {
            instances.clear();
            result.instances = instances;
        }
        result
    }

    /// Returns a consumed snapshot's buffers for the next frame. An empty,
    /// never-filled snapshot (an inactive event node) keeps the current spare.
    fn recycle(&mut self, snapshot: Snapshot) {
        if snapshot.instances.capacity() >= self.spare.instances.capacity() {
            self.spare = snapshot;
        }
    }

    fn record_source(
        &self,
        result: &mut Snapshot,
        instance: &Option<Instance>,
        birth: u64,
        born: Duration,
        age: Duration,
    ) {
        if matches!(self.rope, Some(wlr_content::ParticleRope::Trail { .. })) && instance.is_some()
        {
            result.sources.push((birth, born, age));
        }
    }

    fn snapshot_sampled<T>(
        &mut self,
        mut particles: impl Iterator<Item = T>,
        mut prepare: impl FnMut(&mut Self, T) -> Result<SnapshotParticle, RenderError>,
        result: &mut Snapshot,
        work: &mut usize,
    ) -> Result<(), RenderError> {
        let batched = self.has_continuous_motion();
        #[cfg(test)]
        let batched = batched && !self.unbatched_continuous;
        if !batched {
            for particle in particles {
                let SnapshotParticle {
                    birth,
                    born,
                    age,
                    frame,
                } = prepare(self, particle)?;
                let instance = self.sample_state(birth, born, age, true, work)?;
                self.record_source(result, &instance, birth, born, age);
                result.push(instance, frame);
            }
            return Ok(());
        }

        let deaths_before = self.pending_deaths.len();
        let mut inputs = std::mem::take(&mut self.snapshot_inputs);
        let mut prepared = std::mem::take(&mut self.prepared_samples);
        let collected: Result<(), RenderError> = particles.try_for_each(|particle| {
            inputs.push(prepare(self, particle)?);
            Ok(())
        });

        let prepare_sample = |input: &SnapshotParticle| self.prepare_continuous_sample(input);
        if inputs.len() >= PARALLEL_MIN_PARTICLES
            && let Some(field) = &self.turbulence
            && let Some(pool) = field.parallel_pool()
        {
            prepared.resize_with(inputs.len(), || Ok(None));
            let mut output = prepared.as_mut_slice();
            let ranges =
                frame_pool::chunk_ranges(inputs.len(), pool.current_num_threads(), |end| end);
            let chunks = ranges.map(|range| {
                let slots = frame_pool::take_chunk(&mut output, range.len());
                (&inputs[range], slots)
            });
            let timing = frame_pool::broadcast_chunks(
                pool,
                chunks,
                field.pool_timing.is_some(),
                |(inputs, slots)| {
                    for (input, slot) in inputs.iter().zip(slots) {
                        *slot = prepare_sample(input);
                    }
                },
            );
            if let Some(total) = self
                .turbulence
                .as_mut()
                .and_then(|field| field.pool_timing.as_mut())
            {
                total.add(timing);
            }
        } else {
            prepared.extend(inputs.iter().map(prepare_sample));
        }
        inputs.clear();
        self.snapshot_inputs = inputs;

        // Callers reset temporal state on failure, so admissions past an earlier
        // integration error are never observed. Compact the array in place only
        // when preparation skips particles.
        let mut admitted = Ok(());
        prepared.retain_mut(|sample| {
            if admitted.is_err() {
                return false;
            }
            let entry = match sample {
                Ok(Some(entry)) => entry,
                Ok(None) => return false,
                Err((birth, error)) => {
                    admitted = Err((*birth, error.into_render()));
                    return false;
                }
            };
            // Snapshot birth IDs are strictly increasing. Each admission
            // inserts only its own ID, leaving later frozen bases intact.
            if entry.known_basis.is_none()
                && let Some(state) = &mut self.worldspace
            {
                let continuous::Query { birth, born, .. } = entry.request.query;
                match state.basis(birth, born, entry.lifetime, self.max_count) {
                    Ok(basis) => entry.request.apply_basis(basis),
                    Err(error) => {
                        admitted = Err((birth, error));
                        return false;
                    }
                }
            }
            true
        });
        let committed = self.finish_snapshot_batch(&mut prepared, result, work);
        prepared.clear();
        self.prepared_samples = prepared;
        // The admitted prefix precedes either preparation error in particle order.
        if let Err((birth, error)) = committed.and(admitted) {
            let keep =
                self.pending_deaths[deaths_before..].partition_point(|death| death.birth <= birth);
            self.pending_deaths.truncate(deaths_before + keep);
            return Err(error);
        }
        collected
    }

    fn prepare_continuous_sample(&self, input: &SnapshotParticle) -> PreparedSample {
        let SnapshotParticle {
            birth,
            born,
            age,
            frame,
        } = *input;
        let Some(LocalSample {
            mut instance,
            motion,
        }) = self
            .prepare_motion(birth, born, age, true)
            .map_err(|error| (birth, error))?
        else {
            return Ok(None);
        };
        let known_basis = self.worldspace.as_ref().and_then(|state| {
            instance.birth_model = worldspace::IDENTITY;
            state.stored_basis(birth, born)
        });
        let request = self.continuous_request(birth, born, age, &motion, known_basis);
        Ok(Some(PendingSample {
            instance,
            clock: continuous::Clock::new(request.query),
            request,
            frame,
            known_basis,
            lifetime: motion.lifetime,
        }))
    }

    fn finish_snapshot_batch(
        &mut self,
        pending: &mut [PreparedSample],
        result: &mut Snapshot,
        work: &mut usize,
    ) -> Result<(), (u64, RenderError)> {
        let worldspace = self.worldspace.is_some();
        let trail = self.trail.is_some();
        let track_sources = matches!(self.rope, Some(wlr_content::ParticleRope::Trail { .. }));
        let finish = |entry: &mut PendingSample, motion| {
            Self::finish_state(
                &mut entry.instance,
                [0.; 3],
                worldspace,
                trail,
                Some((&entry.request, motion)),
            )?;
            Ok(entry.instance.apply_frame(entry.frame))
        };
        let mut push = |entry: &PendingSample, page| {
            if track_sources {
                let continuous::Query {
                    birth, born, age, ..
                } = entry.request.query;
                result.sources.push((birth, born, age));
            }
            if let Some(page) = page {
                result.pages.push(page);
            }
            result.instances.push(entry.instance);
        };
        let field = self
            .turbulence
            .as_mut()
            .expect("batch requires an active field");
        let batch = &mut self.continuous_batch;
        field.integrate_batch(pending, self.max_count, *work, batch, finish);
        let prefix = field.commit_batch(pending, self.max_count, work, batch, &mut push)?;
        for entry in pending[prefix..]
            .iter_mut()
            .map(PendingSample::admitted_mut)
        {
            let birth = entry.request.query.birth;
            let at_birth = |error| (birth, error);
            let motion = field
                .sample_prepared(&entry.request, entry.clock, self.max_count, work)
                .map_err(at_birth)?;
            let page = finish(entry, motion).map_err(at_birth)?;
            push(entry, page);
        }
        Ok(())
    }

    fn snapshot_particles(
        &mut self,
        time: Duration,
        atlas: Option<&atlas::Playback>,
        work: &mut usize,
        reuse: Option<Vec<Instance>>,
    ) -> Result<Snapshot, RenderError> {
        if let Some(state) = &mut self.worldspace {
            let now = if self.emission_burst.is_some() {
                time
            } else {
                time.checked_add(Duration::from_secs_f32(self.start_time))
                    .ok_or_else(|| RenderError::Input("worldspace prewarm clock overflow".into()))?
            };
            state.begin(now);
        }
        if let Some(field) = self.turbulence.as_mut().filter(|field| field.is_active()) {
            if self.continuous_time.is_some_and(|last| time < last) {
                field.reset();
            }
            field.begin_frame();
            self.continuous_time = Some(time);
        }
        if let Some(count) = self.emission_burst {
            let now = time; // Finite event children explicitly forbid prewarm.
            if self.event_clock.is_some_and(|previous| previous > now) {
                self.event_clock = None;
                self.pending_deaths.clear();
            }
            let mut result = self.fresh_snapshot(reuse);
            let mut naturally_finished = true;
            self.snapshot_sampled(
                1..=u64::from(count.min(self.max_count)),
                |simulation, birth| {
                    let mut rng = random_for_birth(simulation.seed, birth);
                    let death = Duration::from_secs_f32(simulation.lifetime_law().draw(&mut rng));
                    naturally_finished &= death <= now;
                    if simulation.track_deaths
                        && death <= now
                        && simulation
                            .event_clock
                            .is_none_or(|previous| previous < death)
                    {
                        simulation.pending_deaths.push(NaturalDeath {
                            birth,
                            born: Duration::ZERO,
                            at: death,
                        });
                    }
                    Ok(SnapshotParticle {
                        birth,
                        born: Duration::ZERO,
                        age: now,
                        frame: atlas.map(|atlas| simulation.atlas_frame(atlas, birth, now)),
                    })
                },
                &mut result,
                work,
            )?;
            self.event_clock = Some(now);
            // Rendering rounds age to f32; lifecycle retains exact Duration expiry.
            self.burst_finished = naturally_finished;
            return Ok(result);
        }
        if self.rate == 0. {
            return Ok(self.fresh_snapshot(reuse));
        }
        let lifetime = self.lifetime_law();
        if self.pool.is_some() {
            let mut result = self.fresh_snapshot(reuse);
            let pool = self.pool.as_mut().expect("pool checked above");
            let now = time
                .checked_add(Duration::from_secs_f32(self.start_time))
                .ok_or_else(|| RenderError::Input("particle prewarm clock overflow".into()))?;
            if self.audio.is_some() {
                pool.advance_warped(
                    now,
                    f64::from(self.rate) * f64::from(self.audio_response.clamp(0., 1.)),
                    self.max_count,
                    lifetime,
                    self.seed,
                    work,
                )?;
            } else {
                pool.advance_events(
                    now,
                    self.rate,
                    self.max_count,
                    lifetime,
                    self.seed,
                    PoolSinks {
                        deaths: self.track_deaths.then_some(&mut self.pending_deaths),
                        births: self.track_births.then_some(&mut self.pending_births),
                    },
                    work,
                )?;
            }
            let pool = self
                .pool
                .as_ref()
                .expect("pool remains present after advance");
            if let Some(end) = pool.end {
                // A windowed (event child) emitter is done once no birth can
                // follow and its last particle expired.
                self.burst_finished = now >= end && pool.living.is_empty();
            }
            if !self.has_continuous_motion()
                && self.trail.is_none()
                && self.worldspace.is_none()
                && self.rope.is_none()
            {
                // Ordinary pooled systems need only shared borrows: avoid copying
                // every living ID just to enter the mutable new-physics solver.
                for (&id, &born) in &pool.living {
                    let age = now - born;
                    let frame = atlas.map(|atlas| self.atlas_frame(atlas, id, age));
                    let noise_born = self
                        .noise_birth_time(born)
                        .map_err(NoiseBirthClockOverflow::into_render)?;
                    result.push(self.particle_at(id, noise_born, age.as_secs_f32()), frame);
                }
                return Ok(result);
            }
            // Temporarily own the pool so sampling can borrow the living set
            // while mutating the rest of the simulation.
            let pool = self
                .pool
                .take()
                .expect("pool remains present after advance");
            let sampled = self.snapshot_sampled(
                pool.living.iter().map(|(&id, &born)| (id, born)),
                |simulation, (birth, born)| {
                    let age = now - born;
                    Ok(SnapshotParticle {
                        birth,
                        born,
                        age,
                        frame: atlas.map(|atlas| simulation.atlas_frame(atlas, birth, age)),
                    })
                },
                &mut result,
                work,
            );
            self.pool = Some(pool);
            sampled?;
            return Ok(result);
        }
        // Preserve established f64->f32 physics arithmetic. The separate atlas
        // phase retains active Duration/prewarm/birth precision BEFORE that cast.
        let now = time.as_secs_f64() + f64::from(self.start_time);
        let animated_now = if atlas.is_some() {
            Some(
                time.checked_add(Duration::from_secs_f32(self.start_time))
                    .ok_or_else(|| {
                        RenderError::Input("particle animation prewarm clock overflow".into())
                    })?,
            )
        } else {
            None
        };
        let last = (now * f64::from(self.rate)).floor() as u64;
        let window = self.rate_birth_window();
        let first = last.saturating_sub(window).saturating_add(1).max(1);
        let capacity = window.min(u64::from(self.max_count)) as usize;
        let mut result = self.fresh_snapshot(reuse);
        if result.instances.capacity() < capacity {
            #[cfg(test)]
            {
                self.birth_work.instance_capacity_requests += 1;
                self.birth_work.instance_requested_bytes +=
                    (capacity * std::mem::size_of::<Instance>()) as u64;
            }
            result.instances.reserve_exact(capacity);
        }
        let frame = |simulation: &Self, birth| -> Result<_, RenderError> {
            if let (Some(atlas), Some(active_now)) = (atlas, animated_now) {
                let born = EmissionPool::tick_time(birth, f64::from(simulation.rate))?;
                let age = active_now.checked_sub(born).ok_or_else(|| {
                    RenderError::Input("particle animation birth exceeds active clock".into())
                })?;
                Ok(Some(simulation.atlas_frame(atlas, birth, age)))
            } else {
                Ok(None)
            }
        };
        if self.has_continuous_motion() || self.trail.is_some() || self.rope.is_some() {
            let exact_now = time.checked_add(Duration::from_secs_f32(self.start_time));
            self.snapshot_sampled(
                first..=last,
                |simulation, birth| {
                    let frame = frame(simulation, birth)?;
                    let born = EmissionPool::tick_time(birth, f64::from(simulation.rate))?;
                    let now = exact_now.ok_or_else(|| {
                        RenderError::Input("continuous prewarm clock overflow".into())
                    })?;
                    let age = now.checked_sub(born).ok_or_else(|| {
                        RenderError::Input("continuous birth exceeds source time".into())
                    })?;
                    Ok(SnapshotParticle {
                        birth,
                        born,
                        age,
                        frame,
                    })
                },
                &mut result,
                work,
            )?;
            return Ok(result);
        }
        let cached = self.ordinary_births() && atlas.is_none();
        #[cfg(test)]
        let cached = cached && !self.reference_births;
        if cached && self.birth_cache.len() != capacity {
            self.birth_cache = (0..capacity).map(|_| None).collect();
        }
        for birth in first..=last {
            let age = now - birth as f64 / f64::from(self.rate);
            let frame = frame(self, birth)?;
            if cached && capacity != 0 {
                let index = (birth % capacity as u64) as usize;
                if self.birth_cache[index]
                    .as_ref()
                    .is_none_or(|(id, _)| *id != birth)
                {
                    let sample = self.sample_birth(birth);
                    #[cfg(test)]
                    {
                        self.birth_work.birth_samples += 1;
                    }
                    self.birth_cache[index] = Some((birth, sample));
                }
                #[cfg(test)]
                {
                    self.birth_work.cached_evaluations += 1;
                }
                let sample = &self.birth_cache[index]
                    .as_ref()
                    .expect("populated birth slot")
                    .1;
                result.push(self.cached_particle(sample, age as f32), frame);
                continue;
            }
            #[cfg(test)]
            {
                self.birth_work.reference_evaluations += 1;
            }
            result.push(
                self.particle_at(
                    birth,
                    if self.turbulent_velocity.is_some() {
                        EmissionPool::tick_time(birth, f64::from(self.rate))?
                    } else {
                        Duration::ZERO
                    },
                    age as f32,
                ),
                frame,
            );
        }
        Ok(result)
    }

    #[cfg(test)]
    fn particle(&self, birth: u64, age: f32) -> Option<Instance> {
        self.particle_at(
            birth,
            if self.turbulent_velocity.is_some() {
                EmissionPool::tick_time(birth, f64::from(self.rate))
                    .expect("valid test birth timestamp")
            } else {
                Duration::ZERO
            },
            age,
        )
    }

    fn particle_at(&self, birth: u64, born: Duration, age: f32) -> Option<Instance> {
        self.particle_state(birth, born, age, true)
    }

    fn particle_state(
        &self,
        birth: u64,
        born: Duration,
        age: f32,
        alive_only: bool,
    ) -> Option<Instance> {
        self.particle_state_motion(birth, born, age, alive_only, None)
    }

    fn particle_state_motion(
        &self,
        birth: u64,
        born: Duration,
        age: f32,
        alive_only: bool,
        initial: Option<&mut SampleMotion>,
    ) -> Option<Instance> {
        let need_motion = initial.is_some();
        let mut rng = random_for_birth(self.seed, birth);
        let lifetime = self.lifetime_law().draw(&mut rng);
        if age < 0.0 || (alive_only && age >= lifetime) {
            return None;
        }
        let mut position = match self.emitter_shape {
            ParticleEmitterShape::Sphere { distance } => {
                // Preserve the established sphere stream, including unused flat Z draw.
                let theta = rng.range([0., TAU]);
                if self.perspective {
                    let z = rng.range([-1., 1.]);
                    let radial = (1. - z * z).max(0.).sqrt();
                    let radius = rng.range(distance.map(|r| r * r * r)).cbrt();
                    [
                        radial * theta.cos() * radius,
                        radial * theta.sin() * radius,
                        z * radius,
                    ]
                } else {
                    let radius = rng.range(distance.map(|r| r * r)).sqrt();
                    [
                        theta.cos() * radius,
                        theta.sin() * radius,
                        rng.range([-distance[1], distance[1]]),
                    ]
                }
            }
            ParticleEmitterShape::Box {
                distance_min,
                distance_max,
            } => {
                let samples = std::array::from_fn(|_| [rng.unit(), rng.unit()]);
                box_position(distance_min, distance_max, samples)
            }
        };
        for (axis, value) in position.iter_mut().enumerate() {
            *value *= self.directions[axis];
            if self.sign[axis] != 0.0 {
                *value = value.abs() * self.sign[axis];
            }
        }
        // Radial emitter speed points away from the spawn center, along the
        // scaled and sign-folded volume offset (upstream: +Y for a zero offset).
        let emitter_velocity = self.emitter_velocity(birth, position);
        for (axis, value) in position.iter_mut().enumerate() {
            *value += self.emitter_origin[axis] * if axis == 1 { -1.0 } else { 1.0 };
        }
        if let Some(sequence) = self.sequence {
            // The n-th admission spawns at its step between the two points.
            let t = sequence.fraction(birth.saturating_sub(1));
            position = std::array::from_fn(|axis| {
                (sequence.start[axis] + (sequence.end[axis] - sequence.start[axis]) * t)
                    * if axis == 1 { -1.0 } else { 1.0 }
            });
        }
        // Noise samples existing port-local emitter coordinates, including its
        // established Y conversion. Only authored direction vectors flip Y below.
        let birth_position = position;
        let birth_size = if self.size_exponent == 1. {
            // Preserve exact legacy sampling, including sorted uniform endpoints.
            rng.range(self.size)
        } else {
            biased_size(self.size, self.size_exponent, rng.unit())
        } * self.size_multiplier
            * 0.5;
        let mut size = birth_size;
        for change in &self.size_changes {
            // Pinned Almamu assignment law; original-WE composition unverified.
            // Every operator reads the same immutable birth size, in authored order.
            size = birth_size * size_change(change, age / lifetime);
        }
        let mut color = [0.0; 4];
        let mut initial_velocity = [0.; 3];
        let mut current_velocity = [0.; 3];
        let mut oscillation = [[0f32; 3]; 3];
        let tint = rng.unit();
        for axis in 0..3 {
            let direction = if axis == 1 { -1.0 } else { 1.0 };
            let velocity = rng.range([self.velocity_min[axis], self.velocity_max[axis]]);
            initial_velocity[axis] = f64::from(velocity) * f64::from(direction);
            if self.linear_drag == 0. {
                // Keep exact legacy arithmetic and RNG order for zero drag.
                let velocity = velocity * self.speed * direction;
                position[axis] +=
                    velocity * age + 0.5 * self.gravity[axis] * self.speed * direction * age * age;
            } else {
                position[axis] += (f64::from(direction)
                    * motion_offset(
                        velocity,
                        self.gravity[axis],
                        self.speed,
                        self.linear_drag,
                        age,
                    )) as f32;
            }
            if need_motion {
                let t = f64::from(age);
                let drag = f64::from(self.linear_drag);
                let gravity = f64::from(self.gravity[axis]) * f64::from(direction);
                let first = if drag == 0. {
                    t
                } else {
                    -(-drag * t).exp_m1() / drag
                };
                current_velocity[axis] = f64::from(self.speed)
                    * (initial_velocity[axis] * (-drag * t).exp() + gravity * first);
            }
            color[axis] = self.birth_color(axis, tint);
            let frequency = rng.range(self.frequency);
            let amplitude = rng.range(self.amplitude);
            let phase = rng.range([self.phase[0], self.phase[1] + TAU]);
            if need_motion {
                oscillation[0][axis] = frequency;
                oscillation[1][axis] = amplitude * self.mask[axis] * self.speed;
                oscillation[2][axis] = phase;
                current_velocity[axis] -= f64::from(amplitude)
                    * f64::from(self.mask[axis])
                    * f64::from(self.speed)
                    * f64::from(frequency)
                    * f64::from((frequency * age + phase).sin());
            }
            // Exact integral of the upstream derivative-of-cosine operator.
            position[axis] += amplitude
                * self.mask[axis]
                * self.speed
                * ((frequency * age + phase).cos() - phase.cos());
        }
        if let Some(change) = self.color_change {
            let life = age / lifetime;
            let envelope = if life <= change.start_time {
                change.start_value
            } else if life >= change.end_time {
                change.end_value
            } else {
                let fraction = (life - change.start_time) / (change.end_time - change.start_time);
                std::array::from_fn(|axis| {
                    change.start_value[axis]
                        + (change.end_value[axis] - change.start_value[axis]) * fraction
                })
            };
            for (channel, multiplier) in color[..3].iter_mut().zip(envelope) {
                *channel *= multiplier;
            }
        }
        let rotation = self.rotation(age, &mut rng);
        color[3] = alpha(age / lifetime, self.fade_in, self.fade_out)
            * self
                .alpha
                .map_or(1., |distribution| biased_alpha(distribution, rng.unit()))
            * self.alpha_multiplier;
        // Assignment envelopes read immutable initialized alpha, never last frame's output.
        let initialized_alpha = color[3];
        let changed_alpha = self.alpha_change.map(|change| {
            let life = age / lifetime;
            let factor = if life <= change.time[0] {
                change.value[0]
            } else if life >= change.time[1] {
                change.value[1]
            } else {
                change.value[0]
                    + (change.value[1] - change.value[0]) * (life - change.time[0])
                        / (change.time[1] - change.time[0])
            };
            initialized_alpha * factor
        });
        if self.alpha_composition == ParticleAlphaComposition::ChangeThenOscillation {
            color[3] = changed_alpha.expect("validated alpha-change composition");
        }
        if let Some(envelope) = self.alpha_oscillation {
            // These are appended AFTER every existing initialized-alpha/rotation
            // draw. Stateless replay reconstructs the same two per-birth values;
            // no unused scale draw or frame-dependent RNG consumption is added.
            let frequency = rng.range(envelope.frequency);
            let phase = rng.range(envelope.phase);
            let theta = std::f64::consts::TAU * f64::from(frequency) * f64::from(age)
                / f64::from(lifetime)
                + f64::from(phase);
            let wave = (theta.cos() + 1.) * 0.5;
            let multiplier = f64::from(envelope.scale[0])
                + (f64::from(envelope.scale[1]) - f64::from(envelope.scale[0])) * wave;
            if matches!(
                self.alpha_composition,
                ParticleAlphaComposition::FadeThenOscillation
                    | ParticleAlphaComposition::ChangeThenOscillation
            ) {
                color[3] *= multiplier as f32;
            }
        }
        if self.alpha_composition == ParticleAlphaComposition::OscillationThenChange {
            color[3] = changed_alpha.expect("validated alpha-change composition");
        }
        if let Some(field) = &self.turbulent_velocity {
            // Append both meaningful draws AFTER all established initialization.
            let speed = rng.range(field.settings.speed);
            let phase = rng.range(field.settings.phase);
            let velocity = field.velocity(birth_position, born, phase, speed, self.perspective);
            for axis in 0..3 {
                initial_velocity[axis] += f64::from(velocity[axis]);
                if need_motion {
                    current_velocity[axis] += f64::from(self.speed)
                        * f64::from(velocity[axis])
                        * (-f64::from(self.linear_drag) * f64::from(age)).exp();
                }
                position[axis] +=
                    motion_offset(velocity[axis], 0., self.speed, self.linear_drag, age) as f32;
            }
        }
        if let Some(velocity) = emitter_velocity {
            for axis in 0..3 {
                initial_velocity[axis] += f64::from(velocity[axis]);
                if need_motion {
                    current_velocity[axis] += f64::from(self.speed)
                        * f64::from(velocity[axis])
                        * (-f64::from(self.linear_drag) * f64::from(age)).exp();
                }
                position[axis] +=
                    motion_offset(velocity[axis], 0., self.speed, self.linear_drag, age) as f32;
            }
        }
        if let Some(envelope) = self.size_oscillation {
            // New draws follow ALL prior initialization, including alpha and
            // turbulence. Size never feeds a previous frame's oscillated value.
            let frequency = rng.range(envelope.frequency);
            let phase = rng.range(envelope.phase);
            let theta = std::f64::consts::TAU * f64::from(frequency) * f64::from(age)
                / f64::from(lifetime)
                + f64::from(phase);
            let wave = (theta.cos() + 1.) * 0.5;
            let multiplier = f64::from(envelope.scale[0])
                + (f64::from(envelope.scale[1]) - f64::from(envelope.scale[0])) * wave;
            size = birth_size * multiplier as f32;
        }
        if let Some(initial) = initial {
            *initial = SampleMotion {
                initial: continuous::Initial {
                    position: birth_position.map(f64::from),
                    velocity: initial_velocity,
                },
                velocity: current_velocity,
                oscillation,
                lifetime,
            };
        }
        Some(Instance {
            birth_model: [[0.; 4]; 4],
            position_size: [position[0], position[1], position[2], size],
            color,
            rotation,
            uv_origin_x: [0., 0., 1., 0.],
            uv_y: [0., 1., 0., 0.],
            velocity: [0.; 4],
            uv_next: [0.; 4],
            uv_next_basis: [0.; 4],
        })
    }

    fn atlas_frame(
        &self,
        atlas: &atlas::Playback,
        birth: u64,
        age: Duration,
    ) -> atlas::FrameSample {
        if self.random_frame {
            // Own RNG domain: the frame is fixed for the particle's whole life.
            return atlas
                .frame_random(random_for_birth(self.seed ^ RANDOM_FRAME_DOMAIN, birth).unit());
        }
        // The first draw from the birth stream is also the lifetime used by
        // particle_state_motion for lifetime-based operators.
        let lifetime = self
            .lifetime_law()
            .draw(&mut random_for_birth(self.seed, birth));
        atlas.frame_sequence(age, lifetime, self.sequence_multiplier, self.frame_blend)
    }

    /// Separate RNG domain: systems without emitter speed keep every stream.
    fn emitter_velocity(&self, birth: u64, offset: [f32; 3]) -> Option<[f32; 3]> {
        if self.emitter_speed == [0.; 2] {
            return None;
        }
        let speed =
            random_for_birth(self.seed ^ EMITTER_SPEED_DOMAIN, birth).range(self.emitter_speed);
        let largest = offset.iter().fold(0f32, |m, v| m.max(v.abs()));
        let direction = if largest == 0. {
            [0., 1., 0.]
        } else {
            let scaled = offset.map(|v| v / largest);
            let length = scaled.iter().map(|v| v * v).sum::<f32>().sqrt();
            scaled.map(|v| v / length)
        };
        Some(direction.map(|v| v * speed))
    }

    fn set_model(&mut self, model: [[f32; 4]; 4]) -> Result<(), RenderError> {
        if let Some(state) = &mut self.worldspace {
            state.set_model(model)?;
        }
        if let Some(field) = &mut self.turbulence {
            field.set_model(model);
        }
        Ok(())
    }

    fn set_pointer_position(&mut self, position: Option<[f32; 2]>, size: [u32; 2]) {
        if let Some(field) = &mut self.turbulence {
            field.set_pointer_position(position, size);
        }
    }

    fn reset_temporal(&mut self) {
        if let Some(state) = &mut self.worldspace {
            state.reset();
        }
        self.continuous_time = None;
        if self.pool.is_some() {
            self.pool = Some(EmissionPool::default());
        }
        self.pending_deaths.clear();
        self.pending_births.clear();
        self.event_clock = None;
        self.burst_finished = false;
        if let Some(field) = &mut self.turbulence {
            field.reset();
        }
    }

    fn sample_state(
        &mut self,
        birth: u64,
        born: Duration,
        age: Duration,
        alive: bool,
        work: &mut usize,
    ) -> Result<Option<Instance>, RenderError> {
        let continuous = self.has_continuous_motion();
        let trail = self.trail.is_some();
        if !continuous && !trail && self.worldspace.is_none() {
            return Ok(self.particle_state(
                birth,
                self.noise_birth_time(born)
                    .map_err(NoiseBirthClockOverflow::into_render)?,
                age.as_secs_f32(),
                alive,
            ));
        }
        let Some(mut sample) = self
            .prepare_motion(birth, born, age, alive)
            .map_err(NoiseBirthClockOverflow::into_render)?
        else {
            return Ok(None);
        };
        let basis = self.admit_basis(birth, born, &mut sample)?;
        let request = if continuous {
            Some(self.continuous_request(birth, born, age, &sample.motion, basis))
        } else {
            if let Some(basis) = basis {
                self.transform_analytic_sample(&mut sample, basis, age);
            }
            None
        };
        let motion = if let Some(request) = &request {
            let field = self
                .turbulence
                .as_mut()
                .expect("active continuous motion requires a field");
            let motion = field.sample(
                request.query,
                request.initial,
                request.dynamics,
                self.max_count,
                work,
            )?;
            Some((request, motion))
        } else {
            None
        };
        Self::finish_state(
            &mut sample.instance,
            sample.motion.velocity,
            basis.is_some(),
            trail,
            motion,
        )?;
        Ok(Some(sample.instance))
    }

    fn noise_birth_time(&self, born: Duration) -> Result<Duration, NoiseBirthClockOverflow> {
        if self.turbulent_velocity.is_some() {
            self.source_origin
                .checked_add(born)
                .ok_or(NoiseBirthClockOverflow)
        } else {
            Ok(born)
        }
    }

    fn prepare_motion(
        &self,
        birth: u64,
        born: Duration,
        age: Duration,
        alive: bool,
    ) -> Result<Option<LocalSample>, NoiseBirthClockOverflow> {
        let noise_born = self.noise_birth_time(born)?;
        let mut motion = SampleMotion {
            initial: continuous::Initial {
                position: [0.; 3],
                velocity: [0.; 3],
            },
            velocity: [0.; 3],
            oscillation: [[0.; 3]; 3],
            lifetime: 0.,
        };
        let Some(instance) = self.particle_state_motion(
            birth,
            noise_born,
            age.as_secs_f32(),
            alive,
            Some(&mut motion),
        ) else {
            return Ok(None);
        };
        Ok(Some(LocalSample { instance, motion }))
    }

    fn admit_basis(
        &mut self,
        birth: u64,
        born: Duration,
        sample: &mut LocalSample,
    ) -> Result<Option<worldspace::Matrix>, RenderError> {
        if let Some(state) = &mut self.worldspace {
            let basis = state.basis(birth, born, sample.motion.lifetime, self.max_count)?;
            sample.instance.birth_model = worldspace::IDENTITY;
            Ok(Some(basis))
        } else {
            Ok(None)
        }
    }

    fn transform_analytic_sample(
        &self,
        sample: &mut LocalSample,
        basis: [[f32; 4]; 4],
        age: Duration,
    ) {
        let LocalSample {
            instance, motion, ..
        } = sample;
        // Move the analytic gravity contribution from emitter axes to
        // scene axes. The remaining motion follows the frozen basis.
        let force_offset: [f64; 3] = std::array::from_fn(|axis| {
            motion_offset(
                0.,
                self.gravity[axis],
                self.speed,
                self.linear_drag,
                age.as_secs_f32(),
            ) * if axis == 1 { -1. } else { 1. }
        });
        let without_force = std::array::from_fn(|axis| {
            f64::from(instance.position_size[axis]) - force_offset[axis]
        });
        let position = worldspace::point(basis, without_force);
        let position: [f32; 3] =
            std::array::from_fn(|axis| (position[axis] + force_offset[axis]) as f32);
        instance.position_size[..3].copy_from_slice(&position);
        if self.trail.is_some() {
            let t = age.as_secs_f64();
            let drag = f64::from(self.linear_drag);
            let first = if drag == 0. {
                t
            } else {
                -(-drag * t).exp_m1() / drag
            };
            let force_velocity: [f64; 3] = std::array::from_fn(|axis| {
                f64::from(self.speed)
                    * f64::from(self.gravity[axis])
                    * if axis == 1 { -first } else { first }
            });
            let without_force =
                std::array::from_fn(|axis| motion.velocity[axis] - force_velocity[axis]);
            let velocity = worldspace::vector(basis, without_force);
            motion.velocity = std::array::from_fn(|axis| velocity[axis] + force_velocity[axis]);
        }
    }

    fn continuous_request(
        &self,
        birth: u64,
        born: Duration,
        age: Duration,
        motion: &SampleMotion,
        birth_basis: Option<worldspace::Matrix>,
    ) -> continuous::Request {
        let gravity = std::array::from_fn(|axis| {
            f64::from(self.gravity[axis]) * if axis == 1 { -1. } else { 1. }
        });
        // oscillateposition rides on the integrated base path: the field
        // is sampled at the visible point base + offset (decision `particles/turbulence-with-oscillateposition`).
        let oscillation = (self.amplitude != [0.; 2]).then(|| continuous::Oscillation {
            frequency: motion.oscillation[0].map(f64::from),
            amplitude: motion.oscillation[1].map(f64::from),
            phase: motion.oscillation[2].map(f64::from),
            basis: None,
        });
        let mut request = continuous::Request {
            query: continuous::Query {
                birth,
                born,
                source_origin: self.source_origin,
                age,
            },
            initial: motion.initial,
            dynamics: continuous::Dynamics {
                gravity,
                drag: self.linear_drag,
                speed: self.speed,
                oscillation,
            },
        };
        if let Some(basis) = birth_basis {
            request.apply_basis(basis);
        }
        request
    }

    fn finish_state(
        instance: &mut Instance,
        mut velocity: [f64; 3],
        worldspace: bool,
        trail: bool,
        motion: Option<(&continuous::Request, continuous::Initial)>,
    ) -> Result<(), RenderError> {
        if let Some((request, motion)) = motion {
            velocity = motion
                .velocity
                .map(|v| v * f64::from(request.dynamics.speed));
            let mut motion_position = motion.position;
            if let Some(oscillation) = &request.dynamics.oscillation {
                let age = request.query.age.as_secs_f64();
                let offset = oscillation.offset(age);
                let rate = oscillation.velocity(age);
                for axis in 0..3 {
                    motion_position[axis] += offset[axis];
                    velocity[axis] += rate[axis];
                }
            }
            instance.position_size[..3].copy_from_slice(&motion_position.map(|value| value as f32));
        }
        if worldspace && instance.position_size[..3].iter().any(|v| !v.is_finite()) {
            return Err(RenderError::Input(
                "worldspace particle position exceeds finite storage".into(),
            ));
        }
        if trail {
            if velocity
                .into_iter()
                .any(|v| !v.is_finite() || v.abs() > f64::from(f32::MAX))
            {
                return Err(RenderError::Input(
                    "particle trail velocity exceeds finite storage".into(),
                ));
            }
            instance.velocity = [
                velocity[0] as f32,
                velocity[1] as f32,
                velocity[2] as f32,
                0.,
            ];
        }
        Ok(())
    }

    fn rotation(&self, age: f32, rng: &mut Random) -> [f32; 4] {
        // Preserve existing streams when no rotation initializer consumes randomness.
        let mut rotation = [0.; 4];
        if self.rotation_min != [0.; 3] || self.rotation_max != [0.; 3] {
            for (axis, value) in rotation[..3].iter_mut().enumerate() {
                *value = rng.range([self.rotation_min[axis], self.rotation_max[axis]]) * self.speed;
            }
        }
        if let Some(motion) = self.angular_motion {
            for (axis, value) in rotation[..3].iter_mut().enumerate() {
                let velocity = rng.range([motion.velocity_min[axis], motion.velocity_max[axis]]);
                // Integrate constant acceleration without frame-step or seek history.
                // Speed scales angular dynamics once, as it does linear dynamics.
                let age = f64::from(age);
                let offset = if motion.drag == 0. {
                    // Preserve P01's exact zero-drag expression and speed policy.
                    f64::from(self.speed)
                        * age
                        * (f64::from(velocity) + 0.5 * f64::from(motion.acceleration[axis]) * age)
                } else {
                    motion_offset(
                        velocity,
                        motion.acceleration[axis],
                        self.speed,
                        motion.drag,
                        age as f32,
                    )
                };
                let angle = f64::from(*value) + offset;
                let pi = std::f64::consts::PI;
                *value = ((angle + pi).rem_euclid(std::f64::consts::TAU) - pi) as f32;
            }
        }
        rotation
    }
}

// Root's declared continuous compatibility law, not Almamu's frame-step Euler:
// Authored v'=a-d*v, q'=speed*v: speed scales the displacement once.
fn motion_offset(velocity: f32, force: f32, speed: f32, drag: f32, age: f32) -> f64 {
    if age == 0. || speed == 0. || (velocity == 0. && force == 0.) {
        return 0.;
    }
    let t = f64::from(age);
    let d = f64::from(drag);
    let z = d * t;
    let first = if z == 0. { t } else { t * -(-z).exp_m1() / z };
    let second = if z.abs() < 0.001 {
        // Second integral, expanded to avoid subtracting nearly equal t/F1.
        t * t
            * (0.5
                + z * (-1. / 6. + z * (1. / 24. + z * (-1. / 120. + z * (1. / 720. - z / 5040.)))))
    } else {
        (t - first) / d
    };
    f64::from(speed) * (f64::from(velocity) * first + f64::from(force) * second)
}

// Repeated at this direct-DTO boundary; the content parser uses the same
// conservative envelope without evaluating exp or allocating per particle.
fn drag_fits_f32(
    drag: f32,
    speed: f32,
    lifetime: f32,
    min: [f32; 3],
    max: [f32; 3],
    force_bound: [f64; 3],
    check_unscaled_velocity: bool,
) -> bool {
    if drag == 0. || (speed == 0. && !check_unscaled_velocity) {
        return true;
    }
    let t = f64::from(lifetime);
    let growth = (-f64::from(drag) * t).max(0.);
    let speed = f64::from(speed.abs());
    // Bound both the scaled output velocity and the unscaled continuous track velocity.
    let velocity_scale = if check_unscaled_velocity {
        speed.max(1.)
    } else {
        speed
    };
    (0..3).all(|axis| {
        let velocity = f64::from(min[axis].abs().max(max[axis].abs()));
        let force = force_bound[axis];
        [
            velocity_scale * (velocity + force * t),
            speed * t * (velocity + 0.5 * force * t),
        ]
        .into_iter()
        .all(|bound| bound == 0. || bound.ln() + growth <= f64::from(f32::MAX).ln())
    })
}

fn box_position(min: [f32; 3], max: [f32; 3], samples: [[f32; 2]; 3]) -> [f32; 3] {
    std::array::from_fn(|axis| {
        let low = min[axis].min(max[axis]);
        let magnitude = low + samples[axis][0] * (min[axis].max(max[axis]) - low);
        let signed = magnitude * if samples[axis][1] < 0.5 { -1. } else { 1. };
        signed * if axis == 1 { -1. } else { 1. }
    })
}

fn biased_alpha(alpha: ParticleAlpha, sample: f32) -> f32 {
    alpha.min + (alpha.max - alpha.min) * sample.powf(alpha.exponent)
}

fn biased_size(endpoints: [f32; 2], exponent: f32, sample: f32) -> f32 {
    endpoints[0] + sample.powf(exponent) * (endpoints[1] - endpoints[0])
}

fn size_change(change: &ParticleSizeChange, life: f32) -> f32 {
    if life <= change.start_time {
        change.start_value
    } else if life >= change.end_time {
        change.end_value
    } else {
        let fraction = (life - change.start_time) / (change.end_time - change.start_time);
        change.start_value + fraction * (change.end_value - change.start_value)
    }
}

fn alpha(life: f32, fade_in: f32, fade_out: f32) -> f32 {
    if fade_in > 0.0 && life <= fade_in {
        life / fade_in
    } else if fade_out < 1.0 && life > fade_out {
        (1.0 - life) / (1.0 - fade_out)
    } else {
        1.0
    }
}

struct Random(u64);
impl Random {
    fn unit(&mut self) -> f32 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut bits = self.0;
        bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        bits ^= bits >> 31;
        (bits >> 40) as f32 / 16_777_216.0
    }

    fn range(&mut self, endpoints: [f32; 2]) -> f32 {
        let t = self.unit();
        let low = endpoints[0].min(endpoints[1]);
        low + t * (endpoints[0].max(endpoints[1]) - low)
    }
}

#[derive(Debug)]
enum DrawSource {
    Static(ImageTarget),
    Atlas(usize),
}

#[derive(Debug)]
struct ParticleDraw {
    parallax: crate::ParallaxLayer,
    /// Uploaded static normal map; an atlas normal lives in the atlas arena.
    normal: Option<ImageTarget>,
    /// Drawn by the refraction pipeline over a snapshot of the scene before it.
    refractive: bool,
    blend: ParticleBlend,
    state: EventState,
    instances: wgpu::Buffer,
    binds: Vec<wgpu::BindGroup>,
    source: DrawSource,
    uniform: wgpu::Buffer,
}

#[derive(Debug)]
struct EventState {
    simulation: Simulation,
    base_model: [[f32; 4]; 4],
    params: Uniform,
    atlas: Option<usize>,
}

/// Output-only pose, separate from model, frozen births and simulation clocks.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RasterPose {
    camera: Option<crate::CameraOffset>,
    ndc: [f32; 2],
}
impl RasterPose {
    pub(crate) const STILL: Self = Self {
        camera: None,
        ndc: [0.; 2],
    };

    pub(crate) fn new(
        camera: crate::CameraOffset,
        size: [u32; 2],
        pixels: [f64; 2],
    ) -> Result<Self, RenderError> {
        if size.contains(&0) || pixels.iter().any(|v| !v.is_finite() || v.abs() > 64.) {
            return Err(RenderError::Input(
                "particle raster shake outside finite 64 scene pixels".into(),
            ));
        }
        Ok(Self {
            camera: Some(camera),
            ndc: std::array::from_fn(|axis| (2. * pixels[axis] / f64::from(size[axis])) as f32),
        })
    }
}

/// Where and how one range of systems is drawn.
#[derive(Clone, Copy)]
struct RangeTarget<'a> {
    view: &'a wgpu::TextureView,
    pose: RasterPose,
    placed: crate::placement::Transform,
}

struct RangeTiming<'a> {
    timing: &'a mut Timing,
    draw_label: String,
    range: (usize, usize),
}

/// Scene time whose steps fit into [`MAX_STEP_WORK`] with every particle alive,
/// at least one step.
fn longest_step(systems: &[ParticleDraw]) -> Duration {
    let work: f64 = systems
        .iter()
        .map(|draw| &draw.state.simulation)
        .filter_map(|simulation| {
            let step = simulation.turbulence.as_ref()?.full_step_work();
            Some(f64::from(simulation.max_count) * step as f64 * simulation.playback_rate)
        })
        .sum();
    // The end of a frame falls between two steps and takes one of its own.
    let steps = (MAX_STEP_WORK as f64 / work.max(1.) - 1.).clamp(1., 1e6);
    Duration::from_secs_f64(steps / continuous::STEPS_PER_SECOND as f64)
}

impl ParticleDraw {
    /// Uploads one snapshot, copies its atlas pages into the prepared frame
    /// (one exact-size allocation, none without an atlas) and returns every
    /// buffer to the simulation for the next frame.
    fn commit(&mut self, gpu: &Gpu, snapshot: Snapshot) -> PreparedSystem {
        if !snapshot.instances.is_empty() {
            gpu.queue.write_buffer(
                &self.instances,
                0,
                bytemuck::cast_slice(&snapshot.instances),
            );
        }
        let prepared = PreparedSystem {
            count: snapshot.instances.len() as u32,
            pages: snapshot.pages.clone(),
        };
        self.state.simulation.recycle(snapshot);
        prepared
    }
}

#[derive(Debug)]
pub(crate) struct ParticleRenderer {
    systems: Vec<ParticleDraw>,
    atlases: Vec<atlas::Draw>,
    pipeline: BuiltPipeline,
    translucent_pipeline: Option<BuiltPipeline>,
    refraction_pipeline: Option<BuiltPipeline>,
    additive_refraction_pipeline: Option<BuiltPipeline>,
    refraction_snapshot: Option<ImageTarget>,
    scene_size: [u32; 2],
    has_parallax: bool,
    event_runtime: Option<event_death::Runtime>,
    frame_interval: Option<Duration>,
    clock: scene_clock::SceneClock,
    /// Longest step of a live frame that keeps within [`MAX_STEP_WORK`].
    longest_step: Duration,
    pool_mode: FrameBudget,
    /// Allocation of the per-frame `&mut EventState` list handed to the event
    /// runtime; empty between frames (see [`recycle_borrows`]).
    state_spare: Vec<&'static mut EventState>,
    /// Allocation of the generic path's per-frame snapshot list; empty between frames.
    frame_spare: Vec<Snapshot>,
}

/// Empties `items` and returns its allocation retyped for borrows of another
/// lifetime. Collecting a mapped `vec::IntoIter` into an element type of the
/// same size and alignment reuses the source allocation in place.
fn recycle_borrows<'b, T>(mut items: Vec<&mut T>) -> Vec<&'b mut T> {
    items.clear();
    items
        .into_iter()
        .map(|_| unreachable!("cleared above"))
        .collect()
}

#[derive(Debug)]
struct PreparedSystem {
    count: u32,
    pages: Vec<usize>,
}

#[derive(Debug)]
pub(crate) struct PreparedParticles {
    systems: Vec<PreparedSystem>,
    system_count: usize,
}

impl PreparedParticles {
    pub(crate) fn system_count(&self) -> usize {
        self.system_count
    }
}

pub(crate) fn requires_snapshot(scene: &Scene) -> Result<bool, RenderError> {
    Ok(event_death::Plan::new(&scene.particles)?
        .templates
        .iter()
        .any(|system| system.refraction.is_some()))
}

impl ParticleRenderer {
    pub(crate) fn source_upload_count(&self) -> Option<u64> {
        let count = self
            .atlases
            .iter()
            .try_fold(0u64, |n, atlas| n.checked_add(atlas.source_upload_count()?))?;
        self.systems.iter().try_fold(count, |n, system| {
            let source = match &system.source {
                DrawSource::Static(sprite) => n.checked_add(sprite.source_uploads.snapshot()?)?,
                DrawSource::Atlas(_) => n,
            };
            source.checked_add(
                system
                    .normal
                    .as_ref()
                    .map_or(Some(0), |normal| normal.source_uploads.snapshot())?,
            )
        })
    }

    pub(crate) fn new(
        gpu: &Gpu,
        builds: &Builds<'_, '_>,
        scene: &Scene,
        format: wgpu::TextureFormat,
    ) -> Result<Self, RenderError> {
        reservation(scene)?;
        crate::authored::checked(gpu, || Self::new_inner(gpu, builds, scene, format))
    }

    fn new_inner(
        gpu: &Gpu,
        builds: &Builds<'_, '_>,
        scene: &Scene,
        format: wgpu::TextureFormat,
    ) -> Result<Self, RenderError> {
        if scene.width == 0 || scene.height == 0 || scene.particles.len() > MAX_SYSTEMS {
            return Err(RenderError::Input(
                "invalid particle scene dimensions or system count".into(),
            ));
        }
        // Validate the complete particle set before creating particle GPU resources.
        let plan = event_death::Plan::new(&scene.particles)?;
        let has_refraction = plan
            .templates
            .iter()
            .any(|system| system.refraction.is_some());
        let has_prefix=has_refraction || scene.images.iter().any(|image| matches!(&image.source,wlr_content::ImageSource::AuthoredBase(pass) if pass.textures.values().any(|t| matches!(t,wlr_content::PassTexture::SceneSnapshot(_)))));
        if has_refraction && format != wgpu::TextureFormat::Rgba8Unorm {
            return Err(RenderError::Input(
                "particle refraction requires logical RGBA8 prefix target".into(),
            ));
        }
        let refraction_snapshot = if has_refraction {
            Some(ImageTarget::new_scene(
                gpu,
                scene.width,
                scene.height,
                wgpu::TextureFormat::Rgba8Unorm,
            )?)
        } else {
            None
        };
        let prepared = plan
            .templates
            .iter()
            .enumerate()
            .map(|(index, system)| {
                let root = plan.roots.iter().position(|root| root.start == index);
                Ok((
                    Simulation::new_for_slot(
                        system,
                        SEED.wrapping_add(root.unwrap_or(index) as u64),
                        root.is_none(),
                    )?,
                    make_uniform_with_atlases(
                        system,
                        [scene.width, scene.height],
                        &scene.particle_atlases,
                    )?,
                ))
            })
            .collect::<Result<Vec<_>, RenderError>>()?;
        let layout = gpu
            .device
            .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("particle-bindings"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                    crate::texture_entry(1),
                    wgpu::BindGroupLayoutEntry {
                        binding: 2,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
            });
        let refraction_layout = has_refraction.then(|| {
            gpu.device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("particle-refraction-bindings"),
                    entries: &[
                        wgpu::BindGroupLayoutEntry {
                            binding: 0,
                            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Uniform,
                                has_dynamic_offset: false,
                                min_binding_size: None,
                            },
                            count: None,
                        },
                        crate::texture_entry(1),
                        wgpu::BindGroupLayoutEntry {
                            binding: 2,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                            count: None,
                        },
                        crate::texture_entry(3),
                        wgpu::BindGroupLayoutEntry {
                            binding: 4,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                            count: None,
                        },
                        crate::texture_entry(5),
                        wgpu::BindGroupLayoutEntry {
                            binding: 6,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                            count: None,
                        },
                    ],
                })
        });
        let shader =
            gpu.create_shader_module("native-particle-sprites", include_str!("particles.wgsl"));
        let pipeline_layout = gpu
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("particle-layout"),
                bind_group_layouts: &[Some(&layout)],
                immediate_size: 0,
            });
        let refraction_pipeline_layout = refraction_layout.as_ref().map(|layout| {
            gpu.device
                .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("particle-refraction-layout"),
                    bind_group_layouts: &[Some(layout)],
                    immediate_size: 0,
                })
        });
        let request_pipeline = |blend, label, layout: &wgpu::PipelineLayout, fragment| {
            let (shader, layout) = (shader.clone(), layout.clone());
            builds.request(crate::authored::STAGE, move |gpu| {
                gpu.create_pipeline(&Pipeline {
                    label,
                    layout: &layout,
                    vertex: EntryPoint {
                        module: &shader,
                        entry: "vertex",
                    },
                    buffers: &[Some(wgpu::VertexBufferLayout {
                        array_stride: std::mem::size_of::<Instance>() as u64,
                        step_mode: wgpu::VertexStepMode::Instance,
                        attributes: &wgpu::vertex_attr_array![0 => Float32x4, 1 => Float32x4, 2 => Float32x4, 3 => Float32x4, 4 => Float32x4, 5 => Float32x4, 6 => Float32x4, 7 => Float32x4, 8 => Float32x4, 9 => Float32x4, 10 => Float32x4, 11 => Float32x4],
                    })],
                    fragment: EntryPoint {
                        module: &shader,
                        entry: fragment,
                    },
                    target: wgpu::ColorTargetState {
                        format,
                        blend: Some(blend),
                        write_mask: if has_prefix {
                            crate::prefix_color_writes()
                        } else {
                            wgpu::ColorWrites::ALL
                        },
                    },
                })
            })
        };
        let sampler = gpu.device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("particle-linear-clamp"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let pipeline = request_pipeline(
            crate::additive_blend(),
            "additive-perspective-sprites",
            &pipeline_layout,
            "fragment",
        );
        let translucent_pipeline = plan
            .templates
            .iter()
            .any(|system| system.blend == ParticleBlend::Translucent)
            .then(|| {
                request_pipeline(
                    wgpu::BlendState::ALPHA_BLENDING,
                    "translucent-straight-sprites",
                    &pipeline_layout,
                    "fragment",
                )
            });
        let refraction_pipeline = refraction_pipeline_layout.as_ref().map(|layout| {
            request_pipeline(
                wgpu::BlendState::ALPHA_BLENDING,
                "refractive-straight-sprites",
                layout,
                "fragment_refract",
            )
        });
        // Additive refraction (decision `particles/refraction-wider-support`): the same fragment, added.
        let additive_refraction_pipeline = refraction_pipeline_layout
            .as_ref()
            .filter(|_| {
                plan.templates.iter().any(|system| {
                    system.refraction.is_some() && system.blend == ParticleBlend::Additive
                })
            })
            .map(|layout| {
                request_pipeline(
                    crate::additive_blend(),
                    "refractive-additive-sprites",
                    layout,
                    "fragment_refract",
                )
            });
        let snapshot_sampler = has_refraction
            .then(|| {
                crate::authored::new_sampler(
                    gpu,
                    wlr_content::TextureSampling {
                        address: wlr_content::TextureAddress::ClampToEdge,
                        mag: wlr_content::TextureFilter::Linear,
                        min: wlr_content::TextureFilter::Linear,
                        mip: wlr_content::TextureFilter::Linear,
                    },
                )
            })
            .transpose()?;
        let atlases = scene
            .particle_atlases
            .iter()
            .map(|source| atlas::Draw::new(gpu, source))
            .collect::<Result<Vec<_>, _>>()?;
        let mut systems = Vec::with_capacity(plan.templates.len());
        for (system, (simulation, params)) in plan.templates.iter().zip(prepared) {
            let uniform = buffer_init(
                &gpu.device,
                &wgpu::util::BufferInitDescriptor {
                    label: Some("particle-camera-model"),
                    contents: bytemuck::bytes_of(&params),
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                },
            )?;
            let source = match &system.texture {
                wlr_content::ParticleTexture::Static(image) => {
                    DrawSource::Static(ImageTarget::upload(gpu, image)?)
                }
                wlr_content::ParticleTexture::SharedStatic(texture) => {
                    DrawSource::Static(ImageTarget::upload(gpu, texture.image())?)
                }
                wlr_content::ParticleTexture::Atlas(id) => DrawSource::Atlas(id.index()),
            };
            let normal_texture = match system.refraction.as_ref().map(|profile| &profile.normal) {
                Some(wlr_content::ParticleNormal::Texture(map)) => Some(&map.texture),
                Some(wlr_content::ParticleNormal::Atlas(_)) | None => None,
            };
            let normal = normal_texture
                .map(|texture| crate::authored::upload_material(gpu, texture))
                .transpose()?;
            let normal_sampler = normal_texture
                .map(|texture| crate::authored::new_sampler(gpu, texture.info.sampling))
                .transpose()?;
            let pairs: Vec<(&wgpu::TextureView, &wgpu::Sampler)> = match &source {
                DrawSource::Static(sprite) => vec![(&sprite.view, &sampler)],
                DrawSource::Atlas(index) => atlases[*index]
                    .pages
                    .iter()
                    .map(|page| (&page.target.view, &page.sampler))
                    .collect(),
            };
            // Normal page sampled with each sprite page (decision `particles/refraction-atlas-no-normal`): one
            // static map for every page, or the same page of the normal atlas.
            let normal_pages: Option<Vec<(&wgpu::TextureView, &wgpu::Sampler)>> =
                match system.refraction.as_ref().map(|profile| &profile.normal) {
                    None => None,
                    Some(wlr_content::ParticleNormal::Texture(_)) => {
                        let view = &normal.as_ref().expect("uploaded static normal").view;
                        let sampler = normal_sampler.as_ref().expect("prepared normal sampler");
                        Some(vec![(view, sampler); pairs.len()])
                    }
                    Some(wlr_content::ParticleNormal::Atlas(id)) => Some(
                        atlases[id.index()]
                            .pages
                            .iter()
                            .map(|page| (&page.target.view, &page.sampler))
                            .collect(),
                    ),
                };
            let binds = pairs
                .into_iter()
                .enumerate()
                .map(|(page, (view, sampler))| {
                    let mut entries = vec![
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: uniform.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::TextureView(view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: wgpu::BindingResource::Sampler(sampler),
                        },
                    ];
                    let layout = if let Some(normal_pages) = &normal_pages {
                        let (normal_view, normal_sampler) = normal_pages[page];
                        entries.extend([
                            wgpu::BindGroupEntry {
                                binding: 3,
                                resource: wgpu::BindingResource::TextureView(normal_view),
                            },
                            wgpu::BindGroupEntry {
                                binding: 4,
                                resource: wgpu::BindingResource::Sampler(normal_sampler),
                            },
                            wgpu::BindGroupEntry {
                                binding: 5,
                                resource: wgpu::BindingResource::TextureView(
                                    &refraction_snapshot
                                        .as_ref()
                                        .expect("prepared snapshot")
                                        .view,
                                ),
                            },
                            wgpu::BindGroupEntry {
                                binding: 6,
                                resource: wgpu::BindingResource::Sampler(
                                    snapshot_sampler
                                        .as_ref()
                                        .expect("prepared snapshot sampler"),
                                ),
                            },
                        ]);
                        refraction_layout
                            .as_ref()
                            .expect("prepared refraction layout")
                    } else {
                        &layout
                    };
                    gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("particle-sprite"),
                        layout,
                        entries: &entries,
                    })
                })
                .collect();
            let instances = gpu.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("particle-instance-pool"),
                size: drawn_slots(system) * std::mem::size_of::<Instance>() as u64,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            systems.push(ParticleDraw {
                parallax: parallax_layer(&system.placement, [scene.width, scene.height]),
                normal,
                refractive: system.refraction.is_some(),
                blend: system.blend,
                state: EventState {
                    simulation,
                    base_model: params.model,
                    params,
                    atlas: match &system.texture {
                        wlr_content::ParticleTexture::Static(_)
                        | wlr_content::ParticleTexture::SharedStatic(_) => None,
                        wlr_content::ParticleTexture::Atlas(id) => Some(id.index()),
                    },
                },
                instances,
                binds,
                source,
                uniform,
            });
        }
        let has_parallax = plan
            .templates
            .iter()
            .any(|system| system.placement.parallax_depth != [0.; 2]);
        let event_runtime = scene
            .particles
            .iter()
            .any(|system| !system.event_children.is_empty())
            .then(|| plan.finish());
        Ok(Self {
            longest_step: longest_step(&systems),
            systems,
            event_runtime,
            frame_interval: None,
            clock: scene_clock::SceneClock::default(),
            pool_mode: FrameBudget::default(),
            state_spare: Vec::new(),
            frame_spare: Vec::new(),
            atlases,
            pipeline,
            translucent_pipeline,
            refraction_pipeline,
            additive_refraction_pipeline,
            refraction_snapshot,
            scene_size: [scene.width, scene.height],
            has_parallax,
        })
    }

    pub(crate) fn set_pointer_position(&mut self, position: Option<[f32; 2]>) {
        for draw in &mut self.systems {
            draw.state
                .simulation
                .set_pointer_position(position, self.scene_size);
        }
    }

    /// Samples every audio-driven emitter's response for the next prepared
    /// frame; the rate stays constant over that frame's interval (decision `particles/sound-emitter-pulse-law`).
    pub(crate) fn set_audio_spectrum(&mut self, bands16: &[[f32; 16]; 2]) {
        for draw in &mut self.systems {
            if let Some(audio) = draw.state.simulation.audio {
                draw.state.simulation.audio_response = audio.response(bands16);
            }
            if let Some(field) = &mut draw.state.simulation.turbulence {
                field.set_audio_spectrum(bands16);
            }
        }
    }

    pub(crate) fn has_systems(&self) -> bool {
        !self.systems.is_empty()
    }

    pub(crate) fn uses_pool(&self) -> bool {
        self.systems
            .iter()
            .any(|system| system.state.simulation.pool.is_some())
    }

    pub(crate) fn set_frame_interval(&mut self, interval: Option<Duration>) {
        self.frame_interval = interval;
    }

    /// Keeps the particles of a live display from making up for its delays: one
    /// frame advances them by at most two planned intervals of scene time.
    pub(crate) fn set_planned_interval(&mut self, interval: Duration) {
        self.clock.set_limits(scene_clock::Limits {
            planned: interval.saturating_mul(2),
            work: self.longest_step,
        });
    }

    fn solve_cost(systems: &[ParticleDraw], started: Instant) -> Duration {
        let elapsed = started.elapsed();
        let mut pool_timing = PoolTiming::default();
        for system in systems {
            if let Some(timing) = system
                .state
                .simulation
                .turbulence
                .as_ref()
                .and_then(|field| field.pool_timing)
            {
                pool_timing.add(timing);
            }
        }
        pool_timing.solve_cost(elapsed)
    }

    pub(crate) fn prepare(
        &mut self,
        gpu: &Gpu,
        time: Duration,
    ) -> Result<PreparedParticles, RenderError> {
        let time = self.clock.advance(time);
        if let Some((kept, cause)) = self.clock.overload() {
            let cause = match cause {
                scene_clock::Cause::LateFrames => "this computer shows frames later than planned",
                scene_clock::Cause::WorkLimit => {
                    "the wallpaper has more particles than one frame may move"
                }
            };
            eprintln!(
                "particles run at {:.0} % of the scene's speed: {cause}",
                kept * 100.
            );
        }
        let budget = self.frame_interval;
        let pool_allowed = self.pool_mode.pool_allowed(budget);
        for draw in &mut self.systems {
            if let Some(field) = &mut draw.state.simulation.turbulence {
                field.pool_allowed = pool_allowed;
                field.pool_timing = budget.map(|_| PoolTiming::default());
            }
        }

        if let Some(runtime) = &mut self.event_runtime {
            let started = budget.map(|_| Instant::now());
            let mut states = recycle_borrows(std::mem::take(&mut self.state_spare));
            states.extend(self.systems.iter_mut().map(|draw| &mut draw.state));
            let frames = runtime.prepare(&mut states, &self.atlases, time);
            self.state_spare = recycle_borrows(states);
            let mut frames = frames?;
            if let Some(started) = started {
                self.pool_mode
                    .observe(Self::solve_cost(&self.systems, started), budget);
            }
            let mut prepared = Vec::with_capacity(frames.len());
            for (system, snapshot) in self.systems.iter_mut().zip(frames.drain(..)) {
                prepared.push(system.commit(gpu, snapshot));
            }
            runtime.recycle(frames);
            return Ok(PreparedParticles {
                systems: prepared,
                system_count: runtime.order.len(),
            });
        }
        if !self.systems.iter().any(|draw| {
            draw.state.simulation.has_continuous_motion()
                || draw.state.simulation.trail.is_some()
                || draw.state.simulation.worldspace.is_some()
        }) {
            let mut systems = Vec::with_capacity(self.systems.len());
            // One work budget for the whole scene frame (decision `particles/shared-limits-frame-budget`).
            let mut work = 0;
            let mut cost = Duration::ZERO;
            for system in &mut self.systems {
                // This path interleaves CPU snapshots with uploads.
                let started = budget.map(|_| Instant::now());
                let playback = match &system.source {
                    DrawSource::Static(_) => None,
                    DrawSource::Atlas(index) => Some(&self.atlases[*index].playback),
                };
                let simulation = &mut system.state.simulation;
                let clock = simulation.clock(time);
                let snapshot = simulation.snapshot_with_atlas_budget(clock, playback, &mut work)?;
                if let Some(started) = started {
                    cost += started.elapsed();
                }
                systems.push(system.commit(gpu, snapshot));
            }
            self.pool_mode.observe(cost, budget);
            return Ok(PreparedParticles {
                system_count: systems.len(),
                systems,
            });
        }
        let started = budget.map(|_| Instant::now());
        let mut work = 0;
        let mut frames = std::mem::take(&mut self.frame_spare);
        frames.clear();
        for system in &mut self.systems {
            let playback = match &system.source {
                DrawSource::Static(_) => None,
                DrawSource::Atlas(index) => Some(&self.atlases[*index].playback),
            };
            let simulation = &mut system.state.simulation;
            simulation.set_model(system.state.params.model)?;
            let clock = simulation.clock(time);
            let frame = simulation.snapshot_with_atlas_budget(clock, playback, &mut work);
            match frame {
                Ok(frame) => frames.push(frame),
                Err(error) => {
                    for draw in &mut self.systems {
                        draw.state.simulation.reset_temporal();
                    }
                    return Err(error);
                }
            }
        }
        if let Some(started) = started {
            self.pool_mode
                .observe(Self::solve_cost(&self.systems, started), budget);
        }
        // Complete every bounded CPU solve before committing any GPU frame data.
        let mut systems = Vec::with_capacity(self.systems.len());
        for (system, snapshot) in self.systems.iter_mut().zip(frames.drain(..)) {
            systems.push(system.commit(gpu, snapshot));
        }
        self.frame_spare = frames;
        Ok(PreparedParticles {
            system_count: systems.len(),
            systems,
        })
    }

    // Called for every output before its first clear or uniform write. Models are
    // held immutable by the prepared-frame lease until the matching draws finish.
    pub(crate) fn validate_camera(&self, camera: crate::CameraOffset) -> Result<(), RenderError> {
        if self.has_parallax {
            for system in self
                .systems
                .iter()
                .filter(|system| system.parallax.depth != [0.; 2])
            {
                rendered_uniform(
                    system.state.params,
                    self.scene_size[0],
                    system.parallax,
                    Some(camera),
                )?;
            }
        }
        Ok(())
    }

    pub(crate) fn timing_targets(&self) -> Option<(&'static str, &wgpu::Texture)> {
        self.refraction_snapshot
            .as_ref()
            .map(|target| ("particles_refraction_snapshot", &target.texture))
    }

    #[cfg(test)]
    pub(crate) fn draw_range(
        &self,
        gpu: &Gpu,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        prepared: &PreparedParticles,
        start: usize,
        len: usize,
    ) -> Result<u64, RenderError> {
        self.draw_range_with_camera::<false>(
            gpu,
            encoder,
            view,
            prepared,
            (start, len),
            RasterPose::STILL,
            crate::placement::Transform::IDENTITY,
            None,
        )
    }

    /// Draws `range` onto `view` placed by `placed`: the scene's output
    /// transform on an output, [`crate::placement::Transform::IDENTITY`] on a
    /// scene-sized composition.
    #[expect(
        clippy::too_many_arguments,
        reason = "range draws carry the output pose, placement and optional GPU timing"
    )]
    pub(crate) fn draw_range_with_camera<const TIMED: bool>(
        &self,
        gpu: &Gpu,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        prepared: &PreparedParticles,
        range: (usize, usize),
        pose: RasterPose,
        placed: crate::placement::Transform,
        timing: Option<&mut Timing>,
    ) -> Result<u64, RenderError> {
        let (start, len) = range;
        let timing = if TIMED {
            timing.map(|timing| RangeTiming {
                timing,
                draw_label: format!("particles/{start}+{len}"),
                range,
            })
        } else {
            None
        };
        let end = start
            .checked_add(len)
            .ok_or_else(|| RenderError::Input("particle draw range overflow".into()))?;
        let frame = &prepared.systems;
        if frame.len() != self.systems.len() {
            return Err(RenderError::Input(
                "particle draw outside prepared frame".into(),
            ));
        }
        let target = RangeTarget { view, pose, placed };
        if let Some(runtime) = &self.event_runtime {
            if start > end || end > runtime.roots.len() {
                return Err(RenderError::Input(
                    "particle draw range outside prepared roots".into(),
                ));
            }
            if len == 0 {
                return Ok(0);
            }
            let bounds = runtime.roots[start].start..runtime.roots[end - 1].end;
            let systems = runtime
                .order
                .iter()
                .filter(|index| bounds.contains(index))
                .map(|&index| (&self.systems[index], &frame[index]));
            self.draw_systems(gpu, encoder, target, systems, timing)
        } else {
            let systems = self.systems.get(start..end).ok_or_else(|| {
                RenderError::Input("particle draw range outside prepared systems".into())
            })?;
            let systems = systems.iter().zip(&frame[start..end]);
            self.draw_systems(gpu, encoder, target, systems, timing)
        }
    }

    /// Draws `systems` in order. Neighbours share one render pass: opening one
    /// costs more CPU time than the draw. A refractive system reads what is
    /// already drawn, so the pass before it ends and it gets its own. Returns the
    /// number of passes.
    fn draw_systems<'s>(
        &self,
        gpu: &Gpu,
        encoder: &mut wgpu::CommandEncoder,
        target: RangeTarget<'_>,
        systems: impl Iterator<Item = (&'s ParticleDraw, &'s PreparedSystem)>,
        mut timing: Option<RangeTiming<'_>>,
    ) -> Result<u64, RenderError> {
        let mut systems = systems
            .filter(|(_, prepared)| prepared.count != 0)
            .peekable();
        let mut passes = 0;
        while let Some((first, prepared)) = systems.next() {
            passes += 1;
            if first.refractive {
                self.copy_refracted(encoder, target.view, timing.as_mut())?;
            }
            let mut pass = crate::begin_timed_pass(
                encoder,
                target.view,
                wgpu::LoadOp::Load,
                timing
                    .as_mut()
                    .and_then(|timed| timed.timing.pass(&timed.draw_label)),
            );
            self.draw_one(gpu, &mut pass, first, prepared, target)?;
            if first.refractive {
                continue;
            }
            while let Some((system, prepared)) = systems.next_if(|(next, _)| !next.refractive) {
                self.draw_one(gpu, &mut pass, system, prepared, target)?;
            }
        }
        Ok(passes)
    }

    /// Copies what is already drawn for a refractive system to read.
    fn copy_refracted(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        mut timing: Option<&mut RangeTiming<'_>>,
    ) -> Result<(), RenderError> {
        let snapshot = self
            .refraction_snapshot
            .as_ref()
            .ok_or_else(|| RenderError::Input("missing particle snapshot owner".into()))?;
        if view.texture().format() != wgpu::TextureFormat::Rgba8Unorm
            || view.texture().width() != self.scene_size[0]
            || view.texture().height() != self.scene_size[1]
        {
            return Err(RenderError::Input(
                "particle refraction target differs from logical RGBA8 prefix".into(),
            ));
        }
        let span = timing.as_deref_mut().and_then(|timed| {
            let (start, len) = timed.range;
            timed
                .timing
                .open(encoder, &format!("particles_refraction_copy/{start}+{len}"))
        });
        encoder.copy_texture_to_texture(
            view.texture().as_image_copy(),
            snapshot.texture.as_image_copy(),
            wgpu::Extent3d {
                width: self.scene_size[0],
                height: self.scene_size[1],
                depth_or_array_layers: 1,
            },
        );
        if let Some(timed) = timing.as_deref() {
            timed.timing.close(encoder, span);
        }
        Ok(())
    }

    fn draw_one(
        &self,
        gpu: &Gpu,
        pass: &mut wgpu::RenderPass<'_>,
        system: &ParticleDraw,
        prepared: &PreparedSystem,
        RangeTarget { pose, placed, .. }: RangeTarget<'_>,
    ) -> Result<(), RenderError> {
        let (scale, offset) = (placed.scale, placed.offset);
        let mut params = rendered_uniform(
            system.state.params,
            self.scene_size[0],
            system.parallax,
            pose.camera,
        )?;
        // The placement offset is a raster shift too; zero for a centered fit.
        params.raster_shift = [
            pose.ndc[0] * scale[0] + offset[0],
            pose.ndc[1] * scale[1] + offset[1],
            0.,
            0.,
        ];
        params.texture_ratio[2] = scale[0];
        params.texture_ratio[3] = scale[1];
        gpu.queue
            .write_buffer(&system.uniform, 0, bytemuck::bytes_of(&params));
        let pipeline = if system.refractive {
            match system.blend {
                ParticleBlend::Translucent => self.refraction_pipeline.as_ref(),
                ParticleBlend::Additive => self.additive_refraction_pipeline.as_ref(),
            }
            .ok_or_else(|| RenderError::Input("missing refraction pipeline".into()))?
        } else {
            match system.blend {
                ParticleBlend::Additive => &self.pipeline,
                ParticleBlend::Translucent => {
                    self.translucent_pipeline.as_ref().ok_or_else(|| {
                        RenderError::Input("missing prepared translucent particle pipeline".into())
                    })?
                }
            }
        };
        pass.set_pipeline(pipeline.get());
        pass.set_vertex_buffer(0, system.instances.slice(..));
        if prepared.pages.is_empty() {
            pass.set_bind_group(0, &system.binds[0], &[]);
            pass.draw(0..6, 0..prepared.count);
        } else {
            // Preserve contiguous birth-order runs and quantized blend stores.
            let mut start = 0;
            while start < prepared.pages.len() {
                let page = prepared.pages[start];
                let mut end = start + 1;
                while end < prepared.pages.len() && prepared.pages[end] == page {
                    end += 1;
                }
                pass.set_bind_group(0, &system.binds[page], &[]);
                pass.draw(0..6, start as u32..end as u32);
                start = end;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
fn make_uniform(system: &ParticleSystem, scene_size: [u32; 2]) -> Result<Uniform, RenderError> {
    make_uniform_with_atlases(system, scene_size, &[])
}

#[cfg(test)]
pub(crate) fn layer_test_system() -> ParticleSystem {
    tests::system()
}

#[cfg(test)]
pub(crate) type LayerTestSample = ([f32; 4], [f32; 4]);

#[cfg(test)]
pub(crate) fn layer_test_snapshot(
    system: &ParticleSystem,
    time: Duration,
) -> Result<Vec<LayerTestSample>, RenderError> {
    Ok(Simulation::new(system, SEED)?
        .snapshot(time)?
        .into_iter()
        .map(|sample| (sample.position_size, sample.color))
        .collect())
}
/// GPU instance slots: one per particle, or every ribbon segment of a rope.
fn drawn_slots(system: &ParticleSystem) -> u64 {
    system
        .rope
        .map_or(u64::from(system.max_count), |rope| {
            rope.segments(system.max_count)
        })
        .max(1)
}

fn make_uniform_with_atlases(
    system: &ParticleSystem,
    scene_size: [u32; 2],
    atlases: &[wlr_content::PreparedAtlas],
) -> Result<Uniform, RenderError> {
    if system
        .placement
        .parallax_depth
        .iter()
        .any(|depth| !depth.is_finite() || depth.abs() > 64.)
    {
        return Err(RenderError::Input(
            "particle camera depth outside finite supported range".into(),
        ));
    }
    if system
        .placement
        .model
        .iter()
        .flatten()
        .chain(&[system.perspective_fov, system.near_z, system.far_z])
        .any(|value| !value.is_finite() || value.abs() > 1_000_000.)
        || [
            system.placement.model[0][3],
            system.placement.model[1][3],
            system.placement.model[2][3],
            system.placement.model[3][3],
        ] != [0., 0., 0., 1.]
        || !(0.001..std::f32::consts::PI).contains(&system.perspective_fov)
        || system.near_z <= 0.
        || system.far_z <= system.near_z
    {
        return Err(RenderError::Input(
            "invalid particle camera or affine placement".into(),
        ));
    }
    let extent = system
        .texture
        .extent(atlases)
        .filter(|size| !size.contains(&0))
        .ok_or_else(|| {
            RenderError::Input("particle sprite references absent/empty atlas extent".into())
        })?;
    let atlas_format = match &system.texture {
        wlr_content::ParticleTexture::Static(_) | wlr_content::ParticleTexture::SharedStatic(_) => {
            0
        }
        wlr_content::ParticleTexture::Atlas(id) => atlas::format_code(atlases[id.index()].format()),
    };
    Ok(Uniform {
        model: system.placement.model,
        projection: [
            scene_size[0] as f32 / scene_size[1] as f32,
            (system.perspective_fov * 0.5).tan().recip(),
            system.near_z,
            system.far_z,
        ],
        texture_ratio: [
            extent[1] as f32 / extent[0] as f32,
            if system.perspective {
                0.
            } else {
                scene_size[1] as f32
            },
            0.0,
            0.0,
        ],
        atlas_format: [atlas_format, 0, 0, u32::from(system.placement.worldspace)],
        worldspace_camera: [0.; 4],
        raster_shift: [0.; 4],
        orientation: orientation_basis(system.orientation, &system.placement)?,
        refraction: system.refraction.as_ref().map_or([0.; 4], |profile| {
            [
                profile.amount,
                scene_size[0] as f32,
                scene_size[1] as f32,
                match &profile.normal {
                    wlr_content::ParticleNormal::Texture(map) => map.encoding,
                    // Normal atlases are admitted only as plain RGBA.
                    wlr_content::ParticleNormal::Atlas(_) => {
                        wlr_content::NormalEncoding::Uncompressed
                    }
                }
                .x_bias(),
            ]
        }),
        trail: match (system.trail, system.rope) {
            (Some(trail), _) => [trail.length, trail.min_length, trail.max_length, 1.],
            // Rope segments carry `segment / width` as velocity; dividing by the
            // texture ratio makes each stretched quad span exactly its segment.
            (None, Some(_)) => [extent[0] as f32 / extent[1] as f32, 0., f32::MAX, 1.],
            (None, None) => [0.; 4],
        },
        eye_local: if !system.placement.worldspace
            && (system.trail.is_some() || system.rope.is_some())
        {
            local_eye(system.placement.model)?
        } else {
            [0.; 4]
        },
    })
}

/// Sprite basis in the axes the vertex stage hands to the instance's model,
/// both Y up; zero when the quad needs none (decision `particles/sprite-orientation`).
fn orientation_basis(
    orientation: wlr_content::ParticleOrientation,
    placement: &wlr_content::ParticlePlacement,
) -> Result<[[f32; 4]; 3], RenderError> {
    use wlr_content::ParticleOrientation as O;
    // The placement maps the mirrored simulation space; sprites are turned in
    // the scene the mirror shows.
    let model: [[f32; 4]; 4] = std::array::from_fn(|column| {
        std::array::from_fn(|row| {
            let value = placement.model[column][row];
            if (column == 1) == (row == 1) {
                value
            } else {
                -value
            }
        })
    });
    let rotation = |require_full_rank| model_rotation(&model, require_full_rank);
    let (basis, in_scene) = match (orientation, orientation.basis()) {
        (_, Some(basis)) => basis,
        (O::Screen { world: true }, None) => (IDENTITY_BASIS, true),
        (_, None) => {
            let in_plane =
                model[2][0] == 0. && model[2][1] == 0. && model[0][2] == 0. && model[1][2] == 0.;
            // A system turned only in the screen plane already faces the
            // viewer in its own axes; a collapsed one has no turn to follow.
            match rotation(placement.worldspace) {
                Some(_) if in_plane && !placement.worldspace => return Ok([[0.; 4]; 3]),
                Some(_) if in_plane => (IDENTITY_BASIS, false),
                Some(rotation) => (facing_viewer(&rotation), true),
                None => return Ok([[0.; 4]; 3]),
            }
        }
    };
    let basis = if in_scene == placement.worldspace {
        basis
    } else {
        let rotation = rotation(placement.worldspace).ok_or_else(|| {
            RenderError::Input(if placement.worldspace {
                "particle local orientation on a singular worldspace system basis".into()
            } else {
                "particle world orientation on a singular system basis".into()
            })
        })?;
        if placement.worldspace {
            // R·v takes a local orientation into scene axes.
            basis.map(|v| {
                std::array::from_fn(|row| {
                    rotation[0][row] * v[0] + rotation[1][row] * v[1] + rotation[2][row] * v[2]
                })
            })
        } else {
            // Rᵀ·v takes a scene orientation into system-local axes.
            basis.map(|v| rotation.map(|col| col[0] * v[0] + col[1] * v[1] + col[2] * v[2]))
        }
    };
    let mut out = basis.map(|v| [v[0], v[1], v[2], 0.]);
    out[0][3] = 1.;
    Ok(out)
}

const IDENTITY_BASIS: wlr_content::SpriteBasis = [[1., 0., 0.], [0., 1., 0.], [0., 0., 1.]];

/// The part of a rotation that turns about the view axis; its tilt is dropped.
/// A mirrored system keeps its mirror.
fn facing_viewer(rotation: &[[f32; 3]; 3]) -> wlr_content::SpriteBasis {
    let [x, y, z] = *rotation;
    let determinant = x[0] * (y[1] * z[2] - y[2] * z[1])
        + x[1] * (y[2] * z[0] - y[0] * z[2])
        + x[2] * (y[0] * z[1] - y[1] * z[0]);
    let mirror = if determinant < 0. { -1. } else { 1. };
    let (cos, sin) = (x[0] * mirror + y[1], x[1] * mirror - y[0]);
    let length = cos.hypot(sin);
    // Seen from behind there is no preferred turn.
    let (cos, sin) = if length > 1e-6 {
        (cos / length, sin / length)
    } else {
        (1., 0.)
    };
    [
        [cos * mirror, sin * mirror, 0.],
        [-sin, cos, 0.],
        [0., 0., 1.],
    ]
}

/// Orthonormal rotation (columns) of a model's linear part by Gram-Schmidt.
fn model_rotation(model: &[[f32; 4]; 4], require_full_rank: bool) -> Option<[[f32; 3]; 3]> {
    let column = |i: usize| [model[i][0], model[i][1], model[i][2]];
    if require_full_rank {
        // A local orientation needs all three layer axes in scene space.
        let [a, b, c] = [0, 1, 2].map(|i| column(i).map(f64::from));
        let determinant = a[0] * (b[1] * c[2] - b[2] * c[1])
            + a[1] * (b[2] * c[0] - b[0] * c[2])
            + a[2] * (b[0] * c[1] - b[1] * c[0]);
        if determinant == 0. {
            return None;
        }
    }
    let dot = |a: [f32; 3], b: [f32; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let unit = |v: [f32; 3]| {
        let length = dot(v, v).sqrt();
        (length.is_finite() && length > 1e-12).then(|| v.map(|c| c / length))
    };
    let x = unit(column(0))?;
    let y0 = column(1);
    let y = unit(std::array::from_fn(|i| y0[i] - dot(y0, x) * x[i]))?;
    let z = [
        x[1] * y[2] - x[2] * y[1],
        x[2] * y[0] - x[0] * y[2],
        x[0] * y[1] - x[1] * y[0],
    ];
    // Keep a mirrored model mirrored.
    let z = if dot(z, column(2)) < 0. {
        z.map(|c| -c)
    } else {
        z
    };
    Some([x, y, z])
}

fn parallax_layer(
    placement: &wlr_content::ParticlePlacement,
    scene_size: [u32; 2],
) -> crate::ParallaxLayer {
    crate::ParallaxLayer::new(placement.parallax_depth, placement.pivot, scene_size)
}

// Translate only the final visible copy, in scene axes after static/event placement.
// This never feeds camera motion back into birth positions, frozen models or noise.
fn rendered_uniform(
    mut params: Uniform,
    scene_width: u32,
    layer: crate::ParallaxLayer,
    camera: Option<crate::CameraOffset>,
) -> Result<Uniform, RenderError> {
    if layer.depth != [0.; 2]
        && let Some(camera) = camera
    {
        let origin = crate::camera_origin(
            camera,
            scene_width,
            [params.model[3][0], params.model[3][1]],
            layer,
        )?;
        // The camera delta is a Y-up scene displacement; the model lives in the
        // Y-mirrored simulation space the vertex stage mirrors back.
        let delta = [
            origin[0] - params.model[3][0],
            -(origin[1] - params.model[3][1]),
        ];
        params.worldspace_camera[0] = delta[0];
        params.worldspace_camera[1] = delta[1];
        params.model[3][0] += delta[0];
        params.model[3][1] += delta[1];
    }
    if params.atlas_format[3] == 0 && params.trail[3] != 0. {
        params.eye_local = local_eye(params.model)?;
    }
    Ok(params)
}

// Inverse-affine point transform, evaluated in f64 before finite f32 storage.
// Legacy sprites need no inverse; a singular trail basis is explicitly refused.
fn local_eye(model: [[f32; 4]; 4]) -> Result<[f32; 4], RenderError> {
    let columns: [[f64; 3]; 3] =
        std::array::from_fn(|axis| std::array::from_fn(|row| f64::from(model[axis][row])));
    let cross = |a: [f64; 3], b: [f64; 3]| {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    };
    let dot = |a: [f64; 3], b: [f64; 3]| a.into_iter().zip(b).map(|(a, b)| a * b).sum::<f64>();
    let rows = [
        cross(columns[1], columns[2]),
        cross(columns[2], columns[0]),
        cross(columns[0], columns[1]),
    ];
    let determinant = dot(columns[0], rows[0]);
    let eye = [
        -f64::from(model[3][0]),
        -f64::from(model[3][1]),
        1000. - f64::from(model[3][2]),
    ];
    let result = rows.map(|row| dot(row, eye) / determinant);
    if determinant == 0.
        || result
            .into_iter()
            .any(|v| !v.is_finite() || v.abs() > f64::from(f32::MAX))
    {
        return Err(RenderError::Input(
            "particle trail requires invertible finite eye basis".into(),
        ));
    }
    Ok([result[0] as f32, result[1] as f32, result[2] as f32, 1.])
}

/// Whole prepared-scene charge: each atlas page/mip once, static canvas per
/// system, instance stride, aligned uniforms and continuous snapshot buffers.
pub(crate) fn reservation(scene: &Scene) -> Result<u64, RenderError> {
    if scene.width == 0 || scene.height == 0 || scene.particles.len() > MAX_SYSTEMS {
        return Err(RenderError::Input("particle system count exceeds64".into()));
    }
    let mut bytes = 0u64;
    let mut page_count = 0usize;
    let mut bind_count = 0usize;
    for atlas in &scene.particle_atlases {
        page_count = page_count
            .checked_add(atlas.pages().len())
            .filter(|n| *n <= 4096)
            .ok_or_else(|| RenderError::Input("prepared particle atlas pages exceed4096".into()))?;
        bytes = bytes
            .checked_add(atlas::validate(atlas)?)
            .ok_or_else(|| RenderError::Input("atlas reservation overflow".into()))?;
    }
    let plan = event_death::Plan::new(&scene.particles)?;
    if plan
        .templates
        .iter()
        .any(|system| system.refraction.is_some())
    {
        scene
            .validated_draw_order()
            .map_err(|error| RenderError::Input(error.to_string()))?;
    }
    let mut has_snapshot_batch = false;
    for (index, system) in plan.templates.iter().enumerate() {
        let simulation = Simulation::validated(system, SEED.wrapping_add(index as u64))?;
        let event_child = !plan.roots.iter().any(|root| root.start == index);
        let max_batch = simulation.max_snapshot_batch(event_child);
        has_snapshot_batch |= max_batch != 0;
        let snapshot_bytes = Simulation::snapshot_reservation(max_batch);
        make_uniform_with_atlases(system, [scene.width, scene.height], &scene.particle_atlases)?;
        let binding_pages = match &system.texture {
            wlr_content::ParticleTexture::Static(_)
            | wlr_content::ParticleTexture::SharedStatic(_) => 1,
            wlr_content::ParticleTexture::Atlas(id) => scene
                .particle_atlases
                .get(id.index())
                .ok_or_else(|| RenderError::Input("particle references absent atlas".into()))?
                .pages()
                .len(),
        };
        bind_count = bind_count
            .checked_add(binding_pages)
            .filter(|n| *n <= 4096)
            .ok_or_else(|| {
                RenderError::Input("prepared particle page bindings exceed4096".into())
            })?;
        let source = match &system.texture {
            wlr_content::ParticleTexture::Static(_)
            | wlr_content::ParticleTexture::SharedStatic(_) => {
                let image = system
                    .texture
                    .static_image()
                    .expect("matched static texture");
                let bytes = crate::authored::rgba_bytes([image.width, image.height])?;
                if image.rgba.len() as u64 != bytes {
                    return Err(RenderError::Input(
                        "particle RGBA bytes disagree with extent".into(),
                    ));
                }
                bytes
            }
            wlr_content::ParticleTexture::Atlas(id) => {
                scene
                    .particle_atlases
                    .get(id.index())
                    .ok_or_else(|| RenderError::Input("particle references absent atlas".into()))?;
                0
            }
        };
        if let Some(profile) = &system.refraction {
            let normal_fits = match (&profile.normal, &system.texture) {
                // A static map serves every atlas page too (decision `particles/refraction-wider-support`).
                (wlr_content::ParticleNormal::Texture(map), _) => {
                    map.texture.info.logical == map.texture.info.storage
                }
                // Sampled at the sprite's frame UVs: page for page, plain RGBA
                // sprite and normal channels (decision `particles/refraction-atlas-no-normal`).
                (
                    wlr_content::ParticleNormal::Atlas(normal),
                    wlr_content::ParticleTexture::Atlas(albedo),
                ) => match (
                    scene.particle_atlases.get(normal.index()),
                    scene.particle_atlases.get(albedo.index()),
                ) {
                    (Some(normal), Some(albedo)) => {
                        normal.format() == wlr_content::ParticleAtlasFormat::Rgba8888
                            && albedo.format() == wlr_content::ParticleAtlasFormat::Rgba8888
                            && normal.pages().len() == albedo.pages().len()
                            && normal.metadata().frames() == albedo.metadata().frames()
                    }
                    _ => false,
                },
                (wlr_content::ParticleNormal::Atlas(_), _) => false,
            };
            if system.perspective
                || !normal_fits
                || !profile.amount.is_finite()
                || !(-8. ..=8.).contains(&profile.amount)
            {
                return Err(RenderError::Input(
                    "invalid bounded particle refraction profile".into(),
                ));
            }
            if let wlr_content::ParticleNormal::Texture(map) = &profile.normal {
                bytes = bytes
                    .checked_add(crate::authored::rgba_material_bytes(&map.texture)?)
                    .ok_or_else(|| {
                        RenderError::Input("particle normal reservation overflow".into())
                    })?;
            }
        }
        let instance_bytes = drawn_slots(system)
            .checked_mul(std::mem::size_of::<Instance>() as u64)
            .and_then(|n| n.checked_add(continuous::reservation(system)?))
            .and_then(|n| n.checked_add(snapshot_bytes?))
            .and_then(|n| {
                n.checked_add(if system.placement.worldspace {
                    u64::from(system.max_count) * 320
                } else {
                    0
                })
            })
            .and_then(|n| n.checked_add(UNIFORM_RESERVATION))
            .and_then(|n| n.checked_add(source))
            .ok_or_else(|| RenderError::Input("particle instance reservation overflow".into()))?;
        bytes = bytes
            .checked_add(instance_bytes)
            .ok_or_else(|| RenderError::Input("particle total reservation overflow".into()))?;
    }
    if has_snapshot_batch {
        bytes = bytes
            .checked_add(continuous::Batch::CHUNK_BYTES)
            .ok_or_else(|| RenderError::Input("particle total reservation overflow".into()))?;
    }
    if plan
        .templates
        .iter()
        .any(|system| system.refraction.is_some())
    {
        bytes = bytes
            .checked_add(crate::authored::rgba_bytes([scene.width, scene.height])?)
            .ok_or_else(|| RenderError::Input("particle snapshot reservation overflow".into()))?;
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn system() -> ParticleSystem {
        ParticleSystem {
            blend: ParticleBlend::Additive,
            refraction: None,
            trail: None,
            rope: None,
            orientation: wlr_content::ParticleOrientation::Screen { world: false },
            angular_motion: None,
            perspective: true,
            rotation_min: [0.; 3],
            rotation_max: [0.; 3],
            texture: wlr_content::ParticleTexture::Static(wlr_content::DecodedImage {
                width: 1,
                height: 1,
                rgba: vec![255; 4],
            }),
            placement: wlr_content::ParticlePlacement {
                pivot: [0.; 2],
                worldspace: false,
                parallax_depth: [0.; 2],
                model: [
                    [1., 0., 0., 0.],
                    [0., 1., 0., 0.],
                    [0., 0., 1., 0.],
                    [0., 0., 0., 1.],
                ],
            },
            perspective_fov: 50.0f32.to_radians(),
            near_z: 0.1,
            far_z: 10_000.0,
            max_count: 100,
            rate: 10.0,
            emission_burst: None,
            audio_emission: None,
            event_children: Vec::new(),
            sequence_multiplier: 1.0,
            frame_blend: true,
            random_frame: false,
            playback_rate: 1.,
            start_time: 0.0,
            speed: 1.0,
            size_multiplier: 1.0,
            color_multiplier: [1.0; 3],
            emitter_origin: [0.0; 3],
            emitter_shape: ParticleEmitterShape::Sphere { distance: [0.; 2] },
            emitter_speed: [0.; 2],
            control_points: Default::default(),
            sequence: None,
            alpha: None,
            alpha_oscillation: None,
            alpha_change: None,
            alpha_composition: wlr_content::ParticleAlphaComposition::FadeThenOscillation,
            size_oscillation: None,
            color_change: None,
            turbulence: None,
            turbulent_velocity: None,
            alpha_multiplier: 1.,
            directions: [1.0; 3],
            sign: [0.0; 3],
            lifetime: [2.0; 2],
            lifetime_exponent: 1.,
            size: [4.0; 2],
            size_exponent: 1.,
            size_changes: Vec::new(),
            velocity_min: [10.0, 20.0, 0.0],
            velocity_max: [10.0, 20.0, 0.0],
            color_min: [1.0; 3],
            color_max: [1.0; 3],
            gravity: [0.0; 3],
            linear_drag: 0.,
            oscillation_frequency: [1.0; 2],
            oscillation_phase: [0.0; 2],
            oscillation_scale: [0.0; 2],
            oscillation_mask: [0.0; 3],
            fade_in: 0.1,
            fade_out: 1.0,
        }
    }

    // Independently evaluated column-major common_particles.h matrices for
    // authored XYZ=(0.3,-0.5,0.8), with ShaderUnit's reversed mul convention.
    pub(super) const ROTATION_RIGHT: [f64; 3] = [
        0.7130526226654533,
        -0.6853164493328192,
        -0.14797743606298916,
    ];
    pub(super) const ROTATION_UP: [f64; 3] =
        [0.5308298352694897, 0.665589341657975, -0.5246051031576704];

    #[test]
    fn column_major_particle_tangent_oracle_preserves_nonsymmetric_xyz_vector() {
        let (sx, cx) = 0.3_f64.sin_cos();
        let (sy, cy) = (-0.5_f64).sin_cos();
        let (sz, cz) = 0.8_f64.sin_cos();
        // Arrays retain the literal GLSL constructor's columns, rather than
        // repeating the production WGSL sequence of scalar rotations.
        let z = [[cz, -sz, 0.], [sz, cz, 0.], [0., 0., 1.]];
        let x = [[1., 0., 0.], [0., cx, -sx], [0., sx, cx]];
        let y = [[cy, 0., sy], [0., 1., 0.], [-sy, 0., cy]];
        let apply = |matrix: [[f64; 3]; 3], v: [f64; 3]| {
            std::array::from_fn(|row| (0..3).map(|col| matrix[col][row] * v[col]).sum::<f64>())
        };
        let tangent = |v| apply(y, apply(x, apply(z, v)));
        for (actual, expected) in [
            (tangent([1., 0., 0.]), ROTATION_RIGHT),
            (tangent([0., 1., 0.]), ROTATION_UP),
            (
                tangent([2., -3., 5.]),
                [2.1236792937588973, -1.8897998903328657, 5.469793655318051],
            ),
        ] {
            for axis in 0..3 {
                assert!(
                    (actual[axis] - expected[axis]).abs() < 1e-12,
                    "tangent axis {axis}: {actual:?} != {expected:?}"
                );
            }
        }
    }

    #[test]
    fn orthographic_annulus_projection_and_random_rotation_use_authored_parameters() {
        let mut system = system();
        system.perspective = false;
        system.emitter_origin = [0.; 3];
        system.directions = [1.; 3];
        system.sign = [0.; 3];
        system.emitter_shape = ParticleEmitterShape::Sphere {
            distance: [20., 40.],
        };
        system.velocity_min = [0.; 3];
        system.velocity_max = [0.; 3];
        system.rotation_min = [0.2, 0.3, 0.4];
        system.rotation_max = system.rotation_min;
        let simulation = Simulation::new(&system, SEED).unwrap();
        for birth in 1..30 {
            let p = simulation.particle(birth, 0.).unwrap();
            let radius = p.position_size[0].hypot(p.position_size[1]);
            assert!(
                (20. ..=40.).contains(&radius),
                "orthographic radius {radius}"
            );
            assert_eq!(p.rotation, [0.2, 0.3, 0.4, 0.]);
        }
        let uniform = make_uniform(&system, [200, 100]).unwrap();
        assert_eq!(uniform.texture_ratio[1], 100.);
    }
    #[test]
    fn births_lifetime_and_seek_are_deterministic() {
        let mut simulation = Simulation::new(&system(), SEED).expect("valid synthetic system");
        assert!(
            simulation
                .snapshot(Duration::ZERO)
                .expect("bounded snapshot")
                .is_empty()
        );
        let first = simulation
            .snapshot(Duration::from_secs(1))
            .expect("bounded snapshot");
        assert_eq!(first.len(), 10);
        let _later = simulation
            .snapshot(Duration::from_secs(100_000))
            .expect("bounded snapshot");
        assert_eq!(
            first,
            simulation
                .snapshot(Duration::from_secs(1))
                .expect("bounded snapshot")
        );
        assert_eq!(
            simulation
                .snapshot(Duration::from_secs(3))
                .expect("bounded snapshot")
                .len(),
            20
        );
        let p = simulation.particle(1, 1.0).expect("alive particle");
        assert_eq!(p.position_size, [10.0, -20.0, 0.0, 2.0]);
        assert!(simulation.particle(1, 2.0).is_none());
    }

    #[test]
    fn prewarm_and_speed_preserve_age_and_emission_rate() {
        let mut config = system();
        config.start_time = 1.0;
        config.speed = 0.5;
        let mut simulation = Simulation::new(&config, SEED).expect("valid prewarm system");
        assert_eq!(
            simulation
                .snapshot(Duration::ZERO)
                .expect("bounded snapshot")
                .len(),
            10
        );
        assert_eq!(
            simulation.particle(1, 1.0).expect("alive").position_size,
            [5.0, -10.0, 0.0, 2.0]
        );
        assert!(simulation.particle(1, 2.0).is_none());
    }

    #[test]
    fn fade_and_closed_form_oscillation_are_continuous() {
        assert_eq!(alpha(0.05, 0.1, 0.8), 0.5);
        assert!((alpha(0.9, 0.1, 0.8) - 0.5).abs() < 0.000001);
        assert_eq!(alpha(0.0, 0.0, 1.0), 1.0);
        let mut config = system();
        config.velocity_min = [0.0; 3];
        config.velocity_max = [0.0; 3];
        config.oscillation_scale = [10.0; 2];
        config.oscillation_mask = [1.0, 0.0, 0.0];
        // The phase operator extends the authored upper endpoint by TAU.
        // These endpoints therefore pin the phase to exactly one full turn.
        config.oscillation_phase = [TAU, 0.0];
        let simulation = Simulation::new(&config, SEED).expect("valid oscillator");
        let start = simulation.particle(1, 0.0).expect("alive");
        assert_eq!(start.position_size[0], 0.0);
        let a = simulation.particle(1, 0.9).expect("alive");
        let b = simulation.particle(1, 0.9001).expect("alive");
        assert!((a.position_size[0] - b.position_size[0]).abs() < 0.002);
        assert_eq!(a.position_size[1], 0.0);
        let quarter_turn = simulation
            .particle(1, std::f32::consts::FRAC_PI_2)
            .expect("alive at a quarter turn");
        assert!((quarter_turn.position_size[0] + 10.0).abs() < 0.00001);
    }

    #[test]
    fn full_pool_drops_ticks_without_backlog_and_recycles_only_expired_slots() {
        let mut pool = EmissionPool::default();
        for (millis, ids) in [
            (249, vec![]),
            (250, vec![1]),
            (500, vec![1, 2]),
            (1000, vec![1, 2]),
            (1249, vec![1, 2]),
            (1250, vec![2, 3]),
            (1500, vec![3, 4]),
        ] {
            pool.advance(Duration::from_millis(millis), 4., 2, [1.; 2], SEED)
                .unwrap();
            assert_eq!(
                pool.living.keys().copied().collect::<Vec<_>>(),
                ids,
                "time {millis}"
            );
            assert!(pool.deaths.len() <= 2);
        }
        assert_eq!(pool.living[&3], Duration::from_millis(1250));
        assert_eq!(pool.living[&4], Duration::from_millis(1500));
    }

    #[test]
    fn saturated_snapshots_are_cadence_and_seek_independent() {
        let mut config = system();
        config.max_count = 3;
        config.rate = 20.;
        config.lifetime = [0.2, 1.];
        let mut direct = Simulation::new(&config, SEED).unwrap();
        let expected = direct.snapshot(Duration::from_secs(10)).unwrap();
        let mut partitioned = Simulation::new(&config, SEED).unwrap();
        for millis in (0..10000).step_by(37) {
            assert!(
                partitioned
                    .snapshot(Duration::from_millis(millis))
                    .unwrap()
                    .len()
                    <= 3
            );
        }
        assert_eq!(
            partitioned.snapshot(Duration::from_secs(10)).unwrap(),
            expected
        );
        partitioned.snapshot(Duration::from_secs(20)).unwrap();
        assert_eq!(
            partitioned.snapshot(Duration::from_secs(10)).unwrap(),
            expected,
            "backward seek replays deterministically"
        );
        assert_eq!(
            partitioned.snapshot(Duration::from_secs(10)).unwrap(),
            expected,
            "same timestamp is idempotent"
        );
    }

    #[test]
    fn skipped_ticks_match_a_slow_independent_admission_timeline() {
        let now = Duration::from_secs(30);
        let rate = 20.;
        let capacity = 3;
        let mut admitted = 0;
        let mut alive: Vec<(u64, Duration, Duration)> = Vec::new();
        // Deliberately enumerate every attempted tick, without the production skip jump.
        for tick in 1..=600 {
            let born = Duration::from_secs_f64(tick as f64 / 20.);
            alive.retain(|(_, _, death)| *death > born);
            if alive.len() < capacity {
                admitted += 1;
                let lifetime =
                    Duration::from_secs_f32(random_for_birth(SEED, admitted).range([0.2, 1.]));
                alive.push((admitted, born, born + lifetime));
            }
        }
        alive.retain(|(_, _, death)| *death > now);
        let mut pool = EmissionPool::default();
        pool.advance(now, rate, capacity as u32, [0.2, 1.], SEED)
            .unwrap();
        assert_eq!(pool.admitted, admitted);
        assert_eq!(
            pool.living,
            alive.into_iter().map(|(id, born, _)| (id, born)).collect()
        );
    }

    #[test]
    fn live_active_clock_timeline_bounds_actual_pool_work_without_uptime_replay() {
        // These active times compose with the presenter's 24h/25h injected-source
        // oracle. Only authored 15s prewarm is added; no source uptime reaches the pool.
        let mut pool = EmissionPool::default();
        let mut cursor = 0;
        for (active_ms, budget) in [(0, 376), (250, 8), (2250, 52), (2250, 1), (2283, 2)] {
            let now = Duration::from_secs(15) + Duration::from_millis(active_ms);
            let events = pool.advance(now, 25., 360, [8., 20.], SEED).unwrap();
            assert!(
                events <= budget,
                "active {active_ms}ms processed {events} steps, limit {budget}"
            );
            assert!(
                pool.next_tick >= cursor,
                "normal live advances must retain cursor"
            );
            if active_ms == 250 {
                assert!(pool.next_tick > 375, "short advance must not reset prewarm");
            }
            cursor = pool.next_tick;
        }
        let mut recreated = EmissionPool::default();
        assert_eq!(
            recreated
                .advance(Duration::from_secs(15), 25., 360, [8., 20.], SEED)
                .unwrap(),
            375,
            "recreate performs prewarm only"
        );
        let error = pool
            .advance(
                Duration::from_secs(48 * 3600 + 15),
                25.,
                360,
                [8., 20.],
                SEED,
            )
            .unwrap_err();
        assert!(
            error.to_string().contains("particle frame work exceeds"),
            "explicit exact capture still enforces replay budget"
        );
    }

    #[test]
    fn pool_replay_budget_fails_explicitly_and_does_not_keep_partial_results() {
        let mut pool = EmissionPool::default();
        for _ in 0..2 {
            let error = pool
                .advance(Duration::from_secs(100), 100_000., 1, [0.000_001; 2], SEED)
                .unwrap_err();
            assert!(error.to_string().contains("particle frame work exceeds"));
            assert!(pool.living.is_empty());
            assert!(pool.last_time.is_none());
        }
        pool.advance(Duration::from_secs(1), 10000., 1, [0.001; 2], SEED)
            .unwrap();
        assert_eq!(pool.living.len(), 1);
        assert_eq!(
            pool.deaths.len(),
            1,
            "memory stays bounded by pool capacity"
        );
    }

    #[test]
    fn invalid_inputs_are_rejected() {
        let mut config = system();
        config.rate = 100.0;
        assert!(
            Simulation::new(&config, SEED)
                .expect("bounded saturated pool")
                .pool
                .is_some()
        );
        config.rate = 10.0;
        config.oscillation_mask[0] = f32::NAN;
        assert!(Simulation::new(&config, SEED).is_err());
        config.oscillation_mask[0] = 0.0;
        config.max_count = MAX_PARTICLES + 1;
        assert!(Simulation::new(&config, SEED).is_err());
    }

    #[test]
    fn sphere_sign_bounds_and_transform_use_authored_values() {
        let mut config = system();
        config.emitter_shape = ParticleEmitterShape::Sphere {
            distance: [10., 20.],
        };
        config.sign = [0.0, 0.0, 1.0];
        config.emitter_origin = [1.0, 2.0, 3.0];
        let simulation = Simulation::new(&config, SEED).expect("valid sphere");
        for birth in 1..100 {
            let p = simulation
                .particle(birth, 0.0)
                .expect("alive")
                .position_size;
            let squared = (p[0] - 1.0).powi(2) + (p[1] + 2.0).powi(2) + (p[2] - 3.0).powi(2);
            assert!((99.99..=400.01).contains(&squared));
            assert!(p[2] >= 3.0);
        }
        config.placement.model[0][0] = -2.;
        config.placement.model[1][1] = 3.;
        config.placement.model[2][2] = 4.;
        let uniform = make_uniform(&config, [100, 100]).expect("valid camera");
        assert_eq!(uniform.model[0], [-2.0, 0.0, 0.0, 0.0]);
        assert_eq!(uniform.model[3], [0.0, 0.0, 0.0, 1.0]);
        config.near_z = config.far_z;
        assert!(make_uniform(&config, [100, 100]).is_err());
    }
}

#[cfg(test)]
mod gpu_tests {
    use super::*;
    #[test]
    #[ignore = "requires Vulkan; independent nonsymmetric XYZ particle tangent coverage"]
    fn authored_xyz_rotation_matches_column_major_particle_tangents() {
        let mut particle = super::tests::system();
        particle.perspective = false;
        particle.max_count = 1;
        particle.rate = 1.;
        particle.size = [200.; 2];
        particle.velocity_min = [0.; 3];
        particle.velocity_max = [0.; 3];
        particle.rotation_min = [0.3, -0.5, 0.8];
        particle.rotation_max = particle.rotation_min;
        particle.fade_in = 0.;
        let scene = Scene {
            draw_order: None,
            parallax: None,
            camera_zoom: wlr_content::CameraZoom::ONE,
            shake: None,
            width: 200,
            height: 200,
            clear_color: [0., 0., 0., 1.],
            images: vec![],
            particles: vec![particle],
            particle_atlases: Vec::new(),
            sounds: vec![],
            property_animations: Vec::new(),
            property_modules: Vec::new(),
            bloom: None,
        };
        let gpu = Gpu::new(Gpu::instance(), None).expect("explicit particle XYZ rotation gate");
        let mut renderer =
            crate::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
        let pixels = renderer
            .capture(&gpu, [200, 200], Duration::from_secs(1), 0)
            .unwrap();
        let right = super::tests::ROTATION_RIGHT;
        let up = super::tests::ROTATION_UP;
        let determinant = right[0] * up[1] - up[0] * right[1];
        let mut inside = 0;
        let mut outside = 0;
        for y in 0..200 {
            for x in 0..200 {
                let world_x = x as f64 + 0.5 - 100.;
                let world_y = 100. - (y as f64 + 0.5);
                let local_x = (world_x * up[1] - world_y * up[0]) / determinant;
                let local_y = (right[0] * world_y - right[1] * world_x) / determinant;
                // Exclude two local units beside edges to avoid rasterization boundary rules.
                let expected = if local_x.abs() < 48. && local_y.abs() < 48. {
                    inside += 1;
                    Some(255)
                } else if local_x.abs() > 52. || local_y.abs() > 52. {
                    outside += 1;
                    Some(0)
                } else {
                    None
                };
                if let Some(expected) = expected {
                    let offset = (y * 200 + x) * 4;
                    assert_eq!(
                        &pixels[offset..offset + 3],
                        &[expected; 3],
                        "authored XYZ coverage pixel {x},{y}, local={local_x},{local_y}"
                    );
                }
            }
        }
        assert!(
            inside > 7000 && outside > 30000,
            "oracle coverage inside={inside}, outside={outside}"
        );
    }

    #[test]
    #[ignore = "requires local real snow scene via WLR_REAL_SCENE_ROOT/WLR_SHARED_ASSETS and Vulkan"]
    fn real_saturated_snow_scene_preserves_background_and_replays_particles() {
        let root =
            std::env::var_os("WLR_REAL_SCENE_ROOT").expect("explicit real scene root required");
        let assets =
            std::env::var_os("WLR_SHARED_ASSETS").expect("explicit shared assets required");
        let mut scene = wlr_content::load_scene(
            std::path::Path::new(&root),
            Some(std::path::Path::new(&assets)),
        )
        .unwrap();
        assert_eq!([scene.width, scene.height], [1920, 1080]);
        assert_eq!(scene.images.len(), 1);
        assert_eq!(scene.particles.len(), 1);
        let system = &scene.particles[0];
        assert_eq!(
            (
                system.max_count,
                system.rate,
                system.lifetime,
                system.start_time
            ),
            (360, 25., [8., 20.], 15.),
            "pinned real snow profile"
        );
        let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
        let particles = std::mem::take(&mut scene.particles);
        let mut background_renderer =
            crate::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
        let background = background_renderer
            .capture(&gpu, [1920, 1080], Duration::ZERO, 0)
            .unwrap();
        assert!(
            background
                == scene.images[0]
                    .source
                    .as_texture()
                    .expect("texture fixture")
                    .rgba,
            "unmodified background asset must survive at native resolution"
        );
        scene.particles = particles;
        let mut renderer =
            crate::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
        let mut first = None;
        let mut previous = None;
        for second in [0, 2, 20, 60, 0] {
            let pixels = renderer
                .capture(&gpu, [1920, 1080], Duration::from_secs(second), 0)
                .unwrap();
            let changed = pixels
                .as_chunks::<4>()
                .0
                .iter()
                .zip(background.as_chunks::<4>().0)
                .filter(|(a, b)| a != b)
                .count();
            assert!(
                (100..200000).contains(&changed),
                "visible localized snow expected, t={second}: {changed}"
            );
            assert!(
                pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(background.as_chunks::<4>().0)
                    .all(|(a, b)| a[0] >= b[0] && a[1] >= b[1] && a[2] >= b[2]),
                "additive snow cannot darken background"
            );
            let pool = renderer.particles.systems[0]
                .state
                .simulation
                .pool
                .as_ref()
                .expect("saturating path");
            assert!(pool.living.len() <= 360);
            println!(
                "real snow t={second}: changed_pixels={changed}, living={}, admitted={}, attempted={}",
                pool.living.len(),
                pool.admitted,
                (second + 15) * 25
            );
            if second == 60 {
                assert!(
                    pool.admitted < (second + 15) * 25,
                    "real scene must exercise capacity drops"
                );
            }
            if let Some(previous) = &previous {
                assert!(
                    pixels != *previous,
                    "real particles must move/recycle over time"
                );
            }
            if let Some(first) = &first {
                if second == 0 {
                    assert!(
                        pixels == *first,
                        "backward replay must restore exact real scene frame"
                    );
                }
            } else {
                first = Some(pixels.clone());
            }
            previous = Some(pixels);
        }
    }

    #[test]
    #[ignore = "requires Vulkan; independent saturated sprite capacity and recycle oracle"]
    fn saturated_pool_composites_only_admitted_living_sprites() {
        let mut particle = super::tests::system();
        particle.max_count = 2;
        particle.rate = 4.;
        particle.start_time = 0.;
        particle.lifetime = [1.; 2];
        particle.size = [200.; 2];
        particle.velocity_min = [0.; 3];
        particle.velocity_max = [0.; 3];
        particle.oscillation_scale = [0.; 2];
        particle.fade_in = 0.;
        particle.fade_out = 1.;
        particle.color_multiplier = [0.1; 3];
        let scene = Scene {
            draw_order: None,
            parallax: None,
            camera_zoom: wlr_content::CameraZoom::ONE,
            shake: None,
            width: 200,
            height: 100,
            clear_color: [0., 0., 0., 1.],
            images: vec![],
            particles: vec![particle],
            particle_atlases: Vec::new(),
            sounds: vec![],
            property_animations: Vec::new(),
            property_modules: Vec::new(),
            bloom: None,
        };
        let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
        let mut renderer =
            crate::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
        // Two overlapping 10%-white sprites give ~51/255, never 3 or 4 sprites.
        for (millis, expected) in [
            (249, 0),
            (250, 26),
            (500, 51),
            (1000, 51),
            (1250, 51),
            (10000, 51),
            (250, 26),
        ] {
            let pixels = renderer
                .capture(&gpu, [200, 100], Duration::from_millis(millis), 0)
                .unwrap();
            let center = (50 * 200 + 100) * 4;
            for value in &pixels[center..center + 3] {
                assert!(
                    u8::abs_diff(*value, expected) <= 1,
                    "time {millis}: center {:?}, expected {expected}",
                    &pixels[center..center + 4]
                );
            }
            assert_eq!(pixels[center + 3], 255);
        }
    }

    #[test]
    #[ignore = "requires Vulkan hardware; isolated particles and fill projection gate"]
    fn particle_only_draw_is_square_in_both_output_aspects() {
        let mut particle = super::tests::system();
        particle.max_count = 4;
        particle.rate = 1.;
        particle.start_time = 1.5;
        particle.lifetime = [4.; 2];
        particle.size = [200.; 2];
        particle.velocity_min = [0.; 3];
        particle.velocity_max = [0.; 3];
        particle.oscillation_scale = [0.; 2];
        particle.fade_in = 0.;
        particle.fade_out = 1.;
        let scene = Scene {
            draw_order: None,
            parallax: None,
            camera_zoom: wlr_content::CameraZoom::ONE,
            shake: None,
            width: 200,
            height: 100,
            clear_color: [0., 0., 0., 1.],
            images: vec![],
            particles: vec![particle],
            particle_atlases: Vec::new(),
            sounds: vec![],
            property_animations: Vec::new(),
            property_modules: Vec::new(),
            bloom: None,
        };
        let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
        let mut renderer = crate::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
            .expect("particle fixture");
        for size in [[100, 200], [400, 100]] {
            let rgba = renderer
                .capture(&gpu, size, Duration::ZERO, 0)
                .expect("particle-only capture");
            let lit: Vec<_> = rgba
                .as_chunks::<4>()
                .0
                .iter()
                .enumerate()
                .filter(|(_, p)| p[0] > 128)
                .map(|(i, _)| (i as u32 % size[0], i as u32 / size[0]))
                .collect();
            let min_x = lit.iter().map(|p| p.0).min().expect("particle must draw");
            let max_x = lit.iter().map(|p| p.0).max().expect("particle must draw");
            let min_y = lit.iter().map(|p| p.1).min().expect("particle must draw");
            let max_y = lit.iter().map(|p| p.1).max().expect("particle must draw");
            assert!(
                u32::abs_diff(max_x - min_x, max_y - min_y) <= 1,
                "sprite stretched in {size:?}: ({min_x},{min_y})..({max_x},{max_y})"
            );
            let center = ((size[1] / 2 * size[0] + size[0] / 2) * 4) as usize;
            assert_eq!(&rgba[center..center + 3], &[255; 3]);
            assert_eq!(&rgba[..3], &[0; 3]);
            let later = renderer
                .capture(&gpu, size, Duration::from_millis(600), 0)
                .expect("same stationary particles");
            assert_eq!(
                rgba, later,
                "birth count changes must not distort stationary additive opaque sprites"
            );
        }
        // Isolate actual particle motion from godrays, tint and image layers.
        let mut moving = super::tests::system();
        moving.max_count = 4;
        moving.rate = 1.;
        moving.start_time = 1.1;
        moving.lifetime = [4.; 2];
        moving.size = [100.; 2];
        moving.velocity_min = [50., 0., 0.];
        moving.velocity_max = [50., 0., 0.];
        moving.oscillation_scale = [0.; 2];
        moving.fade_in = 0.;
        moving.fade_out = 1.;
        let scene = Scene {
            draw_order: None,
            parallax: None,
            camera_zoom: wlr_content::CameraZoom::ONE,
            shake: None,
            width: 200,
            height: 100,
            clear_color: [0., 0., 0., 1.],
            images: vec![],
            particles: vec![moving],
            particle_atlases: Vec::new(),
            sounds: vec![],
            property_animations: Vec::new(),
            property_modules: Vec::new(),
            bloom: None,
        };
        let mut renderer = crate::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
            .expect("moving particle fixture");
        let first = renderer
            .capture(&gpu, [100, 200], Duration::ZERO, 0)
            .expect("first particle frame");
        let later = renderer
            .capture(&gpu, [100, 200], Duration::from_millis(500), 0)
            .expect("moving particle frame");
        let left_edge = |rgba: &[u8]| {
            rgba.as_chunks::<4>()
                .0
                .iter()
                .enumerate()
                .filter(|(_, p)| p[0] > 128)
                .map(|(i, _)| i as u32 % 100)
                .min()
                .expect("visible moving sprite")
        };
        assert!(
            left_edge(&later) > left_edge(&first) + 3,
            "positive X velocity must move the isolated sprite right"
        );
    }
}

#[cfg(test)]
#[path = "particles/angular_tests.rs"]
mod angular_tests;

#[cfg(test)]
#[path = "particles/compound_tests.rs"]
mod compound_tests;

#[cfg(test)]
#[path = "particles/modifier_tests.rs"]
mod modifier_tests;

#[cfg(test)]
#[path = "particles/layer_modifier_tests.rs"]
mod layer_modifier_tests;

#[cfg(test)]
#[path = "particles/scene_axis_tests.rs"]
mod scene_axis_tests;
#[cfg(test)]
#[path = "particles/sizechange_tests.rs"]
mod sizechange_tests;

#[cfg(test)]
#[path = "particles/drag_tests.rs"]
mod drag_tests;

#[cfg(test)]
#[path = "particles/corpus_profile_tests.rs"]
mod corpus_profile_tests;

#[cfg(test)]
#[path = "particles/alpha_oscillation_tests.rs"]
mod alpha_oscillation_tests;

#[cfg(test)]
#[path = "particles/translucent_tests.rs"]
mod translucent_tests;

#[cfg(test)]
#[path = "particles/colorchange_tests.rs"]
mod colorchange_tests;

#[cfg(test)]
#[path = "particles/turbulence_tests.rs"]
mod turbulence_tests;

#[cfg(test)]
#[path = "particles/swirl_tests.rs"]
mod swirl_tests;

#[cfg(test)]
#[path = "particles/frame_reuse_tests.rs"]
mod frame_reuse_tests;
#[cfg(test)]
#[path = "particles/parallel_tests.rs"]
mod parallel_tests;
#[cfg(test)]
#[path = "particles/wave2_bench_tests.rs"]
mod wave2_bench_tests;
#[cfg(test)]
#[path = "particles/wave2_motion_tests.rs"]
mod wave2_motion_tests;

/// `smoke1` of the engine draws greys from 114 to 146: puffs never get a hue.
#[cfg(test)]
#[test]
fn a_random_colour_lies_on_the_line_between_both_authored_colours() {
    let mut system = tests::system();
    system.color_min = [146. / 255.; 3];
    system.color_max = [114. / 255.; 3];
    let greys = Simulation::new(&system, 7).unwrap();
    system.color_min = [0., 1., 0.5];
    system.color_max = [1., 0., 0.5];
    let mixed = Simulation::new(&system, 7).unwrap();
    let mut distinct = std::collections::BTreeSet::new();
    for birth in 0..16 {
        let time = Duration::from_millis(1);
        let [r, g, b, _] = greys
            .particle_state(birth, time, 0.001, true)
            .unwrap()
            .color;
        assert!(r == g && g == b, "{r} {g} {b}");
        distinct.insert(r.to_bits());
        let [r, g, b, _] = mixed
            .particle_state(birth, time, 0.001, true)
            .unwrap()
            .color;
        assert!((r + g - 1.).abs() < 1e-6 && (b - 0.5).abs() < 1e-6);
    }
    assert!(distinct.len() > 8);
}

#[cfg(test)]
#[test]
fn camera_translation_is_world_axis_render_only_and_preserves_frozen_model_and_trail_eye() {
    let centred = |depth| crate::ParallaxLayer {
        depth,
        from_centre: [0.; 2],
    };
    let camera = crate::CameraState::new(crate::CameraConfig::new(0.5, 0., 1.).unwrap());
    let sample = Some(crate::SceneUv::new([0.75, 0.25]).unwrap());
    let camera = camera
        .advanced(Duration::ZERO, sample)
        .unwrap()
        .advanced(Duration::from_secs(1), sample)
        .unwrap();
    let mut system = tests::system();
    system.placement.parallax_depth = [0.5, -0.25];
    system.placement.pivot = [100., 50.];
    system.placement.model = [
        [0., 2., 0., 0.],
        [3., 0., 0., 0.],
        [0., 0., 1., 0.],
        [10., 20., 7., 1.],
    ];
    system.trail = Some(wlr_content::ParticleTrail {
        length: 0.05,
        min_length: 0.,
        max_length: 10.,
    });
    let frozen = make_uniform(&system, [200, 100]).unwrap();
    let original = frozen.model;
    let visible = rendered_uniform(
        frozen,
        200,
        parallax_layer(&system.placement, [200, 100]),
        Some(camera.offset()),
    )
    .unwrap();
    // The model lives in the mirrored simulation space: a Y-up delta is
    // subtracted there, for either camera.
    assert_eq!(visible.model[3], [22.5, 26.25, 7., 1.]);
    assert_eq!(visible.model[..3], original[..3]);
    assert_eq!(visible.eye_local, [-13.125, -7.5, 993., 1.]);
    assert_eq!(
        frozen.model, original,
        "rendering never mutates simulation/event placement"
    );
    assert_eq!(
        rendered_uniform(
            frozen,
            200,
            parallax_layer(&system.placement, [200, 100]),
            Some(camera.offset())
        )
        .unwrap()
        .model,
        visible.model,
        "no accumulated camera translation"
    );
    assert_eq!(
        rendered_uniform(frozen, 200, centred([0.; 2]), Some(camera.offset()))
            .unwrap()
            .model,
        original
    );
    assert_eq!(
        rendered_uniform(frozen, 200, centred([0., 1.]), Some(camera.offset()))
            .unwrap()
            .model[3],
        [10., -5., 7., 1.]
    );
    // An off-centre layer is displaced by amount * depth * position as well.
    system.placement.pivot = [110., 70.];
    assert_eq!(
        rendered_uniform(
            frozen,
            200,
            parallax_layer(&system.placement, [200, 100]),
            Some(camera.offset())
        )
        .unwrap()
        .model[3],
        [25., 28.75, 7., 1.]
    );
    let mut invalid = frozen;
    invalid.model[3][0] = 100_000_000.;
    assert!(rendered_uniform(invalid, 200, centred([1.; 2]), Some(camera.offset())).is_err());
    assert_eq!(invalid.model[3][0], 100_000_000.);
    for depth in [[f32::NAN, 0.], [65., 0.]] {
        system.placement.parallax_depth = depth;
        assert!(make_uniform(&system, [200, 100]).is_err());
    }
}

#[path = "particles/birth_cache.rs"]
mod birth_cache;

#[cfg(test)]
#[path = "particles/birth_cache_tests.rs"]
mod birth_cache_tests;
