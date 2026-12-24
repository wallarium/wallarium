//! What a particle draws at its birth. Every draw has its place in the particle's
//! own random stream: a new one goes to the end or gets a stream of its own.
use super::{
    Random,
    law::{Births, Motion, Sway, Wave},
    math::{column, put},
    noise::Noise,
    random_for_birth,
    schedule::Lifetime,
    turbulence,
    worldspace::{self, Matrix},
};
use std::{f32::consts::TAU, time::Duration};
use wlr_content::{
    ParticleAlpha, ParticleAngularMotion, ParticleEmitterShape, ParticleSequence, ParticleSystem,
};

/// Independent stream of the sphere emitter's radial speed draw.
const EMITTER_SPEED_DOMAIN: u64 = 0x3c6e_f372_fe94_f82b;
const RANDOM_FRAME_DOMAIN: u64 = 0xa54f_f53a_5f1d_36f1;

/// One particle as it was born.
#[derive(Debug, Clone, Copy)]
pub(super) struct Birth {
    pub lifetime: f32,
    pub position: [f32; 3],
    pub velocity: [f32; 3],
    pub size: f32,
    pub color: [f32; 3],
    pub alpha: f32,
    pub sway_frequency: [f32; 3],
    pub sway_phase: [f32; 3],
    pub sway_arms: [[f32; 3]; 3],
    pub angle: [f32; 3],
    pub spin: [f32; 3],
    /// Frequency and phase.
    pub alpha_wave: [f32; 2],
    pub size_wave: [f32; 2],
    pub field_time: f32,
    /// Where in the atlas a system with `randomframe` takes its frame, in [0, 1).
    pub frame: f32,
}

/// Where and when a particle is born, apart from its own draws.
#[derive(Debug, Clone, Copy)]
pub(super) struct Birthplace<'a> {
    pub seed: u64,
    /// Start of the system on the clock of the noise fields.
    pub origin: Duration,
    /// Model a worldspace particle keeps from its birth.
    pub basis: Option<&'a Matrix>,
    /// Lattice units per second of the system's turbulence.
    pub field_rate: f32,
}

/// The initializers of one system.
#[derive(Debug)]
pub(super) struct Initializers {
    perspective: bool,
    lifetime: Lifetime,
    emitter_origin: [f32; 3],
    emitter_shape: ParticleEmitterShape,
    emitter_speed: [f32; 2],
    directions: [f32; 3],
    sign: [f32; 3],
    sequence: Option<ParticleSequence>,
    size: [f32; 2],
    size_exponent: f32,
    size_multiplier: f32,
    velocity: [[f32; 2]; 3],
    turbulent_velocity: Option<turbulence::Field>,
    color: [[f32; 2]; 3],
    color_multiplier: [f32; 3],
    alpha: Option<ParticleAlpha>,
    alpha_multiplier: f32,
    alpha_wave: Option<[[f32; 2]; 2]>,
    size_wave: Option<[[f32; 2]; 2]>,
    speed: f32,
    rotation: [[f32; 2]; 3],
    angular_motion: Option<ParticleAngularMotion>,
    sway_frequency: [f32; 2],
    sway_phase: [f32; 2],
    sway_scale: [f32; 2],
    sway_mask: [f32; 3],
}

fn pairs(low: [f32; 3], high: [f32; 3]) -> [[f32; 2]; 3] {
    std::array::from_fn(|axis| [low[axis], high[axis]])
}

impl Initializers {
    pub fn new(system: &ParticleSystem) -> Self {
        Self {
            perspective: system.perspective,
            lifetime: Lifetime {
                range: system.lifetime,
                exponent: system.lifetime_exponent,
            },
            emitter_origin: system.emitter_origin,
            emitter_shape: system.emitter_shape,
            emitter_speed: system.emitter_speed,
            directions: system.directions,
            sign: system.sign,
            sequence: system.sequence,
            size: system.size,
            size_exponent: system.size_exponent,
            size_multiplier: system.size_multiplier,
            velocity: pairs(system.velocity_min, system.velocity_max),
            turbulent_velocity: system.turbulent_velocity.map(turbulence::Field::new),
            color: pairs(system.color_min, system.color_max),
            color_multiplier: system.color_multiplier,
            alpha: system.alpha,
            alpha_multiplier: system.alpha_multiplier,
            alpha_wave: system
                .alpha_oscillation
                .map(|wave| [wave.frequency, wave.phase]),
            size_wave: system
                .size_oscillation
                .map(|wave| [wave.frequency, wave.phase]),
            speed: system.speed,
            rotation: pairs(system.rotation_min, system.rotation_max),
            angular_motion: system.angular_motion,
            sway_frequency: system.oscillation_frequency,
            sway_phase: system.oscillation_phase,
            sway_scale: system.oscillation_scale,
            sway_mask: system.oscillation_mask,
        }
    }

