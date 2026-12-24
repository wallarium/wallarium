//! Particles wave 2: limits and continuous turbulence with oscillateposition
//! (decisions `particles/shared-limits-frame-budget`, `particles/turbulence-with-oscillateposition`). CPU only.
use super::*;

/// 1435834621 `fireflies`: drag, turbulence and position oscillation.
fn fireflies() -> ParticleSystem {
    let mut system = tests::system();
    system.perspective = false;
    system.rate = 1.;
    system.max_count = 10;
    system.start_time = 0.;
    system.lifetime = [3., 20.];
    system.velocity_min = [-20., -20., 0.];
    system.velocity_max = [20., 20., 0.];
    system.linear_drag = 2.5;
    system.emitter_shape = ParticleEmitterShape::Sphere {
        distance: [32., 512.],
    };
    system.oscillation_frequency = [0.3, 1.];
    system.oscillation_scale = [5., 15.];
    system.oscillation_mask = [1.; 3];
    system.turbulence = Some(wlr_content::ParticleTurbulence {
        speed: [30., 50.],
        phase: [0.; 2],
        scale: 0.01,
        time_scale: 0.,
        mask: [1., 1., 0.],
        audio: None,
    });
    system
}

#[test]
fn zero_field_turbulence_reproduces_analytic_oscillateposition() {
    let mut system = fireflies();
    system.turbulence.as_mut().expect("fireflies field").speed = [0.; 2];
    let mut continuous = Simulation::new(&system, SEED).unwrap();
    for millis in [0, 400, 1250, 2500, 7000] {
        let time = Duration::from_millis(millis);
        let expected = Simulation::new(&fireflies_without_field(), SEED)
            .unwrap()
            .snapshot(time)
            .unwrap();
        let actual = continuous.snapshot(time).unwrap();
        assert_eq!(actual.len(), expected.len());
        for (actual, expected) in actual.iter().zip(&expected) {
            for axis in 0..3 {
                let (a, e) = (actual.position_size[axis], expected.position_size[axis]);
                assert!((a - e).abs() < 1e-2, "{millis} ms axis {axis}: {a} vs {e}");
            }
            assert_eq!(actual.color, expected.color);
            assert_eq!(actual.position_size[3], expected.position_size[3]);
        }
    }
}

fn fireflies_without_field() -> ParticleSystem {
    let mut plain = fireflies();
    plain.turbulence = None;
    plain
}

#[test]
fn field_acts_at_the_oscillated_point_and_is_cadence_independent() {
    let system = fireflies();
    let target = Duration::from_millis(6_500);
    let reference = Simulation::new(&system, SEED)
        .unwrap()
        .snapshot(target)
        .unwrap();
    let mut stepped = Simulation::new(&system, SEED).unwrap();
    for frame in 0..390u64 {
        stepped
            .snapshot(Duration::from_nanos(frame * 1_000_000_000 / 60))
            .unwrap();
    }
    assert_eq!(stepped.snapshot(target).unwrap(), reference);
    // Without the oscillation the field moves the base path differently:
    // adding the analytic offset afterwards is not the same trajectory.
    let mut still = fireflies();
    still.oscillation_scale = [0.; 2];
    let base = Simulation::new(&still, SEED)
        .unwrap()
        .snapshot(target)
        .unwrap();
    assert_eq!(base.len(), reference.len());
    assert!(
        base.iter()
            .zip(&reference)
            .any(|(base, moved)| base.position_size[..2] != moved.position_size[..2])
    );
}

