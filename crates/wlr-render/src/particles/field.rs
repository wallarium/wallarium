//! The force operators of a system as authored, and what the pointer, the sound
//! and the model make of them in a frame.
use super::{
    RenderError,
    law::{Attraction, Forces, Turbulence, Vortex},
    random_for_birth, turbulence,
    worldspace::{self, Matrix},
};
use wlr_content::{
    ParticleAudioResponse, ParticlePlacement, ParticleSystem, ParticleTurbulence, ParticleVortex,
};

/// Stream of the draws a turbulence makes once for its whole system.
const DOMAIN: u64 = 0xa51c_27eb_4830_96df;

#[derive(Debug, Clone, Copy)]
struct AuthoredAttraction {
    offset: [f32; 3],
    origin: [f32; 3],
    scale: f32,
    radius: f32,
    before_movement: bool,
}

/// Inputs of a frame that stay until the next one replaces them.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Inputs {
    model: Matrix,
    /// Pointer on the scene and the size of the scene, once it was seen.
    pointer: Option<([f32; 2], [u32; 2])>,
}

#[derive(Debug)]
pub(super) struct Field {
    placement: ParticlePlacement,
    turbulence: Option<ParticleTurbulence>,
    vortices: Vec<ParticleVortex>,
    attractions: Vec<AuthoredAttraction>,
    inputs: Inputs,
    /// Draws of the turbulence: its phase in lattice units and its strength.
    drawn: [f32; 2],
    spectrum: [[f32; 16]; 2],
    forces: Forces,
}

impl Field {
    pub fn new(system: &ParticleSystem, seed: u64) -> Result<Self, RenderError> {
        let control = &system.control_points;
        if matches!(system.rope, Some(wlr_content::ParticleRope::Trail { .. }))
            && !control.attractions.is_empty()
        {
            return Err(input(
                "particle ropetrail with pointer attraction requires pointer history",
            ));
        }
        if system
            .turbulence
            .is_some_and(|settings| !settings.is_valid() || system.linear_drag < 0.)
            || control.vortices.iter().any(|vortex| !vortex.is_valid())
        {
            return Err(input("invalid bounded particle parameters"));
        }
        let attractions = control
            .attractions
            .iter()
            .map(|operator| {
                control
                    .points
                    .get(operator.control_point)
                    .filter(|point| {
                        let bounded = |v: &f32| v.is_finite() && v.abs() <= 1_000_000.;
                        operator.is_valid()
                            && point.follows_pointer
                            && point.offset.iter().all(bounded)
                    })
                    .map(|point| AuthoredAttraction {
                        offset: point.offset,
                        origin: operator.origin,
                        scale: operator.scale,
                        radius: operator.threshold * 0.5,
                        before_movement: operator.before_movement,
                    })
                    .ok_or_else(|| input("invalid bounded particle pointer attraction"))
            })
            .collect::<Result<_, _>>()?;
        let mut field = Self {
            placement: system.placement,
            turbulence: system.turbulence,
            vortices: control.vortices.clone(),
            attractions,
            inputs: Inputs {
                model: system.placement.model,
                pointer: None,
            },
            drawn: [0.; 2],
            // Silence stops an operator that follows the sound.
            spectrum: [[0.; 16]; 2],
            forces: Forces::default(),
        };
        field.reseed(seed);
        Ok(field)
    }

    /// What pushes the particles now.
    pub fn forces(&self) -> &Forces {
        &self.forces
    }

    /// Whether anything can ever push them.
    pub fn is_empty(&self) -> bool {
        self.count() == 0
    }

    /// Operators of the system, acting now or not.
    pub fn count(&self) -> usize {
        usize::from(self.turbulence.is_some()) + self.vortices.len() + self.attractions.len()
    }

    /// Lattice units per second of the turbulence, silent or not.
    pub fn rate(&self) -> f32 {
        self.turbulence
            .map_or(0., |field| 2. * field.scale * field.time_scale)
    }

    /// Another run of the system: once per system, not per particle.
    pub fn reseed(&mut self, seed: u64) {
        if let Some(settings) = self.turbulence {
            let mut random = random_for_birth(seed ^ DOMAIN, 0);
            let phase = random.range(settings.phase);
            self.drawn = [
                turbulence::wrap256(f64::from(phase) * f64::from(2. * settings.scale)) as f32,
                random.range(settings.speed),
            ];
        }
        self.update();
    }

