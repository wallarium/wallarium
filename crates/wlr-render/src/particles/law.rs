//! What a particle does at any age: pure functions of what it drew at birth, of
//! the operators of its system and of the forces of the moment. Nothing here
//! knows of frames, storage or schedules.
//!
//! Every law is a function of one particle; a block of `N` goes through it in a
//! loop that the compiler turns into SIMD code.
use super::{
    math::{Row, Row3, column, cross, dot, exp, floor, put, select, sin_cos},
    noise::Noise,
};
use std::f32::consts::{PI, TAU};
use wlr_content::{ParticleAlphaComposition, ParticleSystem};

/// Forces act at whole steps of a particle's own age.
pub(super) const STEPS_PER_SECOND: u32 = 120;
const STEP: f32 = 1. / STEPS_PER_SECOND as f32;
/// Closer to the axis of a vortex or to a point of attraction than this there is
/// no direction to push in.
const NO_DIRECTION: f32 = 0.001;

/// Position, and velocity before the `speed` of the system.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Motion<const N: usize> {
    pub position: Row3<N>,
    pub velocity: Row3<N>,
}

/// `oscillateposition`: every axis of the emitter swings along its arm.
#[derive(Debug, Clone, Copy)]
pub(super) struct Sway<const N: usize> {
    pub frequency: Row3<N>,
    pub phase: Row3<N>,
    pub arms: [Row3<N>; 3],
}

/// Draws of an operator that waves over a lifetime.
#[derive(Debug, Clone, Copy)]
pub(super) struct Wave<const N: usize> {
    pub frequency: Row<N>,
    pub phase: Row<N>,
}

/// Particles as they were born. A system leaves what none of its operators reads
/// at zero.
#[derive(Debug, Clone, Copy)]
pub(super) struct Births<const N: usize> {
    pub lifetime: Row<N>,
    pub start: Motion<N>,
    pub size: Row<N>,
    pub color: Row3<N>,
    pub alpha: Row<N>,
    pub sway: Sway<N>,
    pub angle: Row3<N>,
    pub spin: Row3<N>,
    pub alpha_wave: Wave<N>,
    pub size_wave: Wave<N>,
    /// Time of the turbulence field at birth.
    pub field_time: Row<N>,
}

/// Particles on the grid of their steps.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Track<const N: usize> {
    pub motion: Motion<N>,
    /// What pushed after the last step.
    pub force: Row3<N>,
    pub step: [u32; N],
}

/// Ages in seconds, also as whole steps and the seconds left.
#[derive(Debug, Clone, Copy)]
pub(super) struct Ages<const N: usize> {
    pub age: Row<N>,
    pub step: [u32; N],
    pub rest: Row<N>,
}

/// Particles as they are drawn.
#[derive(Debug, Clone, Copy)]
pub(super) struct Poses<const N: usize> {
    pub position: Row3<N>,
    pub velocity: Row3<N>,
    pub size: Row<N>,
    pub color: Row3<N>,
    pub alpha: Row<N>,
    pub angle: Row3<N>,
}

impl<const N: usize> Motion<N> {
    pub const ZERO: Self = Self {
        position: [[0.; N]; 3],
        velocity: [[0.; N]; 3],
    };

    #[inline(always)]
    fn kick(&mut self, force: &Row3<N>, time: &Row<N>) {
        for (velocity, force) in self.velocity.iter_mut().zip(force) {
            for i in 0..N {
                velocity[i] += force[i] * time[i];
            }
        }
    }
}

impl<const N: usize> Poses<N> {
    pub const ZERO: Self = Self {
        position: [[0.; N]; 3],
        velocity: [[0.; N]; 3],
        size: [0.; N],
        color: [[0.; N]; 3],
        alpha: [0.; N],
        angle: [[0.; N]; 3],
    };
}

/// A value that goes from one end to the other over a part of the lifetime.
#[derive(Debug, Clone, Copy)]
struct Ramp {
    time: [f32; 2],
    value: [f32; 2],
}

impl Ramp {
    #[inline(always)]
    fn at(self, life: f32) -> f32 {
        let ([start, end], [from, to]) = (self.time, self.value);
        // Never taken for a ramp without length.
        let between = from + (to - from) * ((life - start) / (end - start));
        let value = select(life >= end, to, between);
        select(life <= start, from, value)
    }
}

/// How drag and a constant force act over a span of time.
#[derive(Debug, Clone, Copy)]
struct Span {
    /// Part of the velocity that is left.
    keep: f32,
    /// Seconds the velocity counts for the position, and a force for the velocity.
    first: f32,
    /// Seconds squared a force counts for the position.
    second: f32,
}