#[test]
fn shared_limits_admit_corpus_rates_and_capacities() {
    let mut system = tests::system();
    // 946001349: 15000/s into a saturated 10000-slot pool.
    system.rate = 15_000.;
    system.max_count = 10_000;
    system.lifetime = [0.5, 5.];
    let mut simulation = Simulation::new(&system, SEED).unwrap();
    assert!(
        simulation.schedule.emitter.remembers(),
        "saturated systems use the pool"
    );
    // A cold 32 s seek replays ~116k admissions within one frame budget.
    let mut work = 0;
    simulation
        .frame(Duration::from_secs(32), None, &mut work)
        .unwrap();
    assert!(work < MAX_FRAME_WORK / 8, "{work}");
    system.max_count = MAX_PARTICLES;
    assert!(Simulation::new(&system, SEED).is_ok());
    system.max_count = MAX_PARTICLES + 1;
    assert!(Simulation::new(&system, SEED).is_err());
    system.max_count = 10_000;
    system.rate = wlr_content::PARTICLE_MAX_RATE;
    assert!(Simulation::new(&system, SEED).is_ok());
    system.rate = wlr_content::PARTICLE_MAX_RATE * 1.01;
    assert!(Simulation::new(&system, SEED).is_err());
}

#[test]
fn saturated_continuous_pool_keeps_living_tracks_cached() {
    // 946001349 profile in small: particles die out of birth order in a full
    // pool; evicting the lowest id would replay the oldest living ones from
    // birth every frame.
    let mut system = fireflies();
    system.oscillation_scale = [0.; 2];
    system.rate = 3000.;
    system.max_count = 500;
    system.lifetime = [0.5, 5.];
    let mut simulation = Simulation::new(&system, SEED).unwrap();
    assert!(simulation.schedule.emitter.remembers());
    let at = |frame: u64| Duration::from_nanos(8_000_000_000 + frame * 16_666_667);
    for frame in 0..30 {
        simulation.frame(at(frame), None, &mut 0).unwrap();
    }
    for frame in 30..90 {
        let mut work = 0;
        let snapshot = simulation.frame(at(frame), None, &mut work).unwrap();
        assert_eq!(snapshot.instances.len(), 500);
        // Two or three grid steps per living particle, plus newborn history
        // and pool steps; a replay from birth would cost hundreds each.
        assert!(work < 4 * 500 + 600, "frame {frame}: {work}");
        simulation.recycle(snapshot);
    }
}

#[test]
fn frame_work_is_one_scene_budget() {
    let mut work = MAX_FRAME_WORK - 1;
    assert!(charge(&mut work, 1).is_ok());
    let error = charge(&mut work, 1).unwrap_err();
    assert!(error.to_string().contains("particle frame work exceeds"));
}

#[test]
fn the_pulse_response_is_a_smoothstep_of_the_band_mean() {
    let audio = wlr_content::ParticleAudioResponse {
        channels: wlr_content::ParticleAudioChannels::Stereo,
        bands: [0, 15],
        level: wlr_content::ParticleAudioLevel::Mean,
        bounds: [0., 1.],
        exponent: 1.,
    };
    // effects/pulse law: band mean, smoothstep(bounds), pow(exponent).
    assert_eq!(audio.response(&[[0.5; 16]; 2]), 0.5);
    assert_eq!(audio.response(&[[1.; 16], [0.; 16]]), 0.5);
    let left = wlr_content::ParticleAudioResponse {
        channels: wlr_content::ParticleAudioChannels::Left,
        bands: [2, 3],
        level: wlr_content::ParticleAudioLevel::Mean,
        bounds: [0.5, 1.],
        exponent: 2.,
    };
    let mut spectrum = [[0.; 16]; 2];
    spectrum[0][2] = 0.5;
    spectrum[0][3] = 1.;
    assert_eq!(left.response(&spectrum), 0.25);
}

#[test]
fn an_emitter_hears_the_loudest_band_and_the_mean_of_the_channels() {
    let audio = wlr_content::ParticleAudioResponse {
        channels: wlr_content::ParticleAudioChannels::Stereo,
        bands: [2, 5],
        level: wlr_content::ParticleAudioLevel::Loudest,
        bounds: [0., 1.],
        exponent: 1.,
    };
    let mut spectrum = [[0.; 16]; 2];
    // Louder, but outside of the range.
    spectrum[0][6] = 9.;
    // The last band of the range counts, and a quieter one beside it adds nothing.
    spectrum[0][5] = 1.;
    spectrum[0][4] = 0.5;
    assert_eq!(audio.response(&spectrum), 0.5);
    spectrum[1][2] = 1.;
    assert_eq!(audio.response(&spectrum), 1.);
}