    pub fn set_model(&mut self, model: Matrix) {
        self.set(Inputs {
            model,
            ..self.inputs
        });
    }

    /// `None` keeps the attraction off until the pointer is seen.
    pub fn set_pointer(&mut self, pointer: Option<[f32; 2]>, size: [u32; 2]) {
        self.set(Inputs {
            pointer: pointer.map(|pointer| (pointer, size)),
            ..self.inputs
        });
    }

    pub fn set_audio_spectrum(&mut self, spectrum: &[[f32; 16]; 2]) {
        self.spectrum = *spectrum;
        self.update();
    }

    fn set(&mut self, inputs: Inputs) {
        if self.inputs != inputs {
            self.inputs = inputs;
            self.placement.model = inputs.model;
            self.update();
        }
    }

    fn update(&mut self) {
        let Self {
            placement,
            spectrum,
            forces,
            ..
        } = self;
        let gain = |audio: Option<ParticleAudioResponse>| {
            audio.map_or(1., |audio| audio.response(spectrum))
        };
        forces.turbulence = self.turbulence.and_then(|field| {
            let strength = self.drawn[1] * gain(field.audio);
            let scale = 2. * field.scale;
            (strength != 0.).then(|| Turbulence {
                scale,
                rate: scale * field.time_scale,
                phase: self.drawn[0],
                strength: field.mask.map(|mask| mask * strength),
            })
        });
        forces.vortices.clear();
        forces.vortices.extend(
            self.vortices
                .iter()
                .map(|vortex| (vortex, gain(vortex.audio)))
                .filter(|(_, gain)| *gain != 0.)
                .map(|(vortex, gain)| placed_vortex(vortex, placement, gain)),
        );
        forces.before.clear();
        forces.after.clear();
        for authored in &self.attractions {
            let Some(center) = self
                .inputs
                .pointer
                .and_then(|pointer| attraction_center(authored, placement, pointer))
            else {
                continue;
            };
            let group = if authored.before_movement {
                &mut forces.before
            } else {
                &mut forces.after
            };
            group.push(Attraction {
                center,
                radius: authored.radius,
                scale: authored.scale,
            });
        }
    }
}

fn placed_vortex(vortex: &ParticleVortex, placement: &ParticlePlacement, gain: f32) -> Vortex {
    // Simulation positions mirror the authored Y.
    let mirrored = |[x, y, z]: [f32; 3]| [x, -y, z];
    let (mut center, mut axis) = (mirrored(vortex.center), mirrored(vortex.axis));
    let mut sense = -1.;
    if placement.worldspace {
        let model = &placement.model;
        center = worldspace::point(model, center);
        axis = worldspace::vector(model, axis);
        let length = axis.iter().map(|v| v * v).sum::<f32>().sqrt();
        // A flattened basis has no axis left to turn about.
        axis = axis.map(|v| if length > 0. { v / length } else { 0. });
        sense = -worldspace::determinant(model).signum() as f32;
    }
    Vortex {
        center,
        axis,
        infinite_axis: vortex.infinite_axis,
        distance: vortex.distance,
        speed: vortex.speed.map(|speed| speed * sense * gain),
    }
}

fn attraction_center(
    attraction: &AuthoredAttraction,
    placement: &ParticlePlacement,
    (pointer, size): ([f32; 2], [u32; 2]),
) -> Option<[f32; 3]> {
    let [u, v] = pointer.map(f64::from);
    let [x, y, z] = attraction.offset.map(f64::from);
    let point = [u * f64::from(size[0]) + x, v * f64::from(size[1]) + y, z];
    let point = scene_point_to_simulation(placement, point, size)?;
    let origin = if placement.worldspace {
        // The operator offset is local to the current emitter.
        worldspace::vector(&placement.model, attraction.origin)
    } else {
        attraction.origin
    };
    let center: [f32; 3] =
        std::array::from_fn(|axis| (point[axis] + f64::from(origin[axis])) as f32);
    center.iter().all(|v| v.is_finite()).then_some(center)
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

fn input(message: &str) -> RenderError {
    RenderError::Input(message.into())
}

#[cfg(test)]
#[path = "field_tests.rs"]
mod tests;