impl Span {
    #[inline(always)]
    fn new(drag: f32, time: f32) -> Self {
        if drag == 0. {
            return Self {
                keep: 1.,
                first: time,
                second: time * time * 0.5,
            };
        }
        let z = time * drag;
        // The closed forms lose their digits where drag hardly acts.
        let weak_first = time
            * (1.
                + z * (-1. / 2.
                    + z * (1. / 6.
                        + z * (-1. / 24.
                            + z * (1. / 120.
                                + z * (-1. / 720. + z * (1. / 5040. - z / 40320.)))))));
        let weak_second = time
            * time
            * (1. / 2.
                + z * (-1. / 6.
                    + z * (1. / 24.
                        + z * (-1. / 120.
                            + z * (1. / 720.
                                + z * (-1. / 5040. + z * (1. / 40320. - z / 362_880.)))))));
        let weak = z.abs() < 0.5;
        let keep = exp(-z);
        let first = select(weak, weak_first, (1. - keep) / drag);
        Self {
            keep: select(weak, 1. - weak_first * drag, keep),
            first,
            second: select(weak, weak_second, (time - first) / drag),
        }
    }
}

/// `turbulence` of one frame.
#[derive(Debug, Clone, Copy)]
pub(super) struct Turbulence {
    /// Lattice units per unit of length.
    pub scale: f32,
    /// Lattice units per second.
    pub rate: f32,
    /// Shift of the whole system along X.
    pub phase: f32,
    pub strength: [f32; 3],
}

impl Turbulence {
    #[inline(always)]
    fn push(&self, noise: &Noise, at: [f32; 3], field_time: f32) -> [f32; 3] {
        let along = at[0] * self.scale + (field_time + self.phase);
        let curl = noise.curl([along, at[1] * self.scale, at[2] * self.scale]);
        let length = dot(curl, curl).sqrt();
        let share = select(length > 0., 1. / length, 0.);
        [
            curl[0] * share * self.strength[0],
            curl[1] * share * self.strength[1],
            curl[2] * share * self.strength[2],
        ]
    }
}

/// `vortex` of one frame, in simulation axes.
#[derive(Debug, Clone, Copy)]
pub(super) struct Vortex {
    pub center: [f32; 3],
    /// Unit length, or zero if the model flattens it.
    pub axis: [f32; 3],
    /// Measure the distance from the axis instead of from the centre.
    pub infinite_axis: bool,
    pub distance: [f32; 2],
    /// Signed by the turning sense, scaled by the sound.
    pub speed: [f32; 2],
}

impl Vortex {
    #[inline(always)]
    fn push(&self, at: [f32; 3]) -> [f32; 3] {
        let axis = self.axis;
        let radial = [
            at[0] - self.center[0],
            at[1] - self.center[1],
            at[2] - self.center[2],
        ];
        let along = select(self.infinite_axis, dot(radial, axis), 0.);
        let radial = [
            radial[0] - axis[0] * along,
            radial[1] - axis[1] * along,
            radial[2] - axis[2] * along,
        ];
        let tangent = cross(axis, radial);
        let length = dot(tangent, tangent).sqrt();
        let speed = Ramp {
            time: self.distance,
            value: self.speed,
        }
        .at(dot(radial, radial).sqrt());
        let share = select(length > NO_DIRECTION, speed / length, 0.);
        [tangent[0] * share, tangent[1] * share, tangent[2] * share]
    }
}

/// `controlpointattract` of one frame: the push fades from the centre to nothing
/// at `radius`.
#[derive(Debug, Clone, Copy)]
pub(super) struct Attraction {
    pub center: [f32; 3],
    pub radius: f32,
    pub scale: f32,
}

impl Attraction {
    #[inline(always)]
    fn push(&self, at: [f32; 3]) -> [f32; 3] {
        let way = [
            self.center[0] - at[0],
            self.center[1] - at[1],
            self.center[2] - at[2],
        ];
        let distance = dot(way, way).sqrt();
        let strength = self.scale * (1. - distance / self.radius);
        let share = select(distance > NO_DIRECTION, strength / distance, 0.);
        let share = select(distance < self.radius, share, 0.);
        [way[0] * share, way[1] * share, way[2] * share]
    }
}

