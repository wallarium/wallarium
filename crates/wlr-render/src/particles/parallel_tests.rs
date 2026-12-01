use super::{
    continuous::Parallelism,
    wave2_bench_tests::{heavy_turbulence, snow_946001349},
    *,
};
use wlr_content::{ParticleControlPoint, ParticleControlPointAttract};
use wlr_cpu::frame_pool::test_pool;

const SCENE_SIZE: [u32; 2] = [200, 120];
const CADENCE: Duration = Duration::from_nanos(8_333_333);
const WARM: Duration = Duration::from_secs(8);

fn pool(threads: usize) -> Parallelism {
    Parallelism::Pool(test_pool(threads))
}

fn pointer_system() -> ParticleSystem {
    let mut system = tests::system();
    system.perspective = false;
    system.rate = 1024.;
    system.max_count = 1024;
    system.lifetime = [1.; 2];
    system.velocity_min = [0.; 3];
    system.velocity_max = [0.; 3];
    system.control_points.points[1] = ParticleControlPoint {
        offset: [0.; 3],
        follows_pointer: true,
        worldspace: false,
    };
    system
        .control_points
        .attractions
        .push(ParticleControlPointAttract {
            control_point: 1,
            origin: [0.; 3],
            scale: 120.,
            threshold: 200.,
            before_movement: false,
        });
    system
}

fn simulations<const N: usize>(
    system: &ParticleSystem,
    configurations: [(Parallelism, bool); N],
) -> [Simulation; N] {
    configurations.map(|(parallelism, unbatched)| {
        let mut simulation = Simulation::new(system, SEED).unwrap();
        simulation.set_continuous_parallelism(parallelism);
        simulation.unbatched_continuous = unbatched;
        simulation
    })
}

fn assert_snapshot_bits(actual: &Snapshot, expected: &Snapshot, context: &str) {
    assert_eq!(
        actual.instances.len(),
        expected.instances.len(),
        "{context}"
    );
    for (index, (actual, expected)) in actual.instances.iter().zip(&expected.instances).enumerate()
    {
        assert_eq!(
            bytemuck::bytes_of(actual),
            bytemuck::bytes_of(expected),
            "{context}, instance {index}"
        );
    }
    assert_eq!(actual.pages, expected.pages, "{context}");
    assert_eq!(actual.sources, expected.sources, "{context}");
}

fn assert_same_cache(actual: &Simulation, expected: &Simulation) {
    actual
        .turbulence
        .as_ref()
        .unwrap()
        .assert_same_cache(expected.turbulence.as_ref().unwrap());
}

fn full_sequence() -> impl Iterator<Item = Duration> {
    // Seek backward once, then advance with unequal frame intervals.
    (0..41).map(|index| WARM + CADENCE * index).chain([
        WARM - Duration::from_millis(53),
        WARM - Duration::from_millis(51),
        WARM - Duration::from_millis(39),
        WARM - Duration::from_millis(16),
        WARM + Duration::from_millis(5),
    ])
}

fn compare_sequence(
    name: &str,
    mut reference: Simulation,
    others: &mut [Simulation],
    times: impl Iterator<Item = Duration>,
) {
    for (index, time) in times.enumerate() {
        let pointer = Some([
            0.3 + (index % 17) as f32 * 0.025,
            0.4 + (index % 5) as f32 * 0.05,
        ]);
        reference.set_pointer_position(pointer, SCENE_SIZE);
        let mut expected_work = 0;
        let expected = reference
            .snapshot_with_atlas_budget(time, None, &mut expected_work)
            .unwrap();
        assert!(!expected.instances.is_empty(), "{name} at {time:?}");
        for (variant, simulation) in others.iter_mut().enumerate() {
            simulation.set_pointer_position(pointer, SCENE_SIZE);
            let mut actual_work = 0;
            let actual = simulation
                .snapshot_with_atlas_budget(time, None, &mut actual_work)
                .unwrap();
            assert_snapshot_bits(
                &actual,
                &expected,
                &format!("{name} at {time:?}, variant {variant}"),
            );
            assert_eq!(
                actual_work, expected_work,
                "{name} at {time:?}, variant {variant}"
            );
            assert_same_cache(simulation, &reference);
            simulation.recycle(actual);
        }
        reference.recycle(expected);
    }
}

