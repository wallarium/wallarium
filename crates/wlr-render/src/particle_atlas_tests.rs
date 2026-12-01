//! Pure CPU selection/simulation controls. No GPU/worker or font execution.
use super::super::{SEED, Simulation};
use super::*;

fn playback() -> Playback {
    Playback {
        frames: (0..64)
            .map(|index| FrameUv {
                page: 0,
                origin: [(index % 8) as f32 / 8., (index / 8) as f32 / 8.],
                basis_x: [0.125, 0.],
                basis_y: [0., 0.125],
            })
            .collect(),
    }
}
fn make_simulation(capacity: u32, prewarm: f32) -> Simulation {
    let mut config = super::super::tests::system();
    config.rate = 4.;
    config.max_count = capacity;
    config.lifetime = [2.; 2];
    config.start_time = prewarm;
    Simulation::new(&config, SEED).unwrap()
}
fn origins(snapshot: &super::super::Snapshot) -> Vec<[f32; 2]> {
    snapshot
        .instances
        .iter()
        .map(|i| [i.uv_origin_x[0], i.uv_origin_x[1]])
        .collect()
}
#[test]
fn sequence_is_stretched_over_lifetime_regardless_of_authored_duration() {
    let with_cycle = |seconds| {
        Playback::from_frames(
            Playback::for_test(8).frames.into_iter(),
            Duration::from_secs(seconds),
        )
        .unwrap()
    };
    let short = with_cycle(1);
    let long = with_cycle(10);
    for (millis, multiplier, index, next, blend) in [
        (0, 1., 0, 1, 0.),
        (250, 1., 0, 1, 0.5),
        (500, 1., 1, 2, 0.),
        (3990, 1., 7, 7, 0.98),
        (2000, 2., 0, 1, 0.),
        (2000, 0., 0, 0, 0.),
    ] {
        let age = Duration::from_millis(millis);
        let sample = short.frame_sequence(age, 4., multiplier, true);
        assert_eq!(sample, long.frame_sequence(age, 4., multiplier, true));
        assert_eq!(sample.current, short.frames[index]);
        assert_eq!(sample.next, short.frames[next]);
        assert!((sample.blend - blend).abs() < 1e-6, "{sample:?}");
    }
    let before = Duration::from_nanos(499_999_999);
    assert_eq!(
        short.frame_sequence(before, 4., 1., true).current,
        short.frames[0]
    );
}

#[test]
fn snapshot_carries_the_next_origin_and_weight_only_blending_within_a_page() {
    let mut playback = Playback::for_test(8);
    let simulation = make_simulation(64, 0.);
    let instance = simulation.particle(1, 0.125);
    let age = Duration::from_millis(125);
    let mut snapshot = super::super::Snapshot::default();

    snapshot.push(instance, Some(simulation.atlas_frame(&playback, 1, age)));
    assert_eq!(snapshot.instances[0].uv_origin_x, [0., 0., 0.125, 0.]);
    assert_eq!(snapshot.instances[0].uv_next, [0.125, 0., 0.5, 0.]);

    playback.frames[1].page = 1;
    snapshot.push(instance, Some(simulation.atlas_frame(&playback, 1, age)));
    assert_eq!(snapshot.instances[1].uv_next, [0.125, 0., 0., 0.]);
    assert_eq!(snapshot.pages, [0, 0]);

    snapshot.push(instance, None);
    assert_eq!(snapshot.instances[2].uv_next, [0.; 4]);
    assert_eq!(snapshot.instances[2].uv_next_basis, [0.; 4]);
}

#[test]
fn snapshot_packs_the_rotated_next_frames_own_basis() {
    let current = FrameUv {
        page: 0,
        origin: [0., 0.],
        basis_x: [0.5, 0.],
        basis_y: [0., 0.5],
    };
    let next = FrameUv {
        page: 0,
        origin: [0.5, 0.5],
        basis_x: [0., -0.5],
        basis_y: [0.5, 0.],
    };
    let playback = Playback::from_frames([current, next].into_iter(), Duration::from_secs(1))
        .expect("valid two-frame playback");
    let simulation = make_simulation(64, 0.);
    let age = Duration::from_millis(500);
    let mut snapshot = super::super::Snapshot::default();
    snapshot.push(
        simulation.particle(1, age.as_secs_f32()),
        Some(simulation.atlas_frame(&playback, 1, age)),
    );

    let instance = &snapshot.instances[0];
    assert_eq!(instance.uv_next, [0.5, 0.5, 0.5, 0.]);
    let next_basis = [0_f32, -0.5, 0.5, 0.];
    // Location 11 follows the first 176 bytes of the uploaded vertex data.
    assert_eq!(
        bytemuck::bytes_of(instance).get(176..),
        Some(bytemuck::bytes_of(&next_basis)),
        "the next-frame vertex attribute must carry frame 1's signed UV axes"
    );
}