/// Everything that pushes the particles of a system in this frame. Operators
/// that do not act now are left out.
#[derive(Debug, Default)]
pub(super) struct Forces {
    pub turbulence: Option<Turbulence>,
    pub vortices: Vec<Vortex>,
    /// Attractions authored before the movement operator act before the move.
    pub before: Vec<Attraction>,
    pub after: Vec<Attraction>,
}

impl Forces {
    /// Operators that act now, the turbulence among them.
    pub fn count(&self) -> usize {
        usize::from(self.turbulence.is_some())
            + self.vortices.len()
            + self.before.len()
            + self.after.len()
    }

    fn before<const N: usize>(&self, at: &Row3<N>) -> Row3<N> {
        let mut force = [[0.; N]; 3];
        attract(&self.before, at, &mut force);
        force
    }

    fn after<const N: usize>(&self, noise: &Noise, at: &Row3<N>, field_time: &Row<N>) -> Row3<N> {
        let mut force = [[0.; N]; 3];
        if let Some(turbulence) = self.turbulence {
            for (i, &field_time) in field_time.iter().enumerate() {
                let push = turbulence.push(noise, column(at, i), field_time);
                put(&mut force, i, push);
            }
        }
        attract(&self.after, at, &mut force);
        for vortex in &self.vortices {
            for i in 0..N {
                add(&mut force, i, vortex.push(column(at, i)));
            }
        }
        force
    }
}

fn attract<const N: usize>(attractions: &[Attraction], at: &Row3<N>, force: &mut Row3<N>) {
    for attraction in attractions {
        for i in 0..N {
            add(force, i, attraction.push(column(at, i)));
        }
    }
}

#[inline(always)]
fn add<const N: usize>(rows: &mut Row3<N>, at: usize, value: [f32; 3]) {
    rows[0][at] += value[0];
    rows[1][at] += value[1];
    rows[2][at] += value[2];
}

/// `angularmovement`.
#[derive(Debug, Clone, Copy)]
struct Spin {
    acceleration: [f32; 3],
    drag: f32,
}

/// The operators of one system that act on every particle alike.
#[derive(Debug)]
pub(super) struct Law {
    speed: f32,
    /// In simulation axes.
    gravity: [f32; 3],
    drag: f32,
    sways: bool,
    size: Option<Ramp>,
    size_wave: Option<[f32; 2]>,
    color: Option<[Ramp; 3]>,
    fade_in: f32,
    fade_out: f32,
    alpha: Option<Ramp>,
    alpha_wave: Option<[f32; 2]>,
    spin: Option<Spin>,
    /// Trails stretch along the velocity; other sprites do not need it.
    trail: bool,
    noise: Noise,
}

impl Law {
    pub fn new(system: &ParticleSystem) -> Self {
        let [x, y, z] = system.gravity;
        // An operator authored after the wave sets alpha anew and hides it.
        let waves = matches!(
            system.alpha_composition,
            ParticleAlphaComposition::FadeThenOscillation
                | ParticleAlphaComposition::ChangeThenOscillation
        );
        Self {
            speed: system.speed,
            // Simulation positions mirror the authored Y.
            gravity: [x, -y, z],
            drag: system.linear_drag,
            sways: system.oscillation_scale != [0.; 2],
            // Each of them sets the size of birth anew, so the last one holds.
            size: system.size_changes.last().map(|change| Ramp {
                time: [change.start_time, change.end_time],
                value: [change.start_value, change.end_value],
            }),
            size_wave: system.size_oscillation.map(|wave| wave.scale),
            color: system.color_change.map(|change| {
                std::array::from_fn(|channel| Ramp {
                    time: [change.start_time, change.end_time],
                    value: [change.start_value[channel], change.end_value[channel]],
                })
            }),
            fade_in: system.fade_in,
            fade_out: system.fade_out,
            alpha: system.alpha_change.map(|change| Ramp {
                time: change.time,
                value: change.value,
            }),
            alpha_wave: system
                .alpha_oscillation
                .filter(|_| waves)
                .map(|wave| wave.scale),
            spin: system.angular_motion.map(|motion| Spin {
                acceleration: motion.acceleration,
                drag: motion.drag,
            }),
            trail: system.trail.is_some(),
            noise: Noise::new(),
        }
    }

    pub fn noise(&self) -> &Noise {
        &self.noise
    }

