//! CPU-only checks of corpus particle fields: lifetime bias, radial emitter
//! speed, random atlas frames and opacity above one.
use super::*;

fn base() -> ParticleSystem {
    let mut system = super::tests::system();
    system.perspective = false;
    system.velocity_min = [0.; 3];
    system.velocity_max = [0.; 3];
    system.fade_in = 0.;
    system
}

#[test]
fn lifetime_bias_uses_the_established_draw_and_stays_inside_the_range() {
    let mut uniform = base();
    uniform.lifetime = [1., 3.];
    let mut biased = base();
    biased.lifetime = [1., 3.];
    biased.lifetime_exponent = 4.;
    let uniform = Simulation::new(&uniform, SEED).unwrap();
    let biased = Simulation::new(&biased, SEED).unwrap();
    for birth in 1..200 {
        let u = uniform.schedule.emitter.life(SEED, birth).as_secs_f32();
        let b = biased.schedule.emitter.life(SEED, birth).as_secs_f32();
        // Same unit draw t: uniform is 1 + 2t, biased is 1 + 2t^4 <= uniform.
        assert!((1. ..=3.).contains(&b));
        assert!(b <= u + 1e-6, "{b} > {u}");
        let t = (u - 1.) / 2.;
        assert!((b - (1. + 2. * t.powi(4))).abs() < 1e-5);
    }
    // Zero-age particles exist, and death uses the biased lifetime.
    let life = biased.schedule.emitter.life(SEED, 7).as_secs_f32();
    assert!(biased.particle(7, life * 0.99).is_some());
    assert!(biased.particle(7, life * 1.01).is_none());
}

#[test]
fn emitter_speed_moves_radially_and_keeps_the_legacy_streams() {
    let mut system = base();
    system.emitter_shape = ParticleEmitterShape::Sphere {
        distance: [10., 10.],
    };
    let still = Simulation::new(&system, SEED).unwrap();
    system.emitter_speed = [100., 100.];
    let moving = Simulation::new(&system, SEED).unwrap();
    for birth in 1..20 {
        let start = still.particle(birth, 0.).unwrap().position_size;
        let at_zero = moving.particle(birth, 0.).unwrap().position_size;
        assert_eq!(start, at_zero, "spawn position and size are unchanged");
        let later = moving.particle(birth, 0.5).unwrap().position_size;
        let resting = still.particle(birth, 0.5).unwrap().position_size;
        let delta: [f32; 3] = std::array::from_fn(|axis| later[axis] - resting[axis]);
        let length = delta.iter().map(|v| v * v).sum::<f32>().sqrt();
        assert!((length - 50.).abs() < 1e-3, "{length}");
        // Outward along the spawn offset (orthographic disk keeps a random Z).
        let radial = start[0] * delta[0] + start[1] * delta[1] + start[2] * delta[2];
        assert!(radial > 0.);
    }
    // Speed scales radial velocity like every other velocity term.
    system.speed = 0.5;
    let slow = Simulation::new(&system, SEED).unwrap();
    let a = slow.particle(3, 1.).unwrap().position_size;
    let b = still.particle(3, 1.).unwrap().position_size;
    let length = (0..3).map(|i| (a[i] - b[i]).powi(2)).sum::<f32>().sqrt();
    assert!((length - 50.).abs() < 1e-3, "{length}");
    // Box emitters never carry a radial speed.
    system.emitter_shape = ParticleEmitterShape::Box {
        distance_min: [0.; 3],
        distance_max: [1.; 3],
    };
    assert!(Simulation::new(&system, SEED).is_err());
}

#[test]
fn opacity_above_one_is_carried_to_the_fragment_and_negative_is_refused() {
    let mut system = base();
    system.alpha_multiplier = 5.;
    let simulation = Simulation::new(&system, SEED).unwrap();
    assert_eq!(simulation.particle(1, 0.5).unwrap().color[3], 5.);
    system.alpha_multiplier = -1.;
    assert!(Simulation::new(&system, SEED).is_err());
}

#[test]
fn random_frames_are_fixed_per_particle_and_cover_the_atlas() {
    let playback = atlas::Playback::for_test(8);
    let mut system = base();
    system.random_frame = true;
    system.rate = 0.;
    system.emission_burst = Some(400);
    system.max_count = 400;
    let mut simulation = Simulation::new(&system, SEED).unwrap();
    let mut at = |millis| {
        let time = Duration::from_millis(millis);
        let shown = simulation.snapshot_with_atlas(time, Some(&playback));
        let shown = shown.unwrap().instances;
        assert_eq!(shown.len(), 400);
        assert!(shown.iter().all(|one| one.uv_next[2] == 0.));
        let frames = shown.iter().map(|one| (one.uv_origin_x[0] * 1000.) as i32);
        frames.collect::<Vec<_>>()
    };
    let first = at(0);
    assert_eq!(first, at(900));
    let seen: std::collections::BTreeSet<_> = first.into_iter().collect();
    assert_eq!(seen.len(), 8);
}

#[test]
fn burst_particles_use_their_drawn_lifetimes_and_system_frame_blending() {
    let playback = atlas::Playback::for_test(8);
    let mut system = base();
    system.rate = 0.;
    system.emission_burst = Some(2);
    system.lifetime = [1., 3.];
    let age = Duration::from_millis(580);
    let mut sequence = Simulation::new(&system, SEED).unwrap();
    let smooth = sequence.snapshot_with_atlas(age, Some(&playback)).unwrap();
    assert_eq!(smooth.instances.len(), 2);
    // Both particles are born at time zero. Births 1 and 2 draw lifetimes
    // on opposite sides of 2.32 s, the frame 1/2 boundary at age 580 ms.
    assert_eq!(smooth.instances[0].uv_origin_x[0], 2. / 8.);
    assert_eq!(smooth.instances[1].uv_origin_x[0], 1. / 8.);
    for (birth, instance) in (1..).zip(&smooth.instances) {
        let life = sequence.schedule.emitter.life(SEED, birth).as_secs_f32();
        let expected = (age.as_secs_f64() / f64::from(life) * 8.).fract() as f32;
        assert!(instance.uv_next[2] > 0.);
        assert!((instance.uv_next[2] - expected).abs() < 1e-6);
    }

    system.frame_blend = false;
    let stepped = Simulation::new(&system, SEED)
        .unwrap()
        .snapshot_with_atlas(age, Some(&playback))
        .unwrap();
    assert_eq!(stepped.instances.len(), smooth.instances.len());
    for (smooth, stepped) in smooth.instances.iter().zip(&stepped.instances) {
        assert_eq!(stepped.uv_origin_x, smooth.uv_origin_x);
        assert_eq!(stepped.uv_next[2], 0.);
    }

    system.frame_blend = true;
    system.random_frame = true;
    let random = Simulation::new(&system, SEED)
        .unwrap()
        .snapshot_with_atlas(age, Some(&playback))
        .unwrap();
    assert_eq!(random.instances.len(), smooth.instances.len());
    assert!(
        random
            .instances
            .iter()
            .all(|instance| instance.uv_next[2] == 0.)
    );
}