#[test]
fn continuous_snapshots_are_bitwise_independent_of_thread_count() {
    let mut ordered_pointer = pointer_system();
    let mut before = ordered_pointer.control_points.attractions[0];
    before.before_movement = true;
    ordered_pointer.control_points.attractions.insert(0, before);
    for (name, system) in [
        ("heavy turbulence", heavy_turbulence()),
        ("moving pointer", pointer_system()),
        (
            "moving pointer with attraction before and after movement",
            ordered_pointer,
        ),
    ] {
        let [reference, two, five] = simulations(
            &system,
            [
                (Parallelism::Sequential, false),
                (pool(2), false),
                (pool(5), false),
            ],
        );
        let mut parallel = [two, five];
        compare_sequence(name, reference, &mut parallel, full_sequence());
        for simulation in parallel {
            assert!(simulation.turbulence.as_ref().unwrap().parallel_requests > 0);
        }
    }
}

#[test]
fn disabling_the_shared_pool_preserves_snapshot_bits() {
    let [mut disabled, mut allowed] = simulations(
        &pointer_system(),
        [(Parallelism::Shared, false), (pool(2), false)],
    );
    let field = disabled.turbulence.as_mut().unwrap();
    field.pool_allowed = false;
    assert!(field.parallel_pool().is_none());

    let solve = |simulation: &mut Simulation| {
        simulation.set_pointer_position(Some([0.75, 0.5]), SCENE_SIZE);
        let mut work = 0;
        let snapshot = simulation
            .snapshot_with_atlas_budget(WARM, None, &mut work)
            .unwrap();
        (snapshot, work)
    };
    let (actual, actual_work) = solve(&mut disabled);
    let (expected, expected_work) = solve(&mut allowed);
    assert!(!expected.instances.is_empty());
    assert_snapshot_bits(&actual, &expected, "shared pool disabled");
    assert_eq!(actual_work, expected_work);
    assert_same_cache(&disabled, &allowed);
    assert_eq!(disabled.turbulence.as_ref().unwrap().parallel_requests, 0);
    assert!(allowed.turbulence.as_ref().unwrap().parallel_requests > 0);
}

#[test]
fn continuous_batches_match_single_samples() {
    let mut burst = pointer_system();
    burst.rate = 0.;
    burst.emission_burst = Some(128);
    burst.lifetime = [8.25, 9.];
    for (name, system) in [
        ("heavy turbulence", heavy_turbulence()),
        ("moving pointer", pointer_system()),
        ("moving pointer burst", burst),
    ] {
        let [reference, actual] =
            simulations(&system, [(Parallelism::Sequential, true), (pool(4), false)]);
        compare_sequence(name, reference, &mut [actual], full_sequence());
    }
}

#[test]
fn continuous_snow_snapshots_match_across_batching_and_thread_counts() {
    // The cold frame replays ~1.6 M grid steps per simulation, so this scene
    // compares only the one-by-one single-thread path with a 5-thread batch;
    // seeks and the batched sequential variant are covered by the other systems.
    let [reference, five] = simulations(
        &snow_946001349(),
        [(Parallelism::Sequential, true), (pool(5), false)],
    );
    let times = (0..=8).map(|index| WARM + CADENCE * index);
    compare_sequence("snow 946001349", reference, &mut [five], times);
}

fn assert_snapshot_buffer_reservation(simulation: &Simulation, event_child: bool, slots: usize) {
    let prefix = slots.div_ceil(frame_pool::CHUNK_ALIGNMENT) + usize::from(slots != 0);
    let buffers = [
        (
            simulation.snapshot_inputs.capacity(),
            std::mem::size_of::<SnapshotParticle>(),
        ),
        (
            simulation.prepared_samples.capacity(),
            std::mem::size_of::<PreparedSample>(),
        ),
    ]
    .into_iter()
    .chain(simulation.continuous_batch.buffer_capacities());
    let mut bytes = 0;
    for ((capacity, element_bytes), reserved) in
        buffers.zip([slots, slots, slots, prefix, slots, slots])
    {
        assert_eq!(capacity, reserved);
        bytes += (capacity * element_bytes) as u64;
    }
    assert_eq!(simulation.max_snapshot_batch(event_child), slots);
    assert_eq!(Simulation::snapshot_reservation(slots), Some(bytes));
}

