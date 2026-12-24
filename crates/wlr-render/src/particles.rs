//! Deterministic native simulation for bounded sprite particle profiles.

use std::time::{Duration, Instant};

use bytemuck::{Pod, Zeroable};
use wlr_content::{
    ParticleAlpha, ParticleAlphaComposition, ParticleBlend, ParticleEmitterShape, ParticleSystem,
    Scene,
};
use wlr_cpu::{budget::FrameBudget, frame_pool::PoolTiming};

use crate::{
    EntryPoint, Gpu, ImageTarget, Pipeline, RenderError,
    gpu_timing::Timing,
    pipeline_builds::{Builds, BuiltPipeline},
    preparation::buffer_init,
};

#[path = "particle_atlas.rs"]
mod atlas;
#[path = "particles/birth.rs"]
mod birth;
#[path = "particles/cells.rs"]
mod cells;
#[path = "particles/event_death.rs"]
mod event_death;
#[cfg(test)]
#[path = "particles/fade_tests.rs"]
mod fade_tests;
#[path = "particles/field.rs"]
mod field;
#[cfg(test)]
#[path = "particles/fireworks_tests.rs"]
mod fireworks_tests;
#[cfg(test)]
#[path = "particles/frame_blend_tests.rs"]
mod frame_blend_tests;
#[cfg(test)]
#[path = "particles/late_frame_tests.rs"]
mod late_frame_tests;
#[path = "particles/law.rs"]
mod law;
#[path = "particles/math.rs"]
mod math;
#[path = "particles/noise.rs"]
mod noise;
#[cfg(test)]
#[path = "particles/orientation_tests.rs"]
mod orientation_tests;
#[cfg(test)]
#[path = "particles/recorded_tests.rs"]
mod recorded_tests;
#[path = "particles/rope.rs"]
mod rope;
#[cfg(test)]
#[path = "particles/rope_tests.rs"]
mod rope_tests;
#[path = "particles/scene_clock.rs"]
mod scene_clock;
#[path = "particles/schedule.rs"]
mod schedule;
#[path = "particles/simulation.rs"]
mod simulation;
#[path = "particles/turbulence.rs"]
mod turbulence;
#[path = "particles/worldspace.rs"]
mod worldspace;
use law::Poses;
use schedule::Lifespan;
use simulation::Simulation;

const MAX_PARTICLES: u32 = wlr_content::PARTICLE_MAX_CAPACITY;
const MAX_SYSTEMS: usize = 64;
const MAX_SIZE_CHANGES: usize = 64;
const MAX_HALF_SIZE: f64 = 500_000_000_000.;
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
/// A particle, or a segment of a ribbon, as the vertex shader reads it.
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable, PartialEq)]
struct Instance {
    // Position and velocity use scene axes when the system is worldspace.
    position_size: [f32; 4],
    color: [f32; 4],
    /// A segment of a ribbon, which never turns, keeps here where its texture
    /// begins and ends.
    rotation: [f32; 3],
    /// Frame of the atlas and the one after it.
    frames: [u16; 2],
    velocity: [f32; 3],
    /// Weight of the second frame.
    blend: f32,
}

impl Instance {
    const EMPTY: Self = Self {
        position_size: [0.; 4],
        color: [0.; 4],
        rotation: [0.; 3],
        frames: [0; 2],
        velocity: [0.; 3],
        blend: 0.,
    };

    fn new<const N: usize>(poses: &Poses<N>, lane: usize, frame: atlas::FrameSample) -> Self {
        let [x, y, z] = math::column(&poses.position, lane);
        let [r, g, b] = math::column(&poses.color, lane);
        Self {
            position_size: [x, y, z, poses.size[lane]],
            color: [r, g, b, poses.alpha[lane]],
            rotation: math::column(&poses.angle, lane),
            frames: [frame.current, frame.next],
            velocity: math::column(&poses.velocity, lane),
            blend: frame.blend,
        }
    }

