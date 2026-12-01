//! Particles wave 2 event graph: leaf-slot replay and continuous follow
//! children (decisions `particles/shared-limits-frame-budget`, `particles/eventfollow-continuous-child`). CPU only.
use super::*;
use wlr_content::{ParticleEventChild, ParticleEventTrigger};

fn states(plan: &Plan<'_>, size: [u32; 2]) -> Vec<EventState> {
    plan.templates
        .iter()
        .enumerate()
        .map(|(index, system)| {
            let params = make_uniform(system, size).unwrap();
            EventState {
                simulation: Simulation::new(
                    system,
                    SEED.wrapping_add(
                        plan.roots
                            .iter()
                            .position(|root| root.start == index)
                            .unwrap_or(index) as u64,
                    ),
                )
                .unwrap(),
                base_model: params.model,
                params,
                atlas: None,
            }
        })
        .collect()
}

fn prepare(runtime: &mut Runtime, states: &mut [EventState], at: Duration) -> Vec<Snapshot> {
    runtime
        .prepare(&mut states.iter_mut().collect::<Vec<_>>(), &[], at)
        .unwrap()
}

/// Rain splash of 2888377632: 75/s parents, each birth spawns a 7-particle
/// worldspace burst in one of 350 slots.
fn splash() -> ParticleSystem {
    let mut drops = super::super::tests::system();
    drops.perspective = false;
    drops.rate = 0.;
    drops.emission_burst = Some(7);
    drops.max_count = 7;
    drops.lifetime = [0.1, 1.];
    drops.velocity_min = [-200., 100., 0.];
    drops.velocity_max = [200., 300., 0.];
    drops.gravity = [0., -900., 0.];
    drops.placement.worldspace = true;
    drops.trail = Some(wlr_content::ParticleTrail {
        length: 0.05,
        min_length: 0.,
        max_length: 10.,
    });
    let mut parent = super::super::tests::system();
    parent.perspective = false;
    parent.rate = 75.;
    parent.start_time = 2.;
    parent.max_count = 350;
    parent.lifetime = [0.3, 0.5];
    parent.emitter_shape = wlr_content::ParticleEmitterShape::Box {
        distance_min: [0.; 3],
        distance_max: [900., 10., 0.],
    };
    parent.velocity_min = [0.; 3];
    parent.velocity_max = [0.; 3];
    parent.event_children = vec![ParticleEventChild {
        trigger: ParticleEventTrigger::Spawn,
        probability: 1.,
        max_count: 350,
        systems: vec![drops],
    }];
    parent
}

#[test]
fn leaf_slot_replay_matches_live_frames_and_costs_per_event() {
    let roots = [splash(), splash()];
    let plan = Plan::new(&roots).unwrap();
    let mut live_states = states(&plan, [1920, 1080]);
    let mut live = Plan::new(&roots).unwrap().finish();
    let mut seek_states = states(&plan, [1920, 1080]);
    let mut seek = plan.finish();
    let target = Duration::from_secs(12);
    let mut expected = Vec::new();
    // Live: 30 fps up to the target, never a long replay.
    for frame in 0..=360u64 {
        expected = prepare(
            &mut live,
            &mut live_states,
            Duration::from_nanos(frame * 1_000_000_000 / 30),
        );
        assert!(live.work < 100_000, "live frame work {}", live.work);
    }
    // Cold seek: one prepare replays 14 s of history (2 s prewarm).
    let actual = prepare(&mut seek, &mut seek_states, target);
    assert_eq!(seek.order, live.order);
    assert_eq!(actual.len(), expected.len());
    for (node, (actual, expected)) in actual.iter().zip(&expected).enumerate() {
        assert_eq!(actual.instances, expected.instances, "node {node}");
    }
    let drawn: usize = actual.iter().map(|frame| frame.instances.len()).sum();
    assert!(drawn > 300, "splashes and drops are drawn: {drawn}");
    // About 2 x 1050 parent events, each a few units: far below the frame
    // budget that the per-slot snapshot replay used to exhaust.
    assert!(seek.work < 200_000, "seek work {}", seek.work);
}

/// A star moving +100 px/s along X, born every second, living 2 s; each birth
/// is followed by a continuous worldspace trail emitting 10/s for 0.5 s.
fn comet() -> ParticleSystem {
    let mut trail = super::super::tests::system();
    trail.perspective = false;
    trail.rate = 10.;
    trail.max_count = 8;
    trail.lifetime = [0.5; 2];
    trail.velocity_min = [0.; 3];
    trail.velocity_max = [0.; 3];
    trail.placement.worldspace = true;
    let mut star = super::super::tests::system();
    star.perspective = false;
    star.rate = 1.;
    star.max_count = 4;
    star.lifetime = [2.; 2];
    star.velocity_min = [100., 0., 0.];
    star.velocity_max = [100., 0., 0.];
    star.event_children = vec![ParticleEventChild {
        trigger: ParticleEventTrigger::Follow,
        probability: 1.,
        max_count: 4,
        systems: vec![trail],
    }];
    star
}

