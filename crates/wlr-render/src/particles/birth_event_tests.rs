//! Birth-triggered event children (eventspawn/eventfollow), CPU only.
use super::*;
use wlr_content::{ParticleEventChild, ParticleEventTrigger};

fn glow() -> ParticleSystem {
    let mut system = super::super::tests::system();
    system.perspective = false;
    system.rate = 0.;
    system.start_time = 0.;
    system.max_count = 1;
    system.emission_burst = Some(1);
    system.lifetime = [3.; 2];
    system.velocity_min = [0.; 3];
    system.velocity_max = [0.; 3];
    system.fade_in = 0.;
    system
}
fn star(trigger: ParticleEventTrigger) -> ParticleSystem {
    let mut system = glow();
    system.emission_burst = None;
    system.rate = 1.;
    system.max_count = 4;
    system.lifetime = [2.; 2];
    system.velocity_min = [100., 0., 0.];
    system.velocity_max = [100., 0., 0.];
    system.event_children = vec![ParticleEventChild {
        trigger,
        probability: 1.,
        max_count: 4,
        systems: vec![glow()],
    }];
    system
}
fn run(trigger: ParticleEventTrigger, millis: u64) -> (Runtime, Vec<EventState>, Vec<Snapshot>) {
    let roots = [star(trigger)];
    let plan = Plan::new(&roots).unwrap();
    let mut states: Vec<EventState> = plan
        .templates
        .iter()
        .map(|system| {
            let params = make_uniform(system, [400, 400]).unwrap();
            EventState {
                simulation: Simulation::new(system, SEED).unwrap(),
                base_model: params.model,
                params,
                atlas: None,
            }
        })
        .collect();
    let mut runtime = plan.finish();
    let mut frames = Vec::new();
    for at in (0..=millis).step_by(100) {
        frames = runtime
            .prepare(
                &mut states.iter_mut().collect::<Vec<_>>(),
                &[],
                Duration::from_millis(at),
            )
            .unwrap();
    }
    (runtime, states, frames)
}
fn child_positions(runtime: &Runtime, states: &[EventState], frames: &[Snapshot]) -> Vec<f32> {
    let mut xs: Vec<f32> = runtime
        .order
        .iter()
        .skip(1)
        .flat_map(|node| {
            frames[*node]
                .instances
                .iter()
                .map(move |instance| states[*node].params.model[3][0] + instance.position_size[0])
        })
        .collect();
    xs.sort_by(f32::total_cmp);
    xs
}

#[test]
fn spawn_children_start_at_each_parent_birth_and_stay_there() {
    // Births at 1 s and 2 s; the parent moves +100/s, children stay at birth.
    let (runtime, states, frames) = run(ParticleEventTrigger::Spawn, 2500);
    let xs = child_positions(&runtime, &states, &frames);
    assert_eq!(xs.len(), 2, "{xs:?}");
    let parents: Vec<f32> = frames[0]
        .instances
        .iter()
        .map(|instance| states[0].params.model[3][0] + instance.position_size[0])
        .collect();
    // Each parent is 100 px/s * age ahead of its own spawn child.
    for (child, offset) in xs.iter().zip([150., 50.]) {
        assert!(
            parents
                .iter()
                .any(|parent| (parent - child - offset).abs() < 1e-3),
            "{parents:?} {xs:?}"
        );
    }
}

#[test]
fn follow_children_track_the_living_parent_and_freeze_at_its_death() {
    let (runtime, states, frames) = run(ParticleEventTrigger::Follow, 2500);
    let parents: Vec<f32> = frames[0]
        .instances
        .iter()
        .map(|instance| states[0].params.model[3][0] + instance.position_size[0])
        .collect();
    let xs = child_positions(&runtime, &states, &frames);
    assert_eq!(xs.len(), 2);
    for child in &xs {
        assert!(
            parents.iter().any(|parent| (parent - child).abs() < 1e-3),
            "{parents:?} {xs:?}"
        );
    }
    // At 3.5 s the first parent (born 1 s, life 2 s) is dead; its glow (life
    // 3 s) stays where the parent died: 200 px from the birth position.
    let (runtime, states, frames) = run(ParticleEventTrigger::Follow, 3500);
    let xs = child_positions(&runtime, &states, &frames);
    let (_, _, early) = run(ParticleEventTrigger::Spawn, 1000);
    let birth_x = states[0].params.model[3][0] + early[0].instances[0].position_size[0];
    assert!(
        xs.iter().any(|x| (x - birth_x - 200.).abs() < 1e-3),
        "{xs:?} birth {birth_x}"
    );
}

#[test]
fn birth_events_on_burst_parents_are_refused() {
    let mut parent = star(ParticleEventTrigger::Spawn);
    parent.event_children[0].systems[0].event_children = vec![ParticleEventChild {
        trigger: ParticleEventTrigger::Follow,
        probability: 1.,
        max_count: 1,
        systems: vec![glow()],
    }];
    assert!(Plan::new(&[parent]).is_err());
}

#[test]
fn rope_chain_connects_living_particles_and_trail_follows_history() {
    let mut chain = super::super::tests::system();
    chain.perspective = false;
    chain.fade_in = 0.;
    chain.rate = 10.;
    chain.lifetime = [1.; 2];
    chain.velocity_min = [0., 100., 0.];
    chain.velocity_max = [0., 100., 0.];
    chain.rope = Some(wlr_content::ParticleRope::Chain { subdivision: 3 });
    let mut simulation = Simulation::new(&chain, SEED).unwrap();
    let snapshot = simulation
        .snapshot_reusing(Duration::from_millis(1050), None, &mut 0, None)
        .unwrap();
    // Ten living particles -> nine pairs, three Catmull-Rom steps each.
    assert_eq!(snapshot.instances.len(), 27);
    let first = snapshot.instances[0];
    let last = snapshot.instances[26];
    assert!((first.uv_origin_x[1] + first.uv_y[1] - 1.).abs() < 1e-6);
    assert!(last.uv_origin_x[1].abs() < 1e-6);
    // Straight vertical chain through ten points 10 px apart: 90 px in total.
    let mut total = 0.;
    for segment in &snapshot.instances {
        let w = segment.position_size[3];
        total += (segment.velocity[0].powi(2) + segment.velocity[1].powi(2)).sqrt() * w;
        assert!(segment.velocity[0].abs() < 1e-6);
    }
    assert!((total - 90.).abs() < 1e-2, "{total}");
    let mut trail = super::super::tests::system();
    trail.perspective = false;
    trail.fade_in = 0.;
    trail.rate = 1.;
    trail.max_count = 2;
    trail.lifetime = [5.; 2];
    trail.velocity_min = [100., 0., 0.];
    trail.velocity_max = [100., 0., 0.];
    trail.rope = Some(wlr_content::ParticleRope::Trail {
        length: 0.2,
        segments: 4,
    });
    let mut simulation = Simulation::new(&trail, SEED).unwrap();
    let snapshot = simulation
        .snapshot_reusing(Duration::from_millis(1100), None, &mut 0, None)
        .unwrap();
    // Particle born at 1 s is 0.1 s old: only two of four 0.05 s steps exist.
    assert_eq!(snapshot.instances.len(), 2);
    for segment in &snapshot.instances {
        let w = segment.position_size[3];
        assert!((segment.velocity[0] * w + 5.).abs() < 1e-3);
    }
    assert!(
        snapshot.instances[0].uv_origin_x[1]
            > snapshot.instances[0].uv_origin_x[1] + snapshot.instances[0].uv_y[1]
    );
}