    /// Moves everybody on, each over a span of its own.
    #[inline(always)]
    fn travel<const N: usize>(&self, from: &Motion<N>, span: impl Fn(usize) -> Span) -> Motion<N> {
        let (g, speed) = (self.gravity, self.speed);
        let mut to = *from;
        for i in 0..N {
            let Span {
                keep,
                first,
                second,
            } = span(i);
            let (p, v) = (column(&from.position, i), column(&from.velocity, i));
            let position = [
                p[0] + speed * (v[0] * first + g[0] * second),
                p[1] + speed * (v[1] * first + g[1] * second),
                p[2] + speed * (v[2] * first + g[2] * second),
            ];
            let velocity = [
                v[0] * keep + g[0] * first,
                v[1] * keep + g[1] * first,
                v[2] * keep + g[2] * first,
            ];
            put(&mut to.position, i, position);
            put(&mut to.velocity, i, velocity);
        }
        to
    }

    /// Where the particles are seen, swing included. Forces act there, too.
    #[inline(always)]
    fn seen<const N: usize>(
        &self,
        births: &Births<N>,
        position: &Row3<N>,
        age: &Row<N>,
    ) -> Row3<N> {
        let mut seen = *position;
        if self.sways {
            let sway = &births.sway;
            for axis in 0..3 {
                for i in 0..N {
                    let phase = sway.phase[axis][i];
                    let turned = sin_cos(sway.frequency[axis][i] * age[i] + phase).1;
                    let swing = turned - sin_cos(phase).1;
                    let arm = column(&sway.arms[axis], i);
                    add(
                        &mut seen,
                        i,
                        [arm[0] * swing, arm[1] * swing, arm[2] * swing],
                    );
                }
            }
        }
        seen
    }

    /// Takes the particles from their steps to those of `ages`; one that is there
    /// already, or further, stays.
    pub fn advance<const N: usize>(
        &self,
        forces: &Forces,
        births: &Births<N>,
        track: &mut Track<N>,
        ages: &Ages<N>,
    ) {
        if forces.count() == 0 {
            // One law holds for any time, so all steps are one.
            let mut ahead = [0.; N];
            for i in 0..N {
                ahead[i] = ages.step[i].saturating_sub(track.step[i]) as f32 * STEP;
                track.step[i] = track.step[i].max(ages.step[i]);
            }
            track.motion = self.travel(&track.motion, |i| Span::new(self.drag, ahead[i]));
            track.force = [[0.; N]; 3];
            return;
        }
        let span = Span::new(self.drag, STEP);
        let field_rate = forces.turbulence.map_or(0., |field| field.rate);
        while (0..N).any(|i| track.step[i] < ages.step[i]) {
            let (mut age, mut later, mut field_time) = ([0.; N], [0.; N], [0.; N]);
            for i in 0..N {
                age[i] = track.step[i] as f32 / STEPS_PER_SECOND as f32;
                later[i] = (track.step[i] + 1) as f32 / STEPS_PER_SECOND as f32;
                field_time[i] = births.field_time[i] + later[i] * field_rate;
            }
            let mut from = track.motion;
            if !forces.before.is_empty() {
                let force = forces.before(&self.seen(births, &from.position, &age));
                from.kick(&force, &[STEP; N]);
            }
            let mut to = self.travel(&from, |_| span);
            let seen = self.seen(births, &to.position, &later);
            let force = forces.after(&self.noise, &seen, &field_time);
            to.kick(&force, &[STEP; N]);
            let mut behind = [false; N];
            for i in 0..N {
                behind[i] = track.step[i] < ages.step[i];
                track.step[i] += u32::from(behind[i]);
            }
            for axis in 0..3 {
                for i in 0..N {
                    let position = &mut track.motion.position[axis][i];
                    *position = select(behind[i], to.position[axis][i], *position);
                    let velocity = &mut track.motion.velocity[axis][i];
                    *velocity = select(behind[i], to.velocity[axis][i], *velocity);
                    let last = &mut track.force[axis][i];
                    *last = select(behind[i], force[axis][i], *last);
                }
            }
        }
    }

    /// The motion at `ages` of particles whose steps are taken: the rest after the
    /// last step is computed for this moment and never kept, so the moments at
    /// which frames fall do not change the path.
    pub fn between<const N: usize>(
        &self,
        forces: &Forces,
        births: &Births<N>,
        track: &Track<N>,
        ages: &Ages<N>,
    ) -> Motion<N> {
        let mut from = track.motion;
        if !forces.before.is_empty() {
            let age = track.step.map(|step| step as f32 / STEPS_PER_SECOND as f32);
            let force = forces.before(&self.seen(births, &from.position, &age));
            from.kick(&force, &ages.rest);
        }
        let mut to = self.travel(&from, |i| Span::new(self.drag, ages.rest[i]));
        // The force after the rest would move nothing: only a trail shows the
        // velocity, and the force of the last step is close enough for that.
        to.kick(&track.force, &ages.rest);
        to
    }

