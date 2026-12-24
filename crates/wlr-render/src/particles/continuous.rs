//! Deterministic numerical port policy: rational 120Hz source grid, never output frames.
use super::*;
use std::{collections::BTreeMap, sync::Mutex};
use wlr_content::{ParticleAudioResponse, ParticlePlacement, ParticleTurbulence, ParticleVortex};
use wlr_cpu::frame_pool::{
    self, FramePool, PoolTiming, broadcast_chunks, chunk_ranges, take_chunk,
};

const DOMAIN: u64 = 0xa51c_27eb_4830_96df;
pub(super) const STEPS_PER_SECOND: u128 = 120;
const PARALLEL_MIN_STEPS: usize = 1024;

#[derive(Debug, Default)]
pub(super) enum Parallelism {
    #[default]
    Shared,
    #[cfg(test)]
    Sequential,
    #[cfg(test)]
    Pool(FramePool),
}

impl Parallelism {
    fn pool(&self, pool_allowed: bool) -> Option<&FramePool> {
        match self {
            Self::Shared if pool_allowed => frame_pool::shared(frame_pool::THREADS),
            #[cfg(test)]
            Self::Pool(pool) => Some(pool),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Initial {
    pub position: [f64; 3],
    pub velocity: [f64; 3],
}
#[derive(Debug, Clone, Copy)]
pub(super) struct Query {
    pub birth: u64,
    pub born: Duration,
    pub source_origin: Duration,
    pub age: Duration,
}
#[derive(Debug, Clone, Copy)]
pub(super) struct Dynamics {
    pub gravity: [f64; 3],
    pub drag: f32,
    pub speed: f32,
    /// `oscillateposition` displacement added to the integrated base path;
    /// the field acts at the visible point (decision `particles/turbulence-with-oscillateposition`).
    pub oscillation: Option<Oscillation>,
}

/// One particle's `oscillateposition` draws: the exact integral of the
/// upstream derivative-of-cosine operator, `a·(cos(f·age + φ) − cos φ)` per
/// axis, with `a` already scaled by mask and speed.
#[derive(Debug, Clone, Copy)]
pub(super) struct Oscillation {
    pub frequency: [f64; 3],
    pub amplitude: [f64; 3],
    pub phase: [f64; 3],
    /// Worldspace birth basis: the local displacement in scene axes.
    pub basis: Option<[[f32; 4]; 4]>,
}
impl Oscillation {
    fn rotated(&self, local: [f64; 3]) -> [f64; 3] {
        self.basis
            .map_or(local, |basis| worldspace::vector(basis, local))
    }
    /// Displacement from the base path at `age` seconds.
    pub fn offset(&self, age: f64) -> [f64; 3] {
        self.rotated(std::array::from_fn(|axis| {
            self.amplitude[axis]
                * ((self.frequency[axis] * age + self.phase[axis]).cos() - self.phase[axis].cos())
        }))
    }
    /// Time derivative of [`Self::offset`].
    pub fn velocity(&self, age: f64) -> [f64; 3] {
        self.rotated(std::array::from_fn(|axis| {
            -self.amplitude[axis]
                * self.frequency[axis]
                * (self.frequency[axis] * age + self.phase[axis]).sin()
        }))
    }
    fn visible(oscillation: Option<&Self>, position: [f64; 3], age: f64) -> [f64; 3] {
        oscillation.map_or(position, |oscillation| {
            let offset = oscillation.offset(age);
            std::array::from_fn(|axis| position[axis] + offset[axis])
        })
    }
}
#[derive(Debug, Clone, Copy)]
struct Track {
    born: Duration,
    source_origin: Duration,
    grid: u64,
    motion: Initial,
    /// [`Field::frame`] of the last sample: a track not sampled in the current
    /// frame belongs to a particle that is no longer drawn.
    frame: u64,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Request {
    pub query: Query,
    pub initial: Initial,
    pub dynamics: Dynamics,
}

impl Request {
    pub fn apply_basis(&mut self, basis: worldspace::Matrix) {
        self.initial.position = worldspace::point(basis, self.initial.position);
        self.initial.velocity = worldspace::vector(basis, self.initial.velocity);
        if let Some(oscillation) = &mut self.dynamics.oscillation {
            oscillation.basis = Some(basis);
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Clock {
    source_birth: Duration,
    grid: u64,
    remainder: u128,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum ClockError {
    SourceBirth,
    GridIndex,
}

impl ClockError {
    fn into_render(self) -> RenderError {
        RenderError::Input(
            match self {
                Self::SourceBirth => "continuous source birth clock overflow",
                Self::GridIndex => "continuous grid index overflow",
            }
            .into(),
        )
    }
}

impl Clock {
    pub fn new(query: Query) -> Result<Self, ClockError> {
        let Query {
            born,
            source_origin,
            age,
            ..
        } = query;
        let source_birth = source_origin
            .checked_add(born)
            .ok_or(ClockError::SourceBirth)?;
        let ticks = age.as_nanos() * STEPS_PER_SECOND;
        let grid = u64::try_from(ticks / 1_000_000_000).map_err(|_| ClockError::GridIndex)?;
        Ok(Self {
            source_birth,
            grid,
            remainder: ticks - u128::from(grid) * 1_000_000_000,
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct Plan {
    track: Track,
    clock: Clock,
}

impl Plan {
    fn new(request: &Request, clock: Clock, cached: Option<&Track>, frame: u64) -> Self {
        let Query {
            born,
            source_origin,
            ..
        } = request.query;
        let cached =
            cached.filter(|track| track.born == born && track.source_origin == source_origin);
        let mut track = match cached.filter(|track| track.grid <= clock.grid) {
            Some(track) => *track,
            None => Track {
                born,
                source_origin,
                grid: 0,
                motion: request.initial,
                frame,
            },
        };
        track.frame = frame;
        Self { track, clock }
    }

    fn step_count(&self) -> u128 {
        u128::from(self.clock.grid - self.track.grid) + u128::from(self.clock.remainder != 0)
    }
}

#[derive(Debug)]
struct Planned {
    plan: Plan,
    step_limit: usize,
}

#[derive(Debug)]
enum IntegrationError {
    Budget,
    EndpointClock,
    NonFinite,
}

impl IntegrationError {
    // An explicit conversion: a `From` impl into `RenderError` would make `?`
    // ambiguous in closures elsewhere in the crate.
    fn into_render(self) -> RenderError {
        match self {
            Self::Budget => frame_work_error(),
            Self::EndpointClock => RenderError::Input("continuous endpoint clock overflow".into()),
            Self::NonFinite => {
                RenderError::Input("continuous particle motion exceeds finite storage".into())
            }
        }
    }
}

#[derive(Debug)]
struct Integrated<T> {
    steps: usize,
    result: Result<(Track, T), IntegrationError>,
}

impl<T> Integrated<T> {
    fn charge(self, work: &mut usize, step_work: usize) -> Result<(Track, T), RenderError> {
        if self.steps != 0 {
            super::charge(work, self.steps * step_work)?;
        }
        self.result.map_err(IntegrationError::into_render)
    }
}

/// One integrated request: its finished instance page or error.
type BatchOutput = Integrated<Result<Option<usize>, RenderError>>;

#[derive(Debug, Default)]
pub(super) struct Batch {
    plans: Vec<Planned>,
    step_prefix: Vec<usize>,
    outputs: Vec<Option<BatchOutput>>,
    new_tracks: Vec<(u64, Track)>,
}

type BatchChunk<'a> = (
    &'a mut [PreparedSample],
    &'a [Planned],
    &'a mut [Option<BatchOutput>],
);

impl Batch {
    pub(super) const SLOT_BYTES: u64 = (std::mem::size_of::<Planned>()
        + std::mem::size_of::<Option<BatchOutput>>()
        + std::mem::size_of::<(u64, Track)>()) as u64;

    // One temporary chunk array per scene. Broadcasts run in sequence across
    // systems, and integration has the larger record. The pool override allows
    // 8 workers and chunk_ranges schedules up to 3 chunks per worker.
    pub(super) const CHUNK_BYTES: u64 =
        (8 * 3 * std::mem::size_of::<Mutex<Option<BatchChunk<'_>>>>()) as u64;

    pub(super) fn prefix_capacity(max_batch: usize) -> usize {
        max_batch.div_ceil(frame_pool::CHUNK_ALIGNMENT) + usize::from(max_batch != 0)
    }

    pub(super) fn with_capacity(max_batch: usize) -> Self {
        Self {
            plans: Vec::with_capacity(max_batch),
            step_prefix: Vec::with_capacity(Self::prefix_capacity(max_batch)),
            outputs: Vec::with_capacity(max_batch),
            new_tracks: Vec::with_capacity(max_batch),
        }
    }

    #[cfg(test)]
    pub(super) fn buffer_capacities(&self) -> [(usize, usize); 4] {
        [
            (self.plans.capacity(), std::mem::size_of::<Planned>()),
            (self.step_prefix.capacity(), std::mem::size_of::<usize>()),
            (
                self.outputs.capacity(),
                std::mem::size_of::<Option<BatchOutput>>(),
            ),
            (
                self.new_tracks.capacity(),
                std::mem::size_of::<(u64, Track)>(),
            ),
        ]
    }
}

#[derive(Debug)]
struct Turbulence {
    settings: ParticleTurbulence,
    kernel: turbulence::Kernel,
    phase_offset: f64,
    strength: f32,
    // Deliberate f32 coefficient policy, reduced AFTER scale is included.
    spatial_coefficient: f32,
    time_coefficient: f32,
    /// Audio response of the current frame, one without audio processing.
    gain: f64,
}
impl Turbulence {
    fn new(settings: ParticleTurbulence, seed: u64) -> Self {
        // Once per independently seeded SYSTEM, not per particle or host update.
        // This separate domain never consumes a legacy initialization draw.
        let spatial_coefficient = 2. * settings.scale;
        let time_coefficient = spatial_coefficient * settings.time_scale;
        let mut field = Self {
            settings,
            kernel: turbulence::Kernel::new(),
            phase_offset: 0.,
            strength: 0.,
            spatial_coefficient,
            time_coefficient,
            gain: silent_gain(settings.audio),
        };
        field.reseed(seed);
        field
    }
    fn reseed(&mut self, seed: u64) {
        let mut random = random_for_birth(seed ^ DOMAIN, 0);
        let phase = random.range(self.settings.phase);
        self.phase_offset =
            turbulence::periodic_product(f64::from(phase), f64::from(self.spatial_coefficient));
        self.strength = random.range(self.settings.speed);
    }
    fn acceleration(&self, position: [f64; 3], time: f64) -> [f64; 3] {
        if self.gain == 0. {
            return [0.; 3];
        }
        // Port-local positions already include the established emitter Y flip.
        // The authored continuous recipe shifts X only; phase zero is NOT a line.
        let point: [f64; 3] = std::array::from_fn(|axis| {
            turbulence::wrap256(
                turbulence::periodic_product(position[axis], f64::from(self.spatial_coefficient))
                    + if axis == 0 {
                        time + self.phase_offset
                    } else {
                        0.
                    },
            )
        });
        let curl = self.kernel.curl(point);
        let magnitude = curl.into_iter().map(|v| v * v).sum::<f64>().sqrt();
        if magnitude == 0. || !magnitude.is_finite() {
            return [0.; 3];
        }
        std::array::from_fn(|axis| {
            curl[axis] / magnitude
                * f64::from(self.strength)
                * f64::from(self.settings.mask[axis])
                * self.gain
        })
    }
}

/// Strength before the first spectrum: silence stops an audio-driven operator.
fn silent_gain(audio: Option<ParticleAudioResponse>) -> f64 {
    if audio.is_some() { 0. } else { 1. }
}

/// One `vortex` operator in simulation axes.
#[derive(Debug)]
struct Vortex {
    settings: ParticleVortex,
    center: [f64; 3],
    axis: [f64; 3],
    /// Turning sense of the simulation axes against the authored Y-up ones.
    sense: f64,
    gain: f64,
}

impl Vortex {
    fn new(settings: ParticleVortex, placement: &ParticlePlacement) -> Self {
        let mut vortex = Self {
            settings,
            center: [0.; 3],
            axis: [0.; 3],
            sense: 1.,
            gain: silent_gain(settings.audio),
        };
        vortex.place(placement);
        vortex
    }

    fn place(&mut self, placement: &ParticlePlacement) {
        // Simulation positions mirror the authored Y.
        let mirrored = |[x, y, z]: [f32; 3]| [f64::from(x), -f64::from(y), f64::from(z)];
        self.center = mirrored(self.settings.center);
        self.axis = mirrored(self.settings.axis);
        self.sense = -1.;
        if placement.worldspace {
            let model = placement.model;
            self.center = worldspace::point(model, self.center);
            let axis = worldspace::vector(model, self.axis);
            let length = dot(axis, axis).sqrt();
            // A flattened basis has no axis left to turn about.
            self.axis = axis.map(|v| if length > 0. { v / length } else { 0. });
            let [x, y, z] = [0, 1, 2].map(|i| std::array::from_fn(|k| f64::from(model[i][k])));
            self.sense = -dot(cross(x, y), z).signum();
        }
    }

    fn add_acceleration(&self, position: [f64; 3], acceleration: &mut [f64; 3]) {
        if self.gain == 0. {
            return;
        }
        let mut radial: [f64; 3] = std::array::from_fn(|i| position[i] - self.center[i]);
        if self.settings.infinite_axis {
            let along = dot(radial, self.axis);
            radial = std::array::from_fn(|i| radial[i] - self.axis[i] * along);
        }
        let tangent = cross(self.axis, radial);
        let length = dot(tangent, tangent).sqrt();
        if length <= 0.001 {
            return;
        }
        let [inner, outer] = self.settings.distance.map(f64::from);
        let [near, far] = self.settings.speed.map(f64::from);
        let distance = dot(radial, radial).sqrt();
        let speed = if distance <= inner {
            near
        } else if distance >= outer {
            far
        } else {
            near + (far - near) * (distance - inner) / (outer - inner)
        };
        for (value, tangent) in acceleration.iter_mut().zip(tangent) {
            *value += tangent / length * speed * self.sense * self.gain;
        }
    }
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

#[derive(Debug)]
struct Attraction {
    offset: [f32; 3],
    origin: [f32; 3],
    scale: f64,
    radius: f64,
    center: Option<[f64; 3]>,
}

#[derive(Debug)]
struct PointerForces {
    placement: ParticlePlacement,
    sample: Option<([f32; 2], [u32; 2])>,
    attractions: Vec<Attraction>,
    /// Length of the prefix applied before movement. Both groups keep file order.
    before_movement_count: usize,
}

impl PointerForces {
    fn new(system: &ParticleSystem) -> Result<Self, RenderError> {
        let operators = &system.control_points.attractions;
        let before = operators.iter().filter(|operator| operator.before_movement);
        let after = operators
            .iter()
            .filter(|operator| !operator.before_movement);
        let before_movement_count = before.clone().count();
        let mut attractions = Vec::with_capacity(operators.len());
        for &operator in before.chain(after) {
            let point = system
                .control_points
                .points
                .get(operator.control_point)
                .filter(|point| {
                    operator.is_valid()
                        && point.follows_pointer
                        && point
                            .offset
                            .iter()
                            .all(|v| v.is_finite() && v.abs() <= 1_000_000.)
                });
            let Some(point) = point else {
                return Err(RenderError::Input(
                    "invalid bounded particle pointer attraction".into(),
                ));
            };
            attractions.push(Attraction {
                offset: point.offset,
                origin: operator.origin,
                scale: f64::from(operator.scale),
                radius: f64::from(operator.threshold) * 0.5,
                center: None,
            });
        }
        Ok(Self {
            placement: system.placement,
            sample: None,
            attractions,
            before_movement_count,
        })
    }

    fn add_acceleration(
        attractions: &[Attraction],
        position: [f64; 3],
        acceleration: &mut [f64; 3],
    ) {
        for attraction in attractions {
            let Some(center) = attraction.center else {
                continue;
            };
            let delta: [f64; 3] = std::array::from_fn(|axis| center[axis] - position[axis]);
            let distance = delta.into_iter().map(|v| v * v).sum::<f64>().sqrt();
            if distance > 0.001 && distance < attraction.radius {
                for (axis, value) in acceleration.iter_mut().enumerate() {
                    *value += delta[axis] / distance * attraction.scale;
                }
            }
        }
    }

    fn update_centers(&mut self) {
        for attraction in &mut self.attractions {
            attraction.center = self.sample.and_then(|(pointer, size)| {
                let [u, v] = pointer.map(f64::from);
                let [x, y, z] = attraction.offset.map(f64::from);
                let scene_point = [u * f64::from(size[0]) + x, v * f64::from(size[1]) + y, z];
                let point = scene_point_to_simulation(&self.placement, scene_point, size)?;
                let origin = attraction.origin.map(f64::from);
                let origin = if self.placement.worldspace {
                    // The operator offset is local to the current emitter.
                    worldspace::vector(self.placement.model, origin)
                } else {
                    origin
                };
                let center = std::array::from_fn(|axis| point[axis] + origin[axis]);
                center.into_iter().all(f64::is_finite).then_some(center)
            });
        }
    }
}

fn scene_point_to_simulation(
    placement: &ParticlePlacement,
    [x, y, z]: [f64; 3],
    size: [u32; 2],
) -> Option<[f64; 3]> {
    let [half_width, half_height] = size.map(|side| f64::from(side) * 0.5);
    // The shader mirrors Y after applying the visible model, so undo the
    // mirror before the inverse affine transform.
    let centered = [x - half_width, y - half_height, z];
    if placement.worldspace {
        // Worldspace births already store scene axes and draw with identity.
        Some(centered)
    } else {
        placement.centered_point_to_local(centered)
    }
}

/// Reservation for the continuous tracks and per-system pointer force state.
pub(super) fn reservation(system: &ParticleSystem) -> Option<u64> {
    let attractions = system.control_points.attractions.len() as u64;
    let vortices = system.control_points.vortices.len() as u64;
    if system.turbulence.is_some() || attractions != 0 || vortices != 0 {
        let tracks = u64::from(system.max_count) * 256 + 1024;
        tracks
            .checked_add(attractions.checked_mul(std::mem::size_of::<Attraction>() as u64)?)?
            .checked_add(vortices.checked_mul(std::mem::size_of::<Vortex>() as u64)?)
    } else {
        Some(0)
    }
}

#[derive(Debug)]
pub(super) struct Field {
    turbulence: Option<Turbulence>,
    pointer: Option<PointerForces>,
    placement: ParticlePlacement,
    vortices: Vec<Vortex>,
    cache: BTreeMap<u64, Track>,
    /// Snapshot counter that ages tracks for eviction.
    frame: u64,
    parallelism: Parallelism,
    pub(super) pool_allowed: bool,
    /// Accumulates all broadcasts for this field during a budgeted frame.
    pub(super) pool_timing: Option<PoolTiming>,
    #[cfg(test)]
    pub(super) parallel_requests: usize,
}

impl Field {
    pub fn for_system(system: &ParticleSystem, seed: u64) -> Result<Option<Self>, RenderError> {
        if matches!(system.rope, Some(wlr_content::ParticleRope::Trail { .. }))
            && !system.control_points.attractions.is_empty()
        {
            return Err(RenderError::Input(
                "particle ropetrail with pointer attraction requires pointer history".into(),
            ));
        }
        if system
            .turbulence
            .is_some_and(|settings| !settings.is_valid() || system.linear_drag < 0.)
            || system
                .control_points
                .vortices
                .iter()
                .any(|vortex| !vortex.is_valid())
        {
            return Err(RenderError::Input(
                "invalid bounded particle parameters".into(),
            ));
        }
        let pointer = (!system.control_points.attractions.is_empty())
            .then(|| PointerForces::new(system))
            .transpose()?;
        let vortices: Vec<_> = system
            .control_points
            .vortices
            .iter()
            .map(|&settings| Vortex::new(settings, &system.placement))
            .collect();
        Ok(
            (system.turbulence.is_some() || pointer.is_some() || !vortices.is_empty())
                .then(|| Self::new(system.turbulence, seed, pointer, system.placement, vortices)),
        )
    }

    fn new(
        settings: Option<ParticleTurbulence>,
        seed: u64,
        pointer: Option<PointerForces>,
        placement: ParticlePlacement,
        vortices: Vec<Vortex>,
    ) -> Self {
        Self {
            turbulence: settings.map(|settings| Turbulence::new(settings, seed)),
            pointer,
            placement,
            vortices,
            cache: BTreeMap::new(),
            frame: 0,
            parallelism: Parallelism::default(),
            pool_allowed: true,
            pool_timing: None,
            #[cfg(test)]
            parallel_requests: 0,
        }
    }

    #[cfg(test)]
    pub fn set_parallelism(&mut self, parallelism: Parallelism) {
        self.parallelism = parallelism;
    }

    pub fn parallel_pool(&self) -> Option<&FramePool> {
        self.parallelism.pool(self.pool_allowed)
    }

    #[cfg(test)]
    pub fn assert_same_cache(&self, other: &Self) {
        assert_eq!(self.frame, other.frame);
        assert_eq!(self.cache.len(), other.cache.len());
        for ((birth, track), (other_birth, other)) in self.cache.iter().zip(&other.cache) {
            assert_eq!(birth, other_birth);
            assert_eq!(track.born, other.born);
            assert_eq!(track.source_origin, other.source_origin);
            assert_eq!(track.grid, other.grid);
            assert_eq!(track.frame, other.frame);
            assert_eq!(
                track.motion.position.map(f64::to_bits),
                other.motion.position.map(f64::to_bits)
            );
            assert_eq!(
                track.motion.velocity.map(f64::to_bits),
                other.motion.velocity.map(f64::to_bits)
            );
        }
    }

    /// Until the first pointer sample, retain the existing analytic path for
    /// systems that have no turbulence.
    pub fn is_active(&self) -> bool {
        self.turbulence.is_some() || !self.vortices.is_empty() || self.observed_pointer().is_some()
    }

    fn observed_pointer(&self) -> Option<&PointerForces> {
        self.pointer
            .as_ref()
            .filter(|pointer| pointer.sample.is_some())
    }

    /// Samples audio-driven operators; their strength holds for the frame.
    pub fn set_audio_spectrum(&mut self, spectrum: &[[f32; 16]; 2]) {
        let gain = |audio: Option<ParticleAudioResponse>| {
            audio.map_or(1., |audio| f64::from(audio.response(spectrum)))
        };
        if let Some(turbulence) = &mut self.turbulence {
            turbulence.gain = gain(turbulence.settings.audio);
        }
        for vortex in &mut self.vortices {
            vortex.gain = gain(vortex.settings.audio);
        }
    }

    pub fn set_model(&mut self, model: [[f32; 4]; 4]) {
        if self.placement.model != model {
            self.placement.model = model;
            for vortex in &mut self.vortices {
                vortex.place(&self.placement);
            }
        }
        if let Some(pointer) = &mut self.pointer
            && pointer.placement.model != model
        {
            pointer.placement.model = model;
            pointer.update_centers();
        }
    }

    pub fn set_pointer_position(&mut self, position: Option<[f32; 2]>, size: [u32; 2]) {
        let sample = position.map(|position| (position, size));
        if let Some(pointer) = &mut self.pointer
            && pointer.sample != sample
        {
            pointer.sample = sample;
            pointer.update_centers();
        }
    }

    /// Starts one snapshot: tracks not sampled since the previous one become
    /// eviction candidates.
    pub fn begin_frame(&mut self) {
        self.frame = self.frame.wrapping_add(1);
    }

    pub fn reseed(&mut self, seed: u64) {
        if let Some(turbulence) = &mut self.turbulence {
            turbulence.reseed(seed);
        }
        self.reset();
    }

    pub fn reset(&mut self) {
        self.cache.clear();
    }

    fn acceleration(&self, position: [f64; 3], time: f64) -> [f64; 3] {
        let mut acceleration = self.turbulence.as_ref().map_or([0.; 3], |turbulence| {
            turbulence.acceleration(position, time)
        });
        if let Some(pointer) = self.observed_pointer() {
            PointerForces::add_acceleration(
                &pointer.attractions[pointer.before_movement_count..],
                position,
                &mut acceleration,
            );
        }
        for vortex in &self.vortices {
            vortex.add_acceleration(position, &mut acceleration);
        }
        acceleration
    }

    pub fn sample(
        &mut self,
        query: Query,
        initial: Initial,
        dynamics: Dynamics,
        capacity: u32,
        work: &mut usize,
    ) -> Result<Initial, RenderError> {
        let request = Request {
            query,
            initial,
            dynamics,
        };
        self.sample_prepared(&request, Clock::new(query), capacity, work)
    }

    pub fn sample_prepared(
        &mut self,
        request: &Request,
        clock: Result<Clock, ClockError>,
        capacity: u32,
        work: &mut usize,
    ) -> Result<Initial, RenderError> {
        let clock = clock.map_err(ClockError::into_render)?;
        let birth = request.query.birth;
        let step_work = self.step_work();
        let plan = Plan::new(request, clock, self.cache.get(&birth), self.frame);
        let step_limit = MAX_FRAME_WORK.saturating_sub(*work) / step_work;
        let integrated = self.integrate(request, &Planned { plan, step_limit });
        self.commit(birth, capacity, work, integrated)
    }

    /// Work of one step of one particle once a pointer was seen.
    pub fn full_step_work(&self) -> usize {
        1 + self.vortices.len()
            + self
                .pointer
                .as_ref()
                .map_or(0, |pointer| pointer.attractions.len())
    }

    fn step_work(&self) -> usize {
        1 + self.vortices.len()
            + self
                .observed_pointer()
                .map_or(0, |pointer| pointer.attractions.len())
    }

    pub fn integrate_batch(
        &mut self,
        pending: &mut [PreparedSample],
        capacity: u32,
        work: usize,
        batch: &mut Batch,
        finish: impl Fn(&mut PendingSample, Initial) -> Result<Option<usize>, RenderError> + Sync,
    ) {
        let Batch {
            plans,
            step_prefix,
            outputs,
            ..
        } = batch;
        plans.clear();
        outputs.clear();
        let Some(first) = pending.first().map(PendingSample::admitted) else {
            return;
        };
        let step_work = self.step_work();
        let available_steps = MAX_FRAME_WORK.saturating_sub(work) / step_work;
        let mut remaining_steps = available_steps;
        let mut cache_len = self.cache.len();
        let mut cache = self.cache.range(first.request.query.birth..).peekable();
        let mut previous = None;
        for entry in pending.iter().map(PendingSample::admitted) {
            let request = &entry.request;
            let birth = request.query.birth;
            // The cursor only moves forward, and a repeat can see a committed track.
            if previous.is_some_and(|previous| birth <= previous) {
                break;
            }
            previous = Some(birth);
            while cache.next_if(|(key, _)| **key < birth).is_some() {}
            let cached = cache
                .next_if(|(key, _)| **key == birth)
                .map(|(_, track)| track);
            // Eviction can force later requests to replay using the current pointer.
            if cached.is_none() && cache_len >= capacity as usize {
                break;
            }
            cache_len += usize::from(cached.is_none());
            let Ok(clock) = entry.clock else {
                // The single-sample path reports this error after the prefix commits.
                break;
            };
            let plan = Plan::new(request, clock, cached, self.frame);
            let count = plan.step_count();
            let step_limit = count.min(remaining_steps as u128) as usize;
            remaining_steps -= step_limit;
            plans.push(Planned { plan, step_limit });
            // Reserve work in request order and stop at the first denied step.
            // Integration can still hit a motion error before that step.
            if (step_limit as u128) < count {
                break;
            }
        }

        let mut prefix = &mut pending[..plans.len()];
        let field = &*self;
        let solve = |(prepared, plan): (&mut PreparedSample, &Planned)| {
            let entry = PendingSample::admitted_mut(prepared);
            let Integrated { steps, result } = field.integrate(&entry.request, plan);
            Integrated {
                steps,
                result: result.map(|(track, motion)| (track, finish(entry, motion))),
            }
        };
        if (available_steps - remaining_steps) * step_work >= PARALLEL_MIN_STEPS
            && let Some(pool) = self.parallel_pool()
        {
            // Only aligned boundaries and the end can be queried by the planner.
            step_prefix.clear();
            step_prefix.push(0);
            let mut total = 0;
            for block in plans.chunks(frame_pool::CHUNK_ALIGNMENT) {
                total += block.iter().map(|plan| plan.step_limit).sum::<usize>();
                step_prefix.push(total);
            }
            outputs.resize_with(plans.len(), || None);
            let mut output = outputs.as_mut_slice();
            let ranges = chunk_ranges(plans.len(), pool.current_num_threads(), |end| {
                step_prefix[end.div_ceil(frame_pool::CHUNK_ALIGNMENT)]
            });
            let chunks = ranges.map(|range| -> BatchChunk<'_> {
                let samples = take_chunk(&mut prefix, range.len());
                let slots = take_chunk(&mut output, range.len());
                (samples, &plans[range], slots)
            });
            let timing = broadcast_chunks(
                pool,
                chunks,
                self.pool_timing.is_some(),
                |(samples, plans, slots)| {
                    for (input, slot) in samples.iter_mut().zip(plans).zip(slots) {
                        *slot = Some(solve(input));
                    }
                },
            );
            if let Some(total) = &mut self.pool_timing {
                total.add(timing);
            }
            #[cfg(test)]
            {
                self.parallel_requests += plans.len();
            }
        } else {
            outputs.extend(prefix.iter_mut().zip(plans.iter()).map(solve).map(Some));
        }
    }

    fn integrate(&self, request: &Request, planned: &Planned) -> Integrated<Initial> {
        let mut steps_left = planned.step_limit;
        let result = self.integrate_motion(request, planned.plan, &mut steps_left);
        Integrated {
            steps: planned.step_limit - steps_left,
            result,
        }
    }

    fn integrate_motion(
        &self,
        request: &Request,
        plan: Plan,
        steps_left: &mut usize,
    ) -> Result<(Track, Initial), IntegrationError> {
        let Plan { mut track, clock } = plan;
        let Clock {
            source_birth,
            grid,
            remainder,
        } = clock;
        let Dynamics {
            gravity,
            drag,
            speed,
            ref oscillation,
        } = request.dynamics;
        let oscillation = oscillation.as_ref();
        let before_movement = self
            .observed_pointer()
            .map(|pointer| &pointer.attractions[..pointer.before_movement_count])
            .filter(|attractions| !attractions.is_empty());
        let force_before = |position, age| {
            before_movement.map(|attractions| {
                let mut acceleration = [0.; 3];
                let position = Oscillation::visible(oscillation, position, age);
                PointerForces::add_acceleration(attractions, position, &mut acceleration);
                acceleration
            })
        };
        let time_coefficient = self.turbulence.as_ref().map(|field| field.time_coefficient);
        let mut charge_step = || -> Result<(), IntegrationError> {
            *steps_left = steps_left.checked_sub(1).ok_or(IntegrationError::Budget)?;
            Ok(())
        };
        while track.grid < grid {
            charge_step()?;
            let next = track.grid + 1;
            let time = time_coefficient.map_or(0., |coefficient| {
                turbulence::periodic_grid_time(source_birth, next, coefficient)
            });
            let start_age = track.grid as f64 / STEPS_PER_SECOND as f64;
            let end_age = next as f64 / STEPS_PER_SECOND as f64;
            let moved = step(
                track.motion,
                gravity,
                f64::from(drag),
                f64::from(speed),
                1. / 120.,
                |position| force_before(position, start_age),
                |position| {
                    self.acceleration(Oscillation::visible(oscillation, position, end_age), time)
                },
            )?;
            track.motion = moved;
            track.grid = next;
        }
        let mut output = track.motion;
        // The partial endpoint is never committed, so host cadence cannot perturb
        // the next complete grid state. Rational remainder retains sub-ns grid phase.
        if remainder != 0 {
            charge_step()?;
            let dt = remainder as f64 / 120_000_000_000.;
            let age = request.query.age;
            let at = source_birth
                .checked_add(age)
                .ok_or(IntegrationError::EndpointClock)?;
            let time = time_coefficient
                .map_or(0., |coefficient| turbulence::periodic_time(at, coefficient));
            let start_age = track.grid as f64 / STEPS_PER_SECOND as f64;
            let end_age = age.as_secs_f64();
            output = step(
                output,
                gravity,
                f64::from(drag),
                f64::from(speed),
                dt,
                |position| force_before(position, start_age),
                |position| {
                    self.acceleration(Oscillation::visible(oscillation, position, end_age), time)
                },
            )?;
        }
        Ok((track, output))
    }

    pub fn commit_batch(
        &mut self,
        pending: &[PreparedSample],
        capacity: u32,
        work: &mut usize,
        batch: &mut Batch,
        mut push: impl FnMut(&PendingSample, Option<usize>),
    ) -> Result<usize, (u64, RenderError)> {
        let Batch {
            outputs,
            new_tracks,
            ..
        } = batch;
        let prefix = outputs.len();
        if prefix == 0 {
            return Ok(0);
        }
        let step_work = self.step_work();
        let keeps_latest = self.follows_input();
        let committed = {
            let first_birth = PendingSample::admitted(&pending[0]).request.query.birth;
            let mut cache = self.cache.range_mut(first_birth..).peekable();
            pending
                .iter()
                .map(PendingSample::admitted)
                .zip(outputs.drain(..))
                .try_for_each(|(entry, integrated)| {
                    let integrated = integrated.expect("integration fills every planned slot");
                    let birth = entry.request.query.birth;
                    let at_birth = |error| (birth, error);
                    let (track, page) = integrated.charge(work, step_work).map_err(at_birth)?;
                    while cache.next_if(|(key, _)| **key < birth).is_some() {}
                    if let Some((_, cached)) = cache.next_if(|(key, _)| **key == birth) {
                        Self::update_track(cached, track, keeps_latest);
                    } else {
                        new_tracks.push((birth, track));
                    }
                    push(entry, page.map_err(at_birth)?);
                    Ok(())
                })
        };
        // The failing finish still commits its track, just like a single sample.
        for (birth, track) in new_tracks.drain(..) {
            debug_assert!(
                self.cache.len() < capacity as usize,
                "batch prefix must fit without eviction"
            );
            self.cache.insert(birth, track);
        }
        committed.map(|()| prefix)
    }

    fn commit(
        &mut self,
        birth: u64,
        capacity: u32,
        work: &mut usize,
        integrated: Integrated<Initial>,
    ) -> Result<Initial, RenderError> {
        let step_work = self.step_work();
        let keeps_latest = self.follows_input();
        let (track, output) = integrated.charge(work, step_work)?;
        if let Some(cached) = self.cache.get_mut(&birth) {
            Self::update_track(cached, track, keeps_latest);
        } else {
            if self.cache.len() >= capacity as usize {
                // Expired tracks can have higher IDs than living ones.
                let frame = self.frame;
                self.cache.retain(|_, track| track.frame == frame);
                if self.cache.len() >= capacity as usize {
                    self.cache.pop_first();
                }
            }
            self.cache.insert(birth, track);
        }
        Ok(output)
    }

    /// Whether the pointer or the sound acts here: their past is not replayed.
    fn follows_input(&self) -> bool {
        self.observed_pointer().is_some()
            || self
                .turbulence
                .as_ref()
                .is_some_and(|field| field.settings.audio.is_some())
            || self
                .vortices
                .iter()
                .any(|vortex| vortex.settings.audio.is_some())
    }

    fn update_track(cached: &mut Track, track: Track, keeps_latest: bool) {
        // A historical sample must keep the latest grid state.
        if keeps_latest
            && cached.born == track.born
            && cached.source_origin == track.source_origin
            && cached.grid > track.grid
        {
            cached.frame = track.frame;
        } else {
            *cached = track;
        }
    }
}
fn finite(value: Initial) -> Result<(), IntegrationError> {
    if value
        .position
        .into_iter()
        .chain(value.velocity)
        .all(|v| v.is_finite() && v.abs() <= f64::from(f32::MAX))
    {
        Ok(())
    } else {
        Err(IntegrationError::NonFinite)
    }
}
fn step(
    mut state: Initial,
    gravity: [f64; 3],
    drag: f64,
    speed: f64,
    dt: f64,
    force_before: impl FnOnce([f64; 3]) -> Option<[f64; 3]>,
    force_after: impl FnOnce([f64; 3]) -> [f64; 3],
) -> Result<Initial, IntegrationError> {
    // Velocity in the track is unscaled. Movement and the output velocity
    // apply the system's speed, so both kicks must stay in the same units.
    if let Some(force) = force_before(state.position) {
        for (velocity, acceleration) in state.velocity.iter_mut().zip(force) {
            *velocity += acceleration * dt;
        }
    }
    let mut moved = movement(state, gravity, drag, speed, dt);
    for (velocity, acceleration) in moved.velocity.iter_mut().zip(force_after(moved.position)) {
        *velocity += acceleration * dt;
    }
    finite(moved)?;
    Ok(moved)
}
fn movement(state: Initial, gravity: [f64; 3], drag: f64, speed: f64, dt: f64) -> Initial {
    // Same continuous gravity/drag law as legacy motion, integrated from the
    // current fixed-grid state; no frame-dependent Euler gravity approximation.
    let z = drag * dt;
    let first = if z == 0. { dt } else { dt * -(-z).exp_m1() / z };
    let second = if z.abs() < 0.001 {
        dt * dt
            * (0.5
                + z * (-1. / 6. + z * (1. / 24. + z * (-1. / 120. + z * (1. / 720. - z / 5040.)))))
    } else {
        (dt - first) / drag
    };
    Initial {
        position: std::array::from_fn(|axis| {
            state.position[axis] + speed * (state.velocity[axis] * first + gravity[axis] * second)
        }),
        velocity: std::array::from_fn(|axis| {
            state.velocity[axis] * (-z).exp() + gravity[axis] * first
        }),
    }
}

#[cfg(test)]
#[path = "pointer_attract_tests.rs"]
mod pointer_attract_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn turbulent(settings: ParticleTurbulence) -> Field {
        let mut system = crate::particles::tests::system();
        system.turbulence = Some(settings);
        Field::for_system(&system, SEED).unwrap().unwrap()
    }
    fn settings() -> wlr_content::ParticleTurbulence {
        wlr_content::ParticleTurbulence {
            speed: [1.; 2],
            phase: [0.; 2],
            scale: 0.5,
            time_scale: 0.,
            mask: [1.; 3],
            audio: None,
        }
    }
    fn zero() -> Initial {
        Initial {
            position: [0.; 3],
            velocity: [0.; 3],
        }
    }
    #[test]
    fn movement_then_force_speed_once_and_actual_approximate_kernel_have_independent_literals() {
        for speed in [1., 2.] {
            let advance = |state| {
                step(
                    state,
                    [0.; 3],
                    0.,
                    speed,
                    1. / 120.,
                    |_| None,
                    |_| [120., 0., 0.],
                )
                .unwrap()
            };
            let first = advance(zero());
            assert_eq!(first.position, [0.; 3]);
            assert_eq!(first.velocity, [1., 0., 0.]);
            let second = advance(first);
            assert_eq!(second.position, [speed / 120., 0., 0.]);
            assert_eq!(second.velocity, [2., 0., 0.]);
        }
        let field = Turbulence::new(settings(), SEED);
        let force = field.acceleration([0.25, 0.5, 0.75], 0.);
        // Analytic curl of the noise0.9 kernel; the independent central-difference
        // reference is checked in `analytic_curl_matches_central_difference_reference`.
        // Continuous zero phase is NOT line mode.
        let reference: [f64; 3] = [
            0.496_781_320_177_823_45,
            1.279_691_020_660_052,
            0.011_686_358_414_444_542,
        ];
        let norm = reference.into_iter().map(|v| v * v).sum::<f64>().sqrt();
        for (actual, expected) in force.into_iter().zip(reference.map(|v| v / norm)) {
            assert!((actual - expected).abs() < 1e-8);
        }
        let mut scaled = settings();
        scaled.time_scale = 0.5;
        let scaled = Turbulence::new(scaled, SEED);
        let time =
            turbulence::periodic_grid_time(Duration::from_secs(256), 0, scaled.time_coefficient);
        for (actual, expected) in scaled
            .acceleration([-127.75, 0.5, 0.75], time)
            .into_iter()
            .zip(reference.map(|v| v / norm))
        {
            assert!((actual - expected).abs() < 1e-8);
        }
        assert_eq!(
            turbulence::periodic_grid_time(Duration::from_secs(256), 0, 0.5),
            128.
        );
        let late = Duration::new(100_000_000, 1);
        assert!((turbulence::periodic_grid_time(late, 120, 1_000_000.) - 64.001).abs() < 1e-12);
    }
    #[test]
    fn cached_grid_is_host_cadence_seek_and_exact_source_birth_independent_with_typed_budget() {
        let initial = Initial {
            position: [0.25, 0.5, 0.75],
            velocity: [1., -2., 0.5],
        };
        let mut config = settings();
        config.time_scale = 0.1;
        config.phase = [0.1, 0.8];
        config.speed = [10., 20.];
        let born = Duration::new(100_000_000, 1);
        let sample = |field: &mut Field, age: Duration, work: &mut usize| {
            field.sample(
                Query {
                    birth: 7,
                    born: Duration::ZERO,
                    source_origin: born,
                    age,
                },
                initial,
                Dynamics {
                    gravity: [0., -1., 0.],
                    drag: 0.5,
                    speed: 2.,
                    oscillation: None,
                },
                1,
                work,
            )
        };
        let mut direct = turbulent(config);
        let mut partitioned = turbulent(config);
        let expected = sample(&mut direct, Duration::from_secs(1), &mut 0).unwrap();
        for millis in [1, 8, 9, 17, 31, 333, 501, 999] {
            sample(&mut partitioned, Duration::from_millis(millis), &mut 0).unwrap();
        }
        let actual = sample(&mut partitioned, Duration::from_secs(1), &mut 0).unwrap();
        assert_eq!(actual.position, expected.position);
        assert_eq!(actual.velocity, expected.velocity);
        sample(&mut partitioned, Duration::from_millis(125), &mut 0).unwrap();
        let replay = sample(&mut partitioned, Duration::from_secs(1), &mut 0).unwrap();
        assert_eq!(replay.position, expected.position);
        assert_eq!(replay.velocity, expected.velocity);
        let mut work = super::super::MAX_FRAME_WORK;
        let mut empty = turbulent(config);
        assert!(
            matches!(sample(&mut empty,Duration::from_millis(10),&mut work),Err(RenderError::Input(message)) if message.starts_with("particle frame work exceeds"))
        );
        assert!(empty.cache.is_empty());
        let mut shifted = turbulent(config);
        let wrong = shifted
            .sample(
                Query {
                    birth: 7,
                    born: Duration::ZERO,
                    source_origin: born + Duration::from_secs(1),
                    age: Duration::from_secs(1),
                },
                initial,
                Dynamics {
                    gravity: [0., -1., 0.],
                    drag: 0.5,
                    speed: 2.,
                    oscillation: None,
                },
                1,
                &mut 0,
            )
            .unwrap();
        assert_ne!(wrong.position, expected.position);
    }
    #[test]
    fn actual_sampler_cadence_and_exact_death_endpoint_use_stored_source_time() {
        let mut system = crate::particles::tests::system();
        system.perspective = false;
        system.lifetime = [0.6; 2];
        system.emission_burst = Some(1);
        system.rate = 0.;
        system.start_time = 0.;
        system.max_count = 1;
        system.fade_in = 0.;
        system.fade_out = 1.;
        system.velocity_min = [1., 2., 0.];
        system.velocity_max = system.velocity_min;
        let mut field = settings();
        field.time_scale = 0.1;
        field.speed = [10., 20.];
        field.phase = [0.1, 0.8];
        system.turbulence = Some(field);
        let mut coarse = Simulation::new(&system, SEED).unwrap();
        let mut fine = Simulation::new(&system, SEED).unwrap();
        let source = Duration::new(100_000_000, 1);
        coarse.source_origin = source;
        fine.source_origin = source;
        let target = Duration::from_millis(500);
        let baseline = coarse.snapshot(target).unwrap();
        for millis in [1, 9, 47, 121, 300, 499] {
            fine.snapshot(Duration::from_millis(millis)).unwrap();
        }
        assert_eq!(fine.snapshot(target).unwrap(), baseline);
        fine.snapshot(Duration::from_millis(125)).unwrap();
        assert_eq!(fine.snapshot(target).unwrap(), baseline);
        // At600000000ns f32 visibility is already false; exact natural expiry
        // remains24ns later. The endpoint sampler must integrate, never use origin.
        assert!(
            fine.snapshot(Duration::from_millis(600))
                .unwrap()
                .is_empty()
        );
        assert!(!fine.burst_finished);
        let expiry = Duration::from_secs_f32(0.6);
        let a = coarse
            .sample_state(1, Duration::ZERO, expiry, false, &mut 0)
            .unwrap()
            .unwrap();
        let b = fine
            .sample_state(1, Duration::ZERO, expiry, false, &mut 0)
            .unwrap()
            .unwrap();
        assert_eq!(a, b);
        assert_ne!(a.position_size[..3], [0.; 3]);
        system.turbulence = None;
        let mut legacy = Simulation::new(&system, SEED).unwrap();
        assert_eq!(
            legacy.snapshot(target).unwrap(),
            vec![legacy.particle_at(1, Duration::ZERO, 0.5).unwrap()]
        );
    }
}

#[cfg(test)]
#[path = "vortex_tests.rs"]
mod vortex_tests;
