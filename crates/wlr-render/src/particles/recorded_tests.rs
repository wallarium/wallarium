//! Numbers of the solver before this one: it kept one f64 track per particle and
//! had a second formula for systems without forces. They hold the laws in place
//! through changes of how they are computed. `recorded_motion.txt` is the output of
//! `print_the_numbers` on the solver of 4b434a07, the last one before; the angles are
//! newer, from when the speed of a system stopped turning the angle of birth.
use super::*;
use wlr_content::{
    ParticleAlphaChange, ParticleAlphaOscillation, ParticleAngularMotion, ParticleColorChange,
    ParticleControlPoint, ParticleControlPointAttract, ParticleSequence, ParticleSizeChange,
    ParticleSizeOscillation, ParticleTrail, ParticleTurbulence, ParticleTurbulentVelocity,
    ParticleVortex,
};

const RECORDED: &str = include_str!("recorded_motion.txt");
const TRAIL: ParticleTrail = ParticleTrail {
    length: 0.05,
    min_length: 0.,
    max_length: 10.,
};

fn rich() -> ParticleSystem {
    let mut s = super::tests::system();
    s.max_count = 64;
    s.rate = 8.;
    s.lifetime = [1., 2.];
    s.speed = 0.55;
    s.emitter_shape = ParticleEmitterShape::Sphere { distance: [1., 7.] };
    s.emitter_origin = [3., -2., 1.];
    s.directions = [0.75, 1.25, 0.5];
    s.sign = [-1., 0., 1.];
    s.velocity_min = [-20., 30., -40.];
    s.velocity_max = [50., -10., 20.];
    s.color_min = [0.2, 0.4, 0.6];
    s.color_max = [0.7, 0.8, 0.9];
    s.color_multiplier = [0.8, 0.6, 0.9];
    s.gravity = [10., -20., 30.];
    s.oscillation_frequency = [0.4, 9.];
    s.oscillation_scale = [2., 11.];
    s.oscillation_phase = [-0.3, 0.7];
    s.oscillation_mask = [1., 0.5, 0.25];
    s.size = [4., 12.];
    s.size_multiplier = 0.7;
    s.size_exponent = 1.7;
    s.rotation_min = [-0.2, 0.3, -0.4];
    s.rotation_max = [0.5, 0.7, 0.1];
    s.angular_motion = Some(ParticleAngularMotion {
        velocity_min: [-1., 2., -3.],
        velocity_max: [4., 5., 2.],
        acceleration: [2., -1., 3.],
        drag: 0.,
    });
    s.alpha = Some(ParticleAlpha {
        min: 0.2,
        max: 0.8,
        exponent: 1.7,
    });
    s.alpha_multiplier = 0.69;
    s.alpha_oscillation = Some(ParticleAlphaOscillation {
        frequency: [0.3, 1.7],
        scale: [0.2, 1.],
        phase: [-0.7, 0.9],
    });
    s.size_oscillation = Some(ParticleSizeOscillation {
        frequency: [0.5, 2.5],
        scale: [0.4, 1.3],
        phase: [0.1, 1.9],
    });
    s.color_change = Some(ParticleColorChange {
        start_time: 0.1,
        end_time: 0.8,
        start_value: [1., 0.5, 0.2],
        end_value: [0.3, 0.9, 1.0],
    });
    s.fade_in = 0.2;
    s.fade_out = 0.6;
    s
}

const FIELD: ParticleTurbulence = ParticleTurbulence {
    speed: [50., 200.],
    phase: [0., 3.],
    scale: 0.01,
    time_scale: 3.,
    mask: [1., 0.5, 0.],
    audio: None,
};

fn ramped() -> ParticleSystem {
    let mut ramped = rich();
    ramped.perspective = false;
    ramped.fade_in = 0.;
    ramped.fade_out = 1.;
    ramped.alpha_change = Some(ParticleAlphaChange {
        time: [0.2, 0.8],
        value: [0.7, 0.3],
    });
    ramped.alpha_composition = ParticleAlphaComposition::ChangeThenOscillation;
    ramped.size_oscillation = None;
    let change = |time: [f32; 2], value: [f32; 2]| ParticleSizeChange {
        start_time: time[0],
        end_time: time[1],
        start_value: value[0],
        end_value: value[1],
    };
    ramped.size_changes = vec![
        change([0.3, 0.3], [1.1, 0.4]),
        change([0.1, 0.9], [0.3, 1.2]),
    ];
    ramped
}

fn noisy() -> ParticleSystem {
    let mut noisy = rich();
    noisy.turbulence = Some(FIELD);
    noisy.trail = Some(TRAIL);
    noisy.linear_drag = 1.5;
    noisy
}

/// How far a force that fades by a hundredth of a percent on the way takes a
/// particle from where an even one took it.
const EVEN_PULL: f32 = 5e-3;

fn pulled() -> ParticleSystem {
    let mut pulled = rich();
    pulled.control_points.points[0] = ParticleControlPoint {
        follows_pointer: true,
        offset: [3., -4., 0.],
        worldspace: false,
    };
    pulled.control_points.attractions = [true, false]
        .map(|before_movement| ParticleControlPointAttract {
            control_point: 0,
            origin: [1., 2., 0.],
            // The former solver knew an even force; so wide a point gives nearly one.
            scale: if before_movement { 90. } else { -150. },
            threshold: 1_000_000.,
            before_movement,
        })
        .to_vec();
    pulled
}