    /// The motion at `ages` without forces.
    pub fn free<const N: usize>(&self, births: &Births<N>, ages: &Ages<N>) -> Motion<N> {
        self.travel(&births.start, |i| Span::new(self.drag, ages.age[i]))
    }

    /// Particles that move so, as they are seen at `age`.
    pub fn poses<const N: usize>(
        &self,
        births: &Births<N>,
        motion: &Motion<N>,
        age: &Row<N>,
    ) -> Poses<N> {
        let mut life = [0.; N];
        for i in 0..N {
            life[i] = age[i] / births.lifetime[i];
        }
        let mut poses = Poses {
            position: self.seen(births, &motion.position, age),
            velocity: [[0.; N]; 3],
            size: births.size,
            color: births.color,
            alpha: births.alpha,
            angle: births.angle,
        };
        if let Some(ramp) = self.size {
            scale(&mut poses.size, |i| ramp.at(life[i]));
        }
        if let Some(range) = self.size_wave {
            scale(&mut poses.size, |i| {
                wave(&births.size_wave, range, life[i], i)
            });
        }
        if let Some(ramps) = self.color {
            for (channel, ramp) in poses.color.iter_mut().zip(ramps) {
                scale(channel, |i| ramp.at(life[i]));
            }
        }
        if self.fade_in > 0. || self.fade_out < 1. {
            scale(&mut poses.alpha, |i| self.fade(life[i]));
        }
        if let Some(ramp) = self.alpha {
            scale(&mut poses.alpha, |i| ramp.at(life[i]));
        }
        if let Some(range) = self.alpha_wave {
            scale(&mut poses.alpha, |i| {
                wave(&births.alpha_wave, range, life[i], i)
            });
        }
        if self.trail {
            poses.velocity = self.velocity(births, motion, age);
        }
        if let Some(spin) = self.spin {
            for axis in 0..3 {
                for i in 0..N {
                    let span = Span::new(spin.drag, age[i]);
                    let turned =
                        births.spin[axis][i] * span.first + spin.acceleration[axis] * span.second;
                    let angle = births.angle[axis][i] + self.speed * turned;
                    poses.angle[axis][i] = angle - floor((angle + PI) / TAU).0 * TAU;
                }
            }
        }
        poses
    }

    #[inline(always)]
    fn fade(&self, life: f32) -> f32 {
        let (fade_in, fade_out) = (self.fade_in, self.fade_out);
        let falls = life > fade_out && fade_out < 1.;
        let rises = life <= fade_in && fade_in > 0.;
        // Where both hold, the rise wins, as upstream.
        let out = select(falls, (1. - life) / (1. - fade_out), 1.);
        select(rises, life / fade_in, out)
    }

    /// The velocity on the screen, swing included.
    #[inline(always)]
    fn velocity<const N: usize>(
        &self,
        births: &Births<N>,
        motion: &Motion<N>,
        age: &Row<N>,
    ) -> Row3<N> {
        let mut velocity = motion.velocity;
        for axis in &mut velocity {
            scale(axis, |_| self.speed);
        }
        if self.sways {
            let sway = &births.sway;
            for axis in 0..3 {
                for i in 0..N {
                    let frequency = sway.frequency[axis][i];
                    let turned = sin_cos(frequency * age[i] + sway.phase[axis][i]).0;
                    let swing = -frequency * turned;
                    let arm = column(&sway.arms[axis], i);
                    add(
                        &mut velocity,
                        i,
                        [arm[0] * swing, arm[1] * swing, arm[2] * swing],
                    );
                }
            }
        }
        velocity
    }
}

#[inline(always)]
fn scale<const N: usize>(row: &mut Row<N>, factor: impl Fn(usize) -> f32) {
    for (i, value) in row.iter_mut().enumerate() {
        *value *= factor(i);
    }
}

#[inline(always)]
fn wave<const N: usize>(wave: &Wave<N>, range: [f32; 2], life: f32, at: usize) -> f32 {
    let turned = sin_cos(TAU * wave.frequency[at] * life + wave.phase[at]).1;
    range[0] + (range[1] - range[0]) * ((turned + 1.) * 0.5)
}

#[cfg(test)]
#[path = "law_tests.rs"]
mod tests;