#[test]
fn actual_birth_ids_pool_and_stateless_keep_independent_duration_phase_repeat_replay_and_prewarm() {
    let playback = playback();
    // Both actual production scheduling paths start at birth1/rate=.25s.
    for capacity in [4, 64] {
        let mut simulation = make_simulation(capacity, 0.);
        assert!(
            simulation
                .snapshot_with_atlas(Duration::ZERO, Some(&playback))
                .unwrap()
                .instances
                .is_empty()
        );
        let half = simulation
            .snapshot_with_atlas(Duration::from_millis(500), Some(&playback))
            .unwrap();
        assert_eq!(origins(&half), [[0., 0.125], [0., 0.]]);
        let one = simulation
            .snapshot_with_atlas(Duration::from_secs(1), Some(&playback))
            .unwrap();
        assert_eq!(
            origins(&one),
            [[0., 0.375], [0., 0.25], [0., 0.125], [0., 0.]]
        );
        assert_eq!(one.pages, [0, 0, 0, 0]);
        let repeat = simulation
            .snapshot_with_atlas(Duration::from_secs(1), Some(&playback))
            .unwrap();
        assert_eq!(
            one.instances, repeat.instances,
            "same active time does not advance animation or consume extra randomness"
        );
        let unchanged_physics = simulation.snapshot(Duration::from_secs(1)).unwrap();
        for (a, b) in one.instances.iter().zip(&unchanged_physics) {
            assert_eq!(
                (a.position_size, a.color, a.rotation),
                (b.position_size, b.color, b.rotation)
            );
        }
        simulation
            .snapshot_with_atlas(Duration::from_millis(1250), Some(&playback))
            .unwrap();
        let replay = simulation
            .snapshot_with_atlas(Duration::from_millis(500), Some(&playback))
            .unwrap();
        assert_eq!(
            replay.instances, half.instances,
            "backward capacity replay preserves births and age-derived frames"
        );
        let mut prewarmed = make_simulation(capacity, 1.);
        assert_eq!(
            prewarmed
                .snapshot_with_atlas(Duration::ZERO, Some(&playback))
                .unwrap()
                .instances,
            one.instances
        );
    }
}
#[test]
fn shader_local_r8_and_rg88_literals_distinguish_global_recolor_or_global_phase() {
    // Independent predeclared byte arithmetic; not a WGSL execution claim.
    // Four actual live ages at t1 yield mask104/80/56/32, alpha.25 each.
    let correct = (104. + 80. + 56. + 32.) * 0.25;
    let wrong_global = 4. * 32. * 0.25;
    assert_eq!((correct, wrong_global), (68., 32.));
    assert!(correct - wrong_global >= 8.);
    // R8 pixelmask128 and RG88 pixel(luma176,mask128), straight sample*particle.
    let r8: [u8; 3] = std::array::from_fn(|channel| {
        ([1f64, 0.5, 0.25][channel] * 128. + [16., 32., 48.][channel]).round() as u8
    });
    assert_eq!(r8, [144, 96, 80]);
    let rg88 = [0.5f64, 1., 0.25].map(|c| (176. * c * 128. / 255.).round() as u8);
    assert_eq!(rg88, [44, 88, 22]);
    // 12 vec4 instance attributes, 4 + 11 vec4 uniforms.
    assert_eq!(std::mem::size_of::<super::super::Instance>(), 192);
    assert_eq!(std::mem::size_of::<super::super::Uniform>(), 240);
}

#[test]
fn sequence_phase_is_bounded_for_extreme_ages_lifetimes_and_multipliers() {
    let playback = playback();
    let tiny = f32::from_bits(1);
    let exact_life = Duration::from_secs(4);
    assert_eq!(
        playback.frame_sequence(exact_life, 4., 1., true).current,
        playback.frames[0]
    );
    for lifetime in [tiny, 4., 3600.] {
        for multiplier in [tiny, 1., 1024.] {
            let sample = playback.frame_sequence(Duration::MAX, lifetime, multiplier, true);
            assert!(playback.frames.contains(&sample.current));
            assert!((0. ..=1.).contains(&sample.blend));
        }
    }
}

#[test]
fn sequence_multiplier_changes_only_atlas_phase_in_pool_and_analytic_replay() {
    let playback = playback();
    for invalid in [-1., f32::NAN, f32::INFINITY, 1024.125] {
        let mut config = super::super::tests::system();
        config.sequence_multiplier = invalid;
        assert!(Simulation::new(&config, SEED).is_err());
    }
    for capacity in [4, 64] {
        for (multiplier, indices) in [
            (0., [0, 0, 0, 0]),
            (0.5, [12, 8, 4, 0]),
            (1., [24, 16, 8, 0]),
            (2., [48, 32, 16, 0]),
            (3., [8, 48, 24, 0]),
        ] {
            let mut control = make_simulation(capacity, 0.);
            let mut changed = make_simulation(capacity, 0.);
            changed.sequence_multiplier = multiplier;
            let baseline = control
                .snapshot_with_atlas(Duration::from_secs(1), Some(&playback))
                .unwrap();
            let first = changed
                .snapshot_with_atlas(Duration::from_secs(1), Some(&playback))
                .unwrap();
            let expected = indices.map(|index| [(index % 8) as f32 / 8., (index / 8) as f32 / 8.]);
            assert_eq!(origins(&first), expected);
            assert_eq!(first.instances.len(), baseline.instances.len());
            for (a, b) in first.instances.iter().zip(&baseline.instances) {
                assert_eq!(
                    (a.position_size, a.color, a.rotation),
                    (b.position_size, b.color, b.rotation),
                    "atlas speed must not affect birth/lifetime/motion/RNG"
                );
            }
            let paused = changed
                .snapshot_with_atlas(Duration::from_secs(1), Some(&playback))
                .unwrap();
            assert_eq!(
                paused.instances, first.instances,
                "held active time retains phase"
            );
            changed
                .snapshot_with_atlas(Duration::from_millis(1250), Some(&playback))
                .unwrap();
            let replay = changed
                .snapshot_with_atlas(Duration::from_secs(1), Some(&playback))
                .unwrap();
            assert_eq!(replay.instances, first.instances);
        }
    }
}
