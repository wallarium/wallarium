//! Workers only share the time: what they compute is the same, bit for bit.
use super::{
    wave2_bench_tests::{heavy_turbulence, snow_946001349},
    *,
};
use std::sync::OnceLock;
use wlr_content::{ParticleControlPoint, ParticleControlPointAttract};
use wlr_cpu::frame_pool::{FramePool, test_pool};

const SCENE_SIZE: [u32; 2] = [200, 120];
const WARM: Duration = Duration::from_secs(8);

fn pulled() -> ParticleSystem {
    let mut system = tests::system();
    system.perspective = false;
    system.rate = 1024.;
    system.max_count = 1024;
    system.lifetime = [1.; 2];
    system.control_points.points[1] = ParticleControlPoint {
        offset: [0.; 3],
        follows_pointer: true,
        worldspace: false,
    };
    system.control_points.attractions = [true, false]
        .map(|before_movement| ParticleControlPointAttract {
            control_point: 1,
            origin: [0.; 3],
            scale: 120.,
            threshold: 200.,
            before_movement,
        })
        .to_vec();
    system
}

/// A 120 Hz run, a step back and uneven frames.
fn times() -> impl Iterator<Item = Duration> {
    let back = |millis| WARM - Duration::from_millis(millis);
    (0..12)
        .map(|frame| WARM + Duration::from_nanos(8_333_333 * frame))
        .chain([back(53), back(51), back(39), back(16)])
}

fn two() -> Option<&'static FramePool> {
    static POOL: OnceLock<FramePool> = OnceLock::new();
    Some(POOL.get_or_init(|| test_pool(2)))
}

fn five() -> Option<&'static FramePool> {
    static POOL: OnceLock<FramePool> = OnceLock::new();
    Some(POOL.get_or_init(|| test_pool(5)))
}

#[test]
fn the_number_of_workers_changes_no_bit() {
    let mut frames = heavy_turbulence();
    frames.random_frame = true;
    for (name, system, atlas) in [
        ("turbulence", heavy_turbulence(), false),
        ("atlas", frames, true),
        ("pointer", pulled(), false),
        ("snow 946001349", snow_946001349(), false),
    ] {
        let playback = atlas.then(|| atlas::Playback::for_test(8));
        let mut alone = Simulation::new(&system, SEED).unwrap();
        alone.plan_frame(|| None, false);
        let mut shared = [two, five].map(|workers| {
            let mut simulation = Simulation::new(&system, SEED).unwrap();
            simulation.plan_frame(workers, true);
            simulation
        });
        for (index, time) in times().enumerate() {
            let pointer = Some([0.3 + (index % 17) as f32 * 0.025, 0.4]);
            let show = |simulation: &mut Simulation| {
                simulation.set_pointer_position(pointer, SCENE_SIZE);
                let mut work = 0;
                let shown = simulation.frame(time, playback.as_ref(), &mut work);
                (shown.unwrap(), work)
            };
            let (expected, expected_work) = show(&mut alone);
            assert!(!expected.instances.is_empty(), "{name} at {time:?}");
            for simulation in &mut shared {
                let (actual, work) = show(simulation);
                assert!(
                    actual.instances == expected.instances && actual.pages == expected.pages,
                    "{name} at {time:?}"
                );
                assert_eq!(work, expected_work, "{name} at {time:?}");
                simulation.recycle(actual);
            }
            alone.recycle(expected);
        }
        for simulation in shared {
            let waited = simulation.pool_timing().unwrap().solve_cost(Duration::ZERO);
            assert!(!waited.is_zero(), "{name} never went to the workers");
        }
    }
}

#[test]
fn steps_beyond_the_work_of_a_frame_are_refused_before_they_are_taken() {
    let mut simulation = Simulation::new(&pulled(), SEED).unwrap();
    simulation.set_pointer_position(Some([0.75, 0.5]), SCENE_SIZE);
    let mut work = 0;
    simulation.frame(WARM, None, &mut work).unwrap();
    // The same time again: births are over, the rest of a step is left.
    let mut work = 0;
    simulation.frame(WARM, None, &mut work).unwrap();
    assert_eq!(work, 2 * 2 * 1024);
    let mut work = MAX_FRAME_WORK - 2 * 2 * 1024 + 1;
    let error = simulation.frame(WARM, None, &mut work).unwrap_err();
    assert!(error.to_string().contains("particle frame work exceeds"));
}