#[test]
fn snapshot_buffer_capacities_match_the_reservation_across_frames() {
    for (system, start) in [
        (snow_946001349(), Duration::ZERO),
        (pointer_system(), Duration::from_secs(1)),
    ] {
        let [mut simulation] = simulations(&system, [(pool(4), false)]);
        let slots = system.max_count as usize;
        assert_snapshot_buffer_reservation(&simulation, false, slots);
        for index in 0..4 {
            simulation.set_pointer_position(Some([0.25 + 0.1 * index as f32, 0.5]), SCENE_SIZE);
            let snapshot = simulation
                .snapshot_with_atlas(start + CADENCE * index, None)
                .unwrap();
            assert!(!snapshot.instances.is_empty());
            assert_snapshot_buffer_reservation(&simulation, false, slots);
        }
        assert!(simulation.turbulence.as_ref().unwrap().parallel_requests > 0);
    }
}

#[test]
fn snapshot_buffer_reservation_accounts_for_event_slots_and_inactive_systems() {
    let mut system = pointer_system();
    system.rate = 8.25;
    system.max_count = 64;
    let root = Simulation::new(&system, SEED).unwrap();
    assert_snapshot_buffer_reservation(&root, false, 9);

    let child = Simulation::new_for_slot(&system, SEED, true).unwrap();
    assert!(child.pool.is_none());
    assert_snapshot_buffer_reservation(&child, true, 64);

    system.rate = 0.;
    let no_births = Simulation::new(&system, SEED).unwrap();
    assert_snapshot_buffer_reservation(&no_births, false, 0);

    let mut no_field = Simulation::new(&tests::system(), SEED).unwrap();
    assert_snapshot_buffer_reservation(&no_field, false, 0);
    assert!(!no_field.snapshot(WARM).unwrap().is_empty());
    assert_snapshot_buffer_reservation(&no_field, false, 0);
}

#[test]
fn continuous_batch_stops_before_mid_loop_eviction() {
    let mut system = pointer_system();
    system.rate = 16.;
    system.max_count = 4;
    let [mut reference, mut actual] =
        simulations(&system, [(Parallelism::Sequential, true), (pool(4), false)]);
    let time = WARM + Duration::from_millis(32);
    let first = 113;
    let born = EmissionPool::tick_time(first, 16.).unwrap();
    for simulation in [&mut reference, &mut actual] {
        // Use a rate window larger than the cache. Prime one early birth while
        // leaving older-frame tracks for the youngest births in the cache.
        simulation.pool = None;
        simulation.set_pointer_position(Some([0.75, 0.5]), SCENE_SIZE);
        assert_eq!(simulation.snapshot(time).unwrap().len(), 16);
        simulation
            .sample_state(first, born, time - born, true, &mut 0)
            .unwrap()
            .unwrap();
        simulation.set_pointer_position(Some([0.25, 0.5]), SCENE_SIZE);
    }
    let time = time + Duration::from_millis(1);
    let expected = reference.snapshot_with_atlas(time, None).unwrap();
    let snapshot = actual.snapshot_with_atlas(time, None).unwrap();
    // The first birth keeps its warmed track. The second evicts the stale
    // tracks of later births, which replay toward the new pointer.
    assert!(expected.instances[0].position_size[0] > 0.);
    assert!(expected.instances.last().unwrap().position_size[0] < 0.);
    assert_snapshot_bits(&snapshot, &expected, "mid-loop eviction");
    assert_same_cache(&actual, &reference);
}

#[test]
fn continuous_batch_charges_until_the_same_failure() {
    let system = pointer_system();
    for (remaining, invalid_motion, message) in [
        (1025, false, "particle frame work exceeds"),
        (
            20,
            true,
            "continuous particle motion exceeds finite storage",
        ),
    ] {
        let [mut reference, mut actual] =
            simulations(&system, [(Parallelism::Sequential, true), (pool(4), false)]);
        let fail = |simulation: &mut Simulation| {
            simulation.set_pointer_position(Some([0.75, 0.5]), SCENE_SIZE);
            if invalid_motion {
                simulation.gravity = [f32::MAX; 3];
                simulation.speed = 1_000.;
            }
            let mut work = MAX_FRAME_WORK - remaining;
            let error = simulation
                .snapshot_with_atlas_budget(WARM, None, &mut work)
                .unwrap_err();
            (work, error.to_string())
        };
        let expected = fail(&mut reference);
        assert!(expected.1.contains(message), "{}", expected.1);
        assert_eq!(fail(&mut actual), expected);
        assert_same_cache(&actual, &reference);
        if !invalid_motion {
            // A pointer step costs two units. The denied step leaves one.
            assert_eq!(expected.0, MAX_FRAME_WORK - 1);
            // Four full requests and the budget-limited fifth reach the pool.
            assert_eq!(actual.turbulence.as_ref().unwrap().parallel_requests, 5);
        }
    }
}