fn systems() -> Vec<(&'static str, ParticleSystem)> {
    let mut boxed = rich();
    boxed.perspective = false;
    boxed.emitter_shape = ParticleEmitterShape::Box {
        distance_min: [1., 2., 0.5],
        distance_max: [4., 5., 3.],
    };
    boxed.sign = [0.; 3];
    boxed.linear_drag = 0.3;
    boxed.trail = Some(TRAIL);
    boxed.angular_motion.as_mut().unwrap().drag = 2.;
    boxed.alpha_composition = ParticleAlphaComposition::OscillationThenFade;
    let mut hidden = ramped();
    hidden.alpha_composition = ParticleAlphaComposition::OscillationThenChange;
    hidden.linear_drag = 6.;
    let mut blown = rich();
    blown.emitter_speed = [30., 90.];
    blown.turbulent_velocity = Some(ParticleTurbulentVelocity {
        speed: [20., 70.],
        scale: 0.8,
        offset: 0.2,
        forward: [0., 1., 0.],
        right: [0., 0., 1.],
        time_scale: 1.5,
        phase: [-0.4, 0.9],
    });
    let mut line = rich();
    line.sequence = Some(ParticleSequence {
        start: [1., 2., 3.],
        end: [-40., 60., 0.5],
        count: 5,
        mirror: true,
    });
    line.placement.worldspace = true;
    line.trail = Some(TRAIL);
    let mut full = rich();
    full.max_count = 5;
    full.start_time = 1.;
    let mut world = noisy();
    world.placement.worldspace = true;
    let mut whirl = rich();
    whirl.trail = Some(TRAIL);
    let vortex = |infinite_axis, speed| ParticleVortex {
        center: [4., 2., 0.],
        axis: [0., 0.6, 0.8],
        infinite_axis,
        distance: [5., 40.],
        speed,
        audio: None,
    };
    whirl.control_points.vortices = vec![vortex(true, [300., 20.]), vortex(false, [-50., 90.])];
    let mut world_pulled = pulled();
    world_pulled.placement.worldspace = true;
    world_pulled.turbulence = Some(FIELD);
    vec![
        ("rich", rich()),
        ("boxed", boxed),
        ("ramped", ramped()),
        ("hidden", hidden),
        ("blown", blown),
        ("line", line),
        ("full", full),
        ("noisy", noisy()),
        ("world", world),
        ("whirl", whirl),
        ("pulled", pulled()),
        ("world_pulled", world_pulled),
    ]
}

/// The first living particles of every system, at two moments of a 60 Hz run in
/// which the layer and the pointer move.
fn numbers() -> Vec<(String, [f32; 14])> {
    let mut rows = Vec::new();
    for (name, system) in systems() {
        let mut simulation = Simulation::new(&system, SEED).unwrap();
        for frame in 0..=100u32 {
            let turn = frame as f32 * 0.02;
            let (sin, cos) = turn.sin_cos();
            simulation
                .set_model([
                    [2. * cos, 2. * sin, 0., 0.],
                    [-1.5 * sin, 1.5 * cos, 0., 0.],
                    [0., 0., 1., 0.],
                    [frame as f32, 5., 0., 1.],
                ])
                .unwrap();
            simulation.set_pointer_position(Some([0.5 + 0.1 * turn, 0.5]), [200, 100]);
            let shown = simulation
                .snapshot(Duration::from_nanos(u64::from(frame) * 16_666_667))
                .unwrap();
            if ![40, 100].contains(&frame) {
                continue;
            }
            for (at, one) in shown.iter().take(4).enumerate() {
                let [r, s, t] = one.rotation;
                let [u, v, w] = one.velocity;
                let ([x, y, z, size], [red, green, blue, alpha]) = (one.position_size, one.color);
                rows.push((
                    format!("{name} {frame} {at}"),
                    [x, y, z, size, red, green, blue, alpha, r, s, t, u, v, w],
                ));
            }
        }
    }
    rows
}

#[test]
#[ignore = "prints the numbers of the present solver"]
fn print_the_numbers() {
    for (name, row) in numbers() {
        let row = row.map(|value| value.to_string());
        println!("{name} {}", row.join(" "));
    }
}

#[test]
fn particles_go_where_the_former_solver_took_them() {
    let rows = numbers();
    let recorded: Vec<_> = RECORDED.lines().collect();
    assert_eq!(rows.len(), recorded.len());
    let mut wrong = Vec::new();
    for ((name, row), line) in rows.iter().zip(recorded) {
        let values = line
            .strip_prefix(name.as_str())
            .unwrap_or_else(|| panic!("{name} instead of {line}"));
        let values: Vec<f32> = values
            .split_whitespace()
            .map(|value| value.parse().unwrap())
            .collect();
        for (at, (now, before)) in row.iter().zip(&values).enumerate() {
            // Angles are compared around the turn.
            let off = if (8..11).contains(&at) {
                let turn = std::f32::consts::TAU;
                let off = (now - before).rem_euclid(turn);
                off.min(turn - off)
            } else {
                (now - before).abs()
            };
            // Between two steps the velocity takes the force of the last one, not
            // that of the moment. Nothing but the length of a trail shows it.
            let allowed: f32 = match at {
                11.. => 0.5,
                ..3 if name.contains("pulled") => EVEN_PULL,
                _ => 1e-3,
            };
            let allowed = allowed.max(before.abs() * 2e-5);
            if off > allowed {
                wrong.push(format!("{name}, value {at}: {now} was {before}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