    fn is_finite(&self) -> bool {
        self.position_size
            .iter()
            .chain(&self.velocity)
            .all(|value| value.is_finite())
    }
}

/// What a system draws in one frame.
#[derive(Debug, Default)]
struct Snapshot {
    instances: Vec<Instance>,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct Uniform {
    model: [[f32; 4]; 4],
    // x = aspect, y = cot(fov/2), z = near, w = far.
    projection: [f32; 4],
    texture_ratio: [f32; 4],
    atlas_format: [u32; 4],
    /// Length factor, its limits, and 1 for trails or 2 for ribbons.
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

fn random_for_birth(seed: u64, birth: u64) -> Random {
    Random(seed ^ birth.wrapping_mul(0x9e37_79b9_7f4a_7c15))
}

/// Refuses a system outside the bounds that the laws of motion rely on.
fn validate(system: &ParticleSystem) -> Result<(), RenderError> {
    if system.size_changes.len() > MAX_SIZE_CHANGES {
        return Err(RenderError::Input(
            "particle sizechange count exceeds 64".into(),
        ));
    }
    let wlr_content::ParticleControlPoints {
        attractions,
        vortices,
        ..
    } = &system.control_points;
    let has_children = !system.event_children.is_empty();
    let values = [
        system.rate,
        system.start_time,
        system.speed,
        system.size_multiplier,
        system.size_exponent,
        system.lifetime_exponent,
        system.alpha_multiplier,
        system.fade_in,
        system.fade_out,
        system.linear_drag,
    ];
    let vectors: &[&[f32]] = &[
        &system.rotation_min,
        &system.rotation_max,
        &system.color_multiplier,
        &system.emitter_origin,
        &system.directions,
        &system.sign,
        &system.lifetime,
        &system.size,
        &system.emitter_speed,
        &system.sequence.map_or([0.; 3], |sequence| sequence.start),
        &system.sequence.map_or([0.; 3], |sequence| sequence.end),
        &system.velocity_min,
        &system.velocity_max,
        &system.color_min,
        &system.color_max,
        &system.gravity,
        &system.oscillation_frequency,
        &system.oscillation_phase,
        &system.oscillation_scale,
        &system.oscillation_mask,
    ];
    if values
        .iter()
        .chain(vectors.iter().flat_map(|v| v.iter()))
        .any(|v| !v.is_finite() || v.abs() > 1_000_000.0)
        || system
            .turbulent_velocity
            .as_ref()
            .is_some_and(|field| !field.is_valid())
        || system.trail.is_some_and(|trail| !trail.is_valid())
        || system.rope.is_some_and(|shape| {
            !rope::rope_is_valid(shape, system.max_count) || system.trail.is_some()
        })
        || system.color_change.is_some_and(|change| !change.is_valid())
        || (system.alpha_change.is_some()
            != matches!(
                system.alpha_composition,
                ParticleAlphaComposition::ChangeThenOscillation
                    | ParticleAlphaComposition::OscillationThenChange
            ))
        || system.alpha_change.is_some_and(|change| {
            !change.is_valid() || system.fade_in != 0. || system.fade_out != 1.
        })
        || system
            .alpha_oscillation
            .is_some_and(|envelope| !envelope.is_valid())
        || (matches!(
            system.alpha_composition,
            ParticleAlphaComposition::OscillationThenFade
                | ParticleAlphaComposition::OscillationThenChange
        ) && system.alpha_oscillation.is_none())
        || system.size_oscillation.is_some_and(|envelope| {
            let max = f64::from(system.size[0].max(system.size[1]))
                * f64::from(system.size_multiplier)
                * 0.5
                * f64::from(envelope.scale[1]);
            !envelope.is_valid()
                || !system.size_changes.is_empty()
                || !max.is_finite()
                || max > MAX_HALF_SIZE
        })
        || system.angular_motion.is_some_and(|motion| {
            motion
                .velocity_min
                .iter()
                .chain(&motion.velocity_max)
                .chain(&motion.acceleration)
                .any(|value| !value.is_finite() || value.abs() > 1_000_000.)
                || !motion.drag.is_finite()
                || motion.drag.abs() > 1_000_000.
        })
        || system.audio_emission.is_some_and(|audio| {
            !audio.is_valid()
                || system.emission_burst.is_some()
                || has_children
        })
        || system.emission_burst.is_some_and(|count| {
            count == 0 || count > MAX_PARTICLES || system.rate != 0. || system.start_time != 0.
        })
        || !(1..=MAX_PARTICLES).contains(&system.max_count)
        || !(0.0..=wlr_content::PARTICLE_MAX_RATE).contains(&system.rate)
        || !system.sequence_multiplier.is_finite()
        || !(0.0..=1024.0).contains(&system.sequence_multiplier)
        || !(0. ..=wlr_content::PARTICLE_MAX_PREWARM * wlr_content::PARTICLE_MAX_PLAYBACK_RATE)
            .contains(&system.start_time)
        || !(0. ..=wlr_content::PARTICLE_MAX_PLAYBACK_RATE)
            .contains(&system.playback_rate)
        || system.lifetime.iter().any(|v| *v <= 0.0 || *v > 3600.0)
        || match system.emitter_shape {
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
                    || system.sign != [0.; 3]
            }
        }
        || system.alpha.is_some_and(|alpha| {
            !(0. ..=1.).contains(&alpha.min)
                || !(0. ..=1.).contains(&alpha.max)
                || !alpha.exponent.is_finite()
                || !(0. ..=1_000_000.).contains(&alpha.exponent)
                || alpha.exponent == 0.
        })
        || system.alpha_multiplier < 0.
        || system
            .sequence
            .is_some_and(|sequence| !(2..=1024).contains(&sequence.count))
        || system.lifetime_exponent <= 0.
        || (system.lifetime_exponent != 1. && system.lifetime[0] > system.lifetime[1])
        || (system.emitter_speed != [0.; 2]
            && !matches!(system.emitter_shape, ParticleEmitterShape::Sphere { .. }))
        || system.size.iter().any(|v| *v <= 0.0)
        || system.size_multiplier <= 0.0
        || system.size_exponent <= 0.
        || (system.size_exponent != 1. && system.size[0] > system.size[1])
        || system.size_changes.iter().any(|change| {
            let max_birth_size = f64::from(system.size[0].max(system.size[1]))
                * f64::from(system.size_multiplier)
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
        || !(0.0..=1.0).contains(&system.fade_in)
        // A fade-out start before the fade-in end is valid: the fade-in
        // branch wins up to its end, as in upstream `alphafade`
        // (3047405322 Rain_Splash: in 0.5, out 0.01; decision `particles/eventspawn-continuous-child`).
        || !(0.0..=1.0).contains(&system.fade_out)
        || system.sign.iter().any(|v| ![-1.0, 0.0, 1.0].contains(v))
    {
        return Err(RenderError::Input(
            "invalid bounded particle parameters".into(),
        ));
    }
    let max_life = system.lifetime[0].max(system.lifetime[1]);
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
        system.linear_drag,
        system.speed,
        max_life,
        system.velocity_min.map(|v| {
            v - system
                .turbulent_velocity
                .as_ref()
                .map_or(0., |field| field.speed[1])
                - system.emitter_speed[0]
                    .abs()
                    .max(system.emitter_speed[1].abs())
        }),
        system.velocity_max.map(|v| {
            v + system
                .turbulent_velocity
                .as_ref()
                .map_or(0., |field| field.speed[1])
                + system.emitter_speed[0]
                    .abs()
                    .max(system.emitter_speed[1].abs())
        }),
        system
            .gravity
            .map(|axis| f64::from(axis.abs()) + operator_acceleration_bound),
        !attractions.is_empty() || !vortices.is_empty(),
    ) || system.angular_motion.is_some_and(|motion| {
        !drag_fits_f32(
            motion.drag,
            system.speed,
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
        .map(|draw| draw.state.simulation.work_per_step())
        .sum();
    // The end of a frame falls between two steps and takes one of its own.
    let steps = (MAX_STEP_WORK as f64 / work.max(1.) - 1.).clamp(1., 1e6);
    Duration::from_secs_f64(steps / f64::from(law::STEPS_PER_SECOND))
}

impl ParticleDraw {
    /// Uploads one snapshot and returns its buffer to the simulation for the next
    /// frame.
    fn commit(&mut self, gpu: &Gpu, atlases: &[atlas::Draw], snapshot: Snapshot) -> PreparedSystem {
        if !snapshot.instances.is_empty() {
            gpu.queue.write_buffer(
                &self.instances,
                0,
                bytemuck::cast_slice(&snapshot.instances),
            );
        }
        let count = snapshot.instances.len() as u32;
        let runs = match self.source {
            DrawSource::Atlas(index) if self.binds.len() > 1 => {
                let frames = snapshot.instances.iter().map(|one| one.frames[0]);
                atlases[index].playback.runs(frames)
            }
            DrawSource::Atlas(_) | DrawSource::Static(_) => vec![(0, count)],
        };
        let prepared = PreparedSystem { count, runs };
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
    /// Neighbours drawn at once: the page they show and the end of the run.
    runs: Vec<(u32, u32)>,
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
                    Simulation::new(system, SEED.wrapping_add(root.unwrap_or(index) as u64))?,
                    make_uniform_with_atlases(
                        system,
                        [scene.width, scene.height],
                        &scene.particle_atlases,
                    )?,
                ))
            })
            .collect::<Result<Vec<_>, RenderError>>()?;
        let frames_entry = wgpu::BindGroupLayoutEntry {
            binding: 7,
            visibility: wgpu::ShaderStages::VERTEX,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only: true },
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        };
        let layout = gpu
            .device
            .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("particle-bindings"),
                entries: &[
                    frames_entry,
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
                        frames_entry,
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
        let whole = atlas::frames_buffer(gpu, &[atlas::FrameUv::WHOLE])?;
        let request_pipeline = |blend, label, layout: &wgpu::PipelineLayout, fragment| {
            let (shader, layout) = (shader.clone(), layout.clone());
            builds.request(crate::authored::STAGE, move |gpu| {
                gpu.create_pipeline(&Pipeline {
                    topology: wgpu::PrimitiveTopology::TriangleStrip,
                    label,
                    layout: &layout,
                    vertex: EntryPoint {
                        module: &shader,
                        entry: "vertex",
                    },
                    buffers: &[Some(wgpu::VertexBufferLayout {
                        array_stride: std::mem::size_of::<Instance>() as u64,
                        step_mode: wgpu::VertexStepMode::Instance,
                        attributes: &wgpu::vertex_attr_array![0 => Float32x4, 1 => Float32x4, 2 => Float32x3, 3 => Uint16x2, 4 => Float32x3, 5 => Float32],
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
            let frames = match &source {
                DrawSource::Static(_) => &whole,
                DrawSource::Atlas(index) => &atlases[*index].frames,
            };
            let binds = pairs
                .into_iter()
                .enumerate()
                .map(|(page, (view, sampler))| {
                    let mut entries = vec![
                        wgpu::BindGroupEntry {
                            binding: 7,
                            resource: frames.as_entire_binding(),
                        },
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
            draw.state.simulation.set_audio_spectrum(bands16);
        }
    }

    pub(crate) fn has_systems(&self) -> bool {
        !self.systems.is_empty()
    }

    pub(crate) fn uses_pool(&self) -> bool {
        self.systems
            .iter()
            .any(|system| system.state.simulation.schedule.emitter.remembers())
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
            if let Some(timing) = system.state.simulation.pool_timing() {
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
        let workers: simulation::PoolSource = if self.pool_mode.pool_allowed(budget) {
            simulation::shared_pool
        } else {
            || None
        };
        for draw in &mut self.systems {
            draw.state.simulation.plan_frame(workers, budget.is_some());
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
                prepared.push(system.commit(gpu, &self.atlases, snapshot));
            }
            runtime.recycle(frames);
            return Ok(PreparedParticles {
                systems: prepared,
                system_count: runtime.order.len(),
            });
        }
        let started = budget.map(|_| Instant::now());
        // One work budget for the whole scene frame (decision `particles/shared-limits-frame-budget`).
        let mut work = 0;
        let mut frames = std::mem::take(&mut self.frame_spare);
        frames.clear();
        for system in &mut self.systems {
            let playback = match &system.source {
                DrawSource::Static(_) => None,
                DrawSource::Atlas(index) => Some(&self.atlases[*index].playback),
            };
            let simulation = &mut system.state.simulation;
            let clock = simulation.clock(time);
            let frame = simulation
                .set_model(system.state.params.model)
                .and_then(|()| simulation.frame(clock, playback, &mut work));
            match frame {
                Ok(frame) => frames.push(frame),
                Err(error) => {
                    for draw in &mut self.systems {
                        draw.state.simulation.reset();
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
            systems.push(system.commit(gpu, &self.atlases, snapshot));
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
        // Birth order holds: particles are never regrouped by page.
        let mut start = 0;
        for &(page, end) in &prepared.runs {
            pass.set_bind_group(0, &system.binds[page as usize], &[]);
            pass.draw(0..4, start..end);
            start = end;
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
            (None, Some(_)) => [extent[0] as f32 / extent[1] as f32, 0., f32::MAX, 2.],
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
    for system in &plan.templates {
        // The same checks as before drawing.
        Simulation::new(system, SEED)?;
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
            .and_then(|n| n.checked_add(u64::from(system.max_count) * Simulation::BYTES_EACH))
            .and_then(|n| n.checked_add(UNIFORM_RESERVATION))
            .and_then(|n| n.checked_add(source))
            .ok_or_else(|| RenderError::Input("particle instance reservation overflow".into()))?;
        bytes = bytes
            .checked_add(instance_bytes)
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
            assert_eq!(p.rotation, [0.2, 0.3, 0.4]);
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
        let mut config = system();
        config.velocity_min = [0.0; 3];
        config.velocity_max = [0.0; 3];
        config.oscillation_scale = [10.0; 2];
        config.oscillation_mask = [1.0, 0.0, 0.0];
        // The phase operator extends the authored upper endpoint by TAU.
        // These endpoints therefore pin the phase to exactly one full turn.
        config.oscillation_phase = [std::f32::consts::TAU, 0.0];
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
    fn invalid_inputs_are_rejected() {
        let mut config = system();
        config.rate = 100.0;
        assert!(
            Simulation::new(&config, SEED)
                .expect("bounded saturated pool")
                .schedule
                .emitter
                .remembers()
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
            let simulation = &renderer.particles.systems[0].state.simulation;
            assert!(simulation.count() <= 360);
            println!(
                "real snow t={second}: changed_pixels={changed}, living={}, admitted={}, attempted={}",
                simulation.count(),
                simulation.admitted(),
                (second + 15) * 25
            );
            if second == 60 {
                assert!(
                    simulation.admitted() < (second + 15) * 25,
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
#[path = "particles/pointer_attract_tests.rs"]
mod pointer_attract_tests;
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
        let [r, g, b, _] = greys.particle_state(birth, time, 0.001).unwrap().color;
        assert!(r == g && g == b, "{r} {g} {b}");
        distinct.insert(r.to_bits());
        let [r, g, b, _] = mixed.particle_state(birth, time, 0.001).unwrap().color;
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