    pub fn draw(&self, noise: &Noise, birth: u64, born: Duration, at: Birthplace<'_>) -> Birth {
        let mut rng = random_for_birth(at.seed, birth);
        let source_born = at.origin.saturating_add(born);
        let lifetime = self.lifetime.draw(&mut rng);
        let (position, radial) = self.place(birth, at.seed, &mut rng);
        let size = if self.size_exponent == 1. {
            // Keeps the sampling of unordered endpoints.
            rng.range(self.size)
        } else {
            super::biased_size(self.size, self.size_exponent, rng.unit())
        } * self.size_multiplier
            * 0.5;
        // One draw picks a point between both colours for all channels: a range of
        // greys stays grey (decision `particles/colorrandom-one-draw`).
        let tint = rng.unit();
        let mut velocity = [0.; 3];
        let mut color = [0.; 3];
        let mut sway_frequency = [0.; 3];
        let mut sway_phase = [0.; 3];
        let mut swing = [0.; 3];
        for axis in 0..3 {
            velocity[axis] = rng.range(self.velocity[axis]) * mirror(axis);
            let [from, to] = self.color[axis];
            color[axis] = (from + (to - from) * tint) * self.color_multiplier[axis];
            sway_frequency[axis] = rng.range(self.sway_frequency);
            swing[axis] = rng.range(self.sway_scale) * self.sway_mask[axis] * self.speed;
            sway_phase[axis] = turn(rng.range([self.sway_phase[0], self.sway_phase[1] + TAU]));
        }
        let angle = if self.rotation == [[0.; 2]; 3] {
            [0.; 3]
        } else {
            self.rotation.map(|range| rng.range(range) * self.speed)
        };
        let spin = self.angular_motion.map_or([0.; 3], |motion| {
            pairs(motion.velocity_min, motion.velocity_max).map(|range| rng.range(range))
        });
        let alpha = self
            .alpha
            .map_or(1., |alpha| super::biased_alpha(alpha, rng.unit()))
            * self.alpha_multiplier;
        let wave = |rng: &mut Random, wave: Option<[[f32; 2]; 2]>| {
            wave.map_or([0.; 2], |[frequency, phase]| {
                [rng.range(frequency), turn(rng.range(phase))]
            })
        };
        let alpha_wave = wave(&mut rng, self.alpha_wave);
        let blown = self.turbulent_velocity.as_ref().map(|field| {
            let speed = rng.range(field.settings.speed);
            let phase = rng.range(field.settings.phase);
            field.velocity(noise, position, source_born, phase, speed, self.perspective)
        });
        let size_wave = wave(&mut rng, self.size_wave);
        for extra in [radial, blown].into_iter().flatten() {
            for (velocity, extra) in velocity.iter_mut().zip(extra) {
                *velocity += extra;
            }
        }
        let mut sway_arms: [[f32; 3]; 3] =
            std::array::from_fn(|arm| std::array::from_fn(|axis| swing[arm] * unit(arm, axis)));
        let (mut position, mut velocity) = (position, velocity);
        if let Some(basis) = at.basis {
            position = worldspace::point(basis, position);
            velocity = worldspace::vector(basis, velocity);
            sway_arms = sway_arms.map(|arm| worldspace::vector(basis, arm));
        }
        Birth {
            lifetime,
            position,
            velocity,
            size,
            color,
            alpha,
            sway_frequency,
            sway_phase,
            sway_arms,
            angle,
            spin,
            alpha_wave,
            size_wave,
            field_time: turbulence::periodic_time(source_born, at.field_rate) as f32,
            frame: random_for_birth(at.seed ^ RANDOM_FRAME_DOMAIN, birth).unit(),
        }
    }

