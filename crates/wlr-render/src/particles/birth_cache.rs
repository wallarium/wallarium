//! Bounded exact-birth values for the ordinary stateless evaluator only.
use super::*;
#[derive(Debug, Clone, Copy)]
pub(super) struct Birth {
    lifetime: f32,
    position: [f32; 3],
    size: f32,
    velocity: [f32; 3],
    color: [f32; 3],
    frequency: [f32; 3],
    amplitude: [f32; 3],
    phase: [f32; 3],
    phase_cos: [f32; 3],
    rotation: [f32; 4],
    angular_velocity: [f32; 3],
    biased_alpha: f32,
    alpha_oscillation: Option<[f32; 2]>,
    size_oscillation: Option<[f32; 2]>,
}
#[cfg(test)]
#[derive(Debug, Default)]
pub(super) struct Work {
    pub birth_samples: u64,
    pub cached_evaluations: u64,
    pub reference_evaluations: u64,
    pub instance_capacity_requests: u64,
    pub instance_requested_bytes: u64,
}
impl Simulation {
    pub(super) fn sample_birth(&self, birth: u64) -> Birth {
        let mut rng = random_for_birth(self.seed, birth);
        let lifetime = self.lifetime_law().draw(&mut rng);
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
            *value += self.emitter_origin[axis] * if axis == 1 { -1.0 } else { 1.0 };
        }
        // Noise samples existing port-local emitter coordinates, including its
        // established Y conversion. Only authored direction vectors flip Y below.
        let birth_size = if self.size_exponent == 1. {
            // Preserve exact legacy sampling, including sorted uniform endpoints.
            rng.range(self.size)
        } else {
            biased_size(self.size, self.size_exponent, rng.unit())
        } * self.size_multiplier
            * 0.5;
        let mut sample = Birth {
            lifetime,
            position,
            size: birth_size,
            velocity: [0.; 3],
            color: [0.; 3],
            frequency: [0.; 3],
            amplitude: [0.; 3],
            phase: [0.; 3],
            phase_cos: [0.; 3],
            rotation: [0.; 4],
            angular_velocity: [0.; 3],
            biased_alpha: 1.,
            alpha_oscillation: None,
            size_oscillation: None,
        };
        for axis in 0..3 {
            sample.velocity[axis] = rng.range([self.velocity_min[axis], self.velocity_max[axis]]);
            sample.color[axis] = rng.range([self.color_min[axis], self.color_max[axis]])
                * self.color_multiplier[axis];
            sample.frequency[axis] = rng.range(self.frequency);
            sample.amplitude[axis] = rng.range(self.amplitude);
            sample.phase[axis] = rng.range([self.phase[0], self.phase[1] + TAU]);
            sample.phase_cos[axis] = sample.phase[axis].cos();
        }
        if self.rotation_min != [0.; 3] || self.rotation_max != [0.; 3] {
            for (axis, value) in sample.rotation[..3].iter_mut().enumerate() {
                *value = rng.range([self.rotation_min[axis], self.rotation_max[axis]]) * self.speed;
            }
        }
        if let Some(motion) = self.angular_motion {
            for (axis, value) in sample.angular_velocity.iter_mut().enumerate() {
                *value = rng.range([motion.velocity_min[axis], motion.velocity_max[axis]]);
            }
        }
        sample.biased_alpha = self
            .alpha
            .map_or(1., |distribution| biased_alpha(distribution, rng.unit()));
        if let Some(envelope) = self.alpha_oscillation {
            sample.alpha_oscillation =
                Some([rng.range(envelope.frequency), rng.range(envelope.phase)]);
        }
        // Birth-noise systems deliberately remain on the original evaluator.
        debug_assert!(self.turbulent_velocity.is_none());
        if let Some(envelope) = self.size_oscillation {
            sample.size_oscillation =
                Some([rng.range(envelope.frequency), rng.range(envelope.phase)]);
        }
        sample
    }
    pub(super) fn cached_particle(&self, sample: &Birth, age: f32) -> Option<Instance> {
        let lifetime = sample.lifetime;
        if age < 0. || age >= lifetime {
            return None;
        }
        let mut position = sample.position;
        let birth_size = sample.size;
        let mut size = birth_size;
        for change in &self.size_changes {
            // Pinned Almamu assignment law; original-WE composition unverified.
            // Every operator reads the same immutable birth size, in authored order.
            size = birth_size * size_change(change, age / lifetime);
        }
        let mut color = [0.0; 4];
        for axis in 0..3 {
            let direction = if axis == 1 { -1.0 } else { 1.0 };
            let velocity = sample.velocity[axis];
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

            color[axis] = sample.color[axis];
            let frequency = sample.frequency[axis];
            let amplitude = sample.amplitude[axis];
            let phase = sample.phase[axis];

            // Exact integral of the upstream derivative-of-cosine operator.
            position[axis] += amplitude
                * self.mask[axis]
                * self.speed
                * ((frequency * age + phase).cos() - sample.phase_cos[axis]);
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
        let rotation = self.cached_rotation(sample, age);
        color[3] = alpha(age / lifetime, self.fade_in, self.fade_out)
            * sample.biased_alpha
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
            let [frequency, phase] = sample
                .alpha_oscillation
                .expect("matching immutable envelope");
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

        if let Some(envelope) = self.size_oscillation {
            // New draws follow ALL prior initialization, including alpha and
            // turbulence. Size never feeds a previous frame's oscillated value.
            let [frequency, phase] = sample
                .size_oscillation
                .expect("matching immutable envelope");
            let theta = std::f64::consts::TAU * f64::from(frequency) * f64::from(age)
                / f64::from(lifetime)
                + f64::from(phase);
            let wave = (theta.cos() + 1.) * 0.5;
            let multiplier = f64::from(envelope.scale[0])
                + (f64::from(envelope.scale[1]) - f64::from(envelope.scale[0])) * wave;
            size = birth_size * multiplier as f32;
        }
        Some(Instance {
            birth_model: [[0.; 4]; 4],
            position_size: [position[0], position[1], position[2], size],
            color,
            rotation,
            uv_origin_x: [0., 0., 1., 0.],
            uv_next: [0.; 4],
            uv_next_basis: [0.; 4],
            uv_y: [0., 1., 0., 0.],
            velocity: [0.; 4],
        })
    }
    fn cached_rotation(&self, sample: &Birth, age: f32) -> [f32; 4] {
        // Preserve existing streams when no rotation initializer consumes randomness.
        let mut rotation = sample.rotation;
        if let Some(motion) = self.angular_motion {
            for (axis, value) in rotation[..3].iter_mut().enumerate() {
                let velocity = sample.angular_velocity[axis];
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