#[test]
fn continuous_batch_reports_the_first_error_in_particle_order() {
    let system = pointer_system();
    for remaining in [0, 10] {
        let [mut reference, mut actual] =
            simulations(&system, [(Parallelism::Sequential, true), (pool(4), false)]);
        let fail = |simulation: &mut Simulation| {
            simulation.set_pointer_position(Some([0.75, 0.5]), SCENE_SIZE);
            let mut work = MAX_FRAME_WORK - remaining;
            let error = simulation
                .snapshot_sampled(
                    1..=2,
                    |_, birth| {
                        if birth == 2 {
                            return Err(RenderError::Input(
                                "later particle preparation failed".into(),
                            ));
                        }
                        Ok(SnapshotParticle {
                            birth,
                            born: Duration::ZERO,
                            age: Duration::from_millis(10),
                            frame: None,
                        })
                    },
                    &mut Snapshot::default(),
                    &mut work,
                )
                .unwrap_err();
            (work, error.to_string())
        };
        let expected = fail(&mut reference);
        let message = if remaining == 0 {
            "particle frame work exceeds"
        } else {
            "later particle preparation failed"
        };
        assert!(expected.1.contains(message), "{}", expected.1);
        assert_eq!(fail(&mut actual), expected);
        assert_same_cache(&actual, &reference);
    }
}

#[test]
fn continuous_batch_defers_repeated_births_and_keeps_the_latest_pointer_track() {
    let system = pointer_system();
    let [mut reference, mut actual] =
        simulations(&system, [(Parallelism::Sequential, true), (pool(4), false)]);
    let sample = |simulation: &mut Simulation| {
        simulation.set_pointer_position(Some([0.75, 0.5]), SCENE_SIZE);
        let mut result = Snapshot::default();
        let mut work = 0;
        simulation
            .snapshot_sampled(
                [25, 10, 25].into_iter(),
                |_, millis| {
                    Ok(SnapshotParticle {
                        birth: 1,
                        born: Duration::ZERO,
                        age: Duration::from_millis(millis),
                        frame: None,
                    })
                },
                &mut result,
                &mut work,
            )
            .unwrap();
        (result, work)
    };
    let (expected, expected_work) = sample(&mut reference);
    let (snapshot, work) = sample(&mut actual);
    assert_snapshot_bits(&snapshot, &expected, "repeated birth");
    assert_same_cache(&actual, &reference);
    // Three grid steps, then a historical grid step and partial step. The
    // final request still finds the original grid endpoint.
    assert_eq!(expected_work, 10);
    assert_eq!(work, expected_work);
}

#[test]
fn continuous_batch_worldspace_retry_matches_after_temporal_reset() {
    let mut system = pointer_system();
    system.rate = 0.;
    system.emission_burst = Some(3);
    system.max_count = 3;
    system.placement.worldspace = true;
    let [mut reference, mut actual] =
        simulations(&system, [(Parallelism::Sequential, true), (pool(4), false)]);
    let time = Duration::from_millis(25);
    for simulation in [&mut reference, &mut actual] {
        simulation.set_pointer_position(Some([0.75, 0.5]), SCENE_SIZE);
        let mut work = MAX_FRAME_WORK - 6;
        let error = simulation
            .snapshot_with_atlas_budget(time, None, &mut work)
            .unwrap_err();
        assert!(error.to_string().contains("particle frame work exceeds"));
        simulation.reset_temporal();
        let mut moved = worldspace::IDENTITY;
        moved[3][0] = 30.;
        simulation.set_model(moved).unwrap();
    }
    let expected = reference
        .snapshot_with_atlas_budget(time, None, &mut 0)
        .unwrap();
    let snapshot = actual
        .snapshot_with_atlas_budget(time, None, &mut 0)
        .unwrap();
    assert_eq!(expected.instances.len(), 3);
    assert!(
        expected
            .instances
            .iter()
            .all(|instance| instance.position_size[0] >= 30.)
    );
    assert_snapshot_bits(&snapshot, &expected, "worldspace retry");
    assert_same_cache(&actual, &reference);
}