    /// The spawn point in the axes of the emitter, and the velocity away from its
    /// centre.
    fn place(&self, birth: u64, seed: u64, rng: &mut Random) -> ([f32; 3], Option<[f32; 3]>) {
        let mut position = match self.emitter_shape {
            ParticleEmitterShape::Sphere { distance } => {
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
                super::box_position(distance_min, distance_max, samples)
            }
        };
        for (axis, value) in position.iter_mut().enumerate() {
            *value *= self.directions[axis];
            if self.sign[axis] != 0.0 {
                *value = value.abs() * self.sign[axis];
            }
        }
        let radial = self.radial_velocity(birth, seed, position);
        for (axis, value) in position.iter_mut().enumerate() {
            *value += self.emitter_origin[axis] * mirror(axis);
        }
        if let Some(sequence) = self.sequence {
            // The n-th birth takes its step between the two points.
            let t = sequence.fraction(birth.saturating_sub(1));
            position = std::array::from_fn(|axis| {
                (sequence.start[axis] + (sequence.end[axis] - sequence.start[axis]) * t)
                    * mirror(axis)
            });
        }
        (position, radial)
    }

    /// Emitter speed points away from the centre along the scaled and folded
    /// offset (upstream: +Y without one).
    fn radial_velocity(&self, birth: u64, seed: u64, offset: [f32; 3]) -> Option<[f32; 3]> {
        if self.emitter_speed == [0.; 2] {
            return None;
        }
        let speed = random_for_birth(seed ^ EMITTER_SPEED_DOMAIN, birth).range(self.emitter_speed);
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
}

/// Simulation positions and velocities mirror the authored Y.
fn mirror(axis: usize) -> f32 {
    if axis == 1 { -1. } else { 1. }
}

fn unit(arm: usize, axis: usize) -> f32 {
    f32::from(u8::from(arm == axis))
}

/// The same angle within one turn, where a later sum keeps its digits.
fn turn(angle: f32) -> f32 {
    f64::from(angle).rem_euclid(std::f64::consts::TAU) as f32
}

impl<const N: usize> Births<N> {
    pub const EMPTY: Self = Self {
        lifetime: [1.; N],
        start: Motion::ZERO,
        size: [0.; N],
        color: [[0.; N]; 3],
        alpha: [0.; N],
        sway: Sway {
            frequency: [[0.; N]; 3],
            phase: [[0.; N]; 3],
            arms: [[[0.; N]; 3]; 3],
        },
        angle: [[0.; N]; 3],
        spin: [[0.; N]; 3],
        alpha_wave: Wave {
            frequency: [0.; N],
            phase: [0.; N],
        },
        size_wave: Wave {
            frequency: [0.; N],
            phase: [0.; N],
        },
        field_time: [0.; N],
    };

    pub fn set(&mut self, lane: usize, birth: &Birth) {
        self.lifetime[lane] = birth.lifetime;
        put(&mut self.start.position, lane, birth.position);
        put(&mut self.start.velocity, lane, birth.velocity);
        self.size[lane] = birth.size;
        put(&mut self.color, lane, birth.color);
        self.alpha[lane] = birth.alpha;
        put(&mut self.sway.frequency, lane, birth.sway_frequency);
        put(&mut self.sway.phase, lane, birth.sway_phase);
        for (arm, value) in self.sway.arms.iter_mut().zip(birth.sway_arms) {
            put(arm, lane, value);
        }
        put(&mut self.angle, lane, birth.angle);
        put(&mut self.spin, lane, birth.spin);
        let waves = [
            (&mut self.alpha_wave, birth.alpha_wave),
            (&mut self.size_wave, birth.size_wave),
        ];
        for (wave, [frequency, phase]) in waves {
            wave.frequency[lane] = frequency;
            wave.phase[lane] = phase;
        }
        self.field_time[lane] = birth.field_time;
    }

    /// The birth of one cell. `frame` is kept beside the laws, which do not read it.
    pub fn get(&self, lane: usize, frame: f32) -> Birth {
        let wave = |wave: &Wave<N>| [wave.frequency[lane], wave.phase[lane]];
        Birth {
            lifetime: self.lifetime[lane],
            position: column(&self.start.position, lane),
            velocity: column(&self.start.velocity, lane),
            size: self.size[lane],
            color: column(&self.color, lane),
            alpha: self.alpha[lane],
            sway_frequency: column(&self.sway.frequency, lane),
            sway_phase: column(&self.sway.phase, lane),
            sway_arms: self.sway.arms.each_ref().map(|arm| column(arm, lane)),
            angle: column(&self.angle, lane),
            spin: column(&self.spin, lane),
            alpha_wave: wave(&self.alpha_wave),
            size_wave: wave(&self.size_wave),
            field_time: self.field_time[lane],
            frame,
        }
    }
}

#[cfg(test)]
#[path = "birth_tests.rs"]
mod tests;