/// Scene-space X of every trail particle.
fn trail_xs(runtime: &Runtime, frames: &[Snapshot]) -> Vec<f32> {
    let mut xs: Vec<f32> = runtime
        .order
        .iter()
        .skip(1)
        .flat_map(|node| {
            frames[*node]
                .instances
                .iter()
                .map(|instance| instance.position_size[0])
        })
        .collect();
    xs.sort_by(f32::total_cmp);
    xs
}

#[test]
fn continuous_follow_child_keeps_each_birth_on_the_parent_path_until_parent_death() {
    let roots = [comet()];
    let base = make_uniform(&roots[0], [400, 400]).unwrap().model[3][0];
    let run = |millis: &[u64]| {
        let plan = Plan::new(&roots).unwrap();
        let mut states = states(&plan, [400, 400]);
        let mut runtime = plan.finish();
        let mut frames = Vec::new();
        for &at in millis {
            frames = prepare(&mut runtime, &mut states, Duration::from_millis(at));
        }
        (trail_xs(&runtime, &frames), runtime)
    };
    // At 2.25 s: the 1 s star (x = 100 * age) has emitted at ages 0.1 .. 1.2;
    // living (0.5 s) are ages 0.8 .. 1.2; the 2 s star emitted at age 0.1, 0.2.
    let (xs, _) = run(&[2250]);
    let expected: Vec<f32> = [10., 20., 80., 90., 100., 110., 120.]
        .iter()
        .map(|x| base + x)
        .collect();
    assert_eq!(xs.len(), expected.len(), "{xs:?}");
    for (x, expected) in xs.iter().zip(&expected) {
        assert!((x - expected).abs() < 1e-3, "{xs:?} vs {expected:?}");
    }
    // Cadence independent: 30 fps live or a single seek give the same trail.
    let live: Vec<u64> = (0..=67)
        .map(|frame| frame * 1000 / 30)
        .chain([2250])
        .collect();
    assert_eq!(run(&live).0, xs);
    // The 1 s star dies at 3 s: its trail stops emitting (last birth at age
    // 1.9) and its slot frees once the last trail particle expired (3.4 s).
    let (xs, runtime) = run(&[3300]);
    assert!(
        xs.iter().all(|x| *x <= base + 190. + 1e-3),
        "no birth at or after the parent's death: {xs:?}"
    );
    let active = |runtime: &Runtime| {
        runtime
            .slots
            .iter()
            .filter(|slot| slot.active.is_some())
            .count()
    };
    assert_eq!(active(&runtime), 3, "trails of the 1 s, 2 s and 3 s stars");
    let (_, runtime) = run(&[3300, 3450]);
    assert_eq!(active(&runtime), 2, "the 1 s star's trail is freed");
}

#[test]
fn continuous_child_profiles_are_follow_or_spawn() {
    // Decision `particles/eventspawn-continuous-child`: spawn children may be continuous and prewarmed (≤ 1 s);
    // death children, prewarmed follow children and longer prewarm are not.
    let mut roots = [comet()];
    roots[0].event_children[0].trigger = ParticleEventTrigger::Spawn;
    assert!(Plan::new(&roots).is_ok());
    roots[0].event_children[0].systems[0].start_time = 0.5;
    assert!(Plan::new(&roots).is_ok());
    roots[0].event_children[0].systems[0].start_time = 2.;
    assert!(Plan::new(&roots).is_err());
    roots[0].event_children[0].trigger = ParticleEventTrigger::Death;
    roots[0].event_children[0].systems[0].start_time = 0.;
    assert!(Plan::new(&roots).is_err());
    roots[0].event_children[0].trigger = ParticleEventTrigger::Follow;
    roots[0].event_children[0].systems[0].start_time = 0.5;
    assert!(Plan::new(&roots).is_err());
}

#[test]
fn continuous_spawn_child_stays_at_the_parent_birth_and_stops_at_parent_death() {
    // 3047405322 Rain_Splash_Drops: a rate-1 child per splash, at the splash.
    let mut roots = [comet()];
    roots[0].event_children[0].trigger = ParticleEventTrigger::Spawn;
    let base = make_uniform(&roots[0], [400, 400]).unwrap().model[3][0];
    let run = |millis: &[u64]| {
        let plan = Plan::new(&roots).unwrap();
        let mut states = states(&plan, [400, 400]);
        let mut runtime = plan.finish();
        let mut frames = Vec::new();
        for &at in millis {
            frames = prepare(&mut runtime, &mut states, Duration::from_millis(at));
        }
        trail_xs(&runtime, &frames)
    };
    // Same emission windows as the follow comet: 7 living trail particles,
    // all at the stars' common birth point instead of along their path.
    let xs = run(&[2250]);
    assert_eq!(xs.len(), 7, "{xs:?}");
    assert!(xs.iter().all(|x| (x - base).abs() < 1e-3), "{xs:?}");
    let live: Vec<u64> = (0..=67)
        .map(|frame| frame * 1000 / 30)
        .chain([2250])
        .collect();
    assert_eq!(run(&live), xs, "cadence independent");
}