#[test]
fn continuous_batch_reuses_worldspace_bases_and_preserves_the_admission_budget() {
    let mut system = pointer_system();
    system.rate = 0.;
    system.max_count = PARALLEL_MIN_PARTICLES as u32;
    system.emission_burst = Some(system.max_count);
    system.placement.worldspace = true;
    system.oscillation_scale = [1.; 2];
    system.oscillation_mask = [1., 0., 0.];
    let births = u64::from(system.max_count);
    let [mut reference, mut actual] =
        simulations(&system, [(Parallelism::Sequential, true), (pool(4), false)]);
    let atlas = atlas::Playback::for_test(8);
    let mut moved = worldspace::IDENTITY;
    moved[0][0] = 2.;
    moved[3][0] = 30.;
    for simulation in [&mut reference, &mut actual] {
        simulation.set_pointer_position(Some([0.75, 0.5]), SCENE_SIZE);
    }

    for time in [Duration::from_millis(25), Duration::from_millis(50)] {
        let mut expected_work = 0;
        let mut work = 0;
        let expected = reference
            .snapshot_with_atlas_budget(time, Some(&atlas), &mut expected_work)
            .unwrap();
        let snapshot = actual
            .snapshot_with_atlas_budget(time, Some(&atlas), &mut work)
            .unwrap();
        assert_eq!(snapshot.instances.len(), PARALLEL_MIN_PARTICLES);
        assert_eq!(snapshot.pages.len(), PARALLEL_MIN_PARTICLES);
        assert_snapshot_bits(&snapshot, &expected, "frozen worldspace bases");
        assert_eq!(work, expected_work);
        assert_same_cache(&actual, &reference);
        assert_eq!(
            actual.worldspace.as_ref().unwrap().basis_calls,
            PARALLEL_MIN_PARTICLES
        );

        for simulation in [&mut reference, &mut actual] {
            simulation.set_model(moved).unwrap();
        }
    }
    assert!(actual.turbulence.as_ref().unwrap().parallel_requests > 0);

    // A burst normally clamps its input count. Pass one extra birth to the
    // sampler to exercise the full basis budget after the known births.
    let fail = |simulation: &mut Simulation| {
        let mut result = Snapshot::default();
        let mut work = 0;
        let error = simulation
            .snapshot_sampled(
                1..=births + 1,
                |_, birth| {
                    Ok(SnapshotParticle {
                        birth,
                        born: Duration::ZERO,
                        age: Duration::from_millis(75),
                        frame: None,
                    })
                },
                &mut result,
                &mut work,
            )
            .unwrap_err();
        (result, work, error.to_string())
    };
    let (expected, expected_work, expected_error) = fail(&mut reference);
    let (snapshot, work, error) = fail(&mut actual);
    assert_eq!(
        expected_error,
        "invalid render input: worldspace birth basis budget exceeded"
    );
    assert_eq!(error, expected_error);
    assert_eq!(snapshot.instances.len(), PARALLEL_MIN_PARTICLES);
    assert_snapshot_bits(
        &snapshot,
        &expected,
        "worldspace prefix before budget failure",
    );
    assert_eq!(work, expected_work);
    assert_same_cache(&actual, &reference);
    assert_eq!(
        actual.worldspace.as_ref().unwrap().basis_calls,
        PARALLEL_MIN_PARTICLES + 1
    );
}

#[test]
fn continuous_batch_uses_pool_only_above_step_threshold() {
    let [mut snow] = simulations(&snow_946001349(), [(pool(4), false)]);
    snow.snapshot(WARM).unwrap();
    snow.turbulence.as_mut().unwrap().parallel_requests = 0;
    for index in 1..=3 {
        snow.snapshot(WARM + CADENCE * index).unwrap();
    }
    assert!(snow.turbulence.as_ref().unwrap().parallel_requests > 0);

    let mut system = pointer_system();
    system.rate = 0.;
    system.emission_burst = Some(100);
    system.max_count = 100;
    let [mut small] = simulations(&system, [(pool(4), false)]);
    small.set_pointer_position(Some([0.75, 0.5]), SCENE_SIZE);
    for index in 1..=3 {
        assert_eq!(small.snapshot(CADENCE * index).unwrap().len(), 100);
    }
    assert_eq!(small.turbulence.as_ref().unwrap().parallel_requests, 0);
}
