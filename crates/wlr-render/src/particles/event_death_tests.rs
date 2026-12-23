use super::*;
use wlr_content::{ParticleEventChild, ParticlePlacement};

fn child(lifetime: f32) -> ParticleSystem {
    let mut system = super::super::tests::system();
    system.rate = 0.;
    system.start_time = 0.;
    system.max_count = 1;
    system.emission_burst = Some(1);
    system.lifetime = [lifetime; 2];
    system.velocity_min = [0.; 3];
    system.velocity_max = [0.; 3];
    system.fade_in = 0.;
    system.fade_out = 1.;
    system
}
fn root(lifetime: f32, children: Vec<ParticleSystem>) -> ParticleSystem {
    let mut system = child(lifetime);
    system.rate = 4.;
    system.emission_burst = None;
    system.event_children = vec![ParticleEventChild {
        trigger: wlr_content::ParticleEventTrigger::Death,
        probability: 1.,
        max_count: 1,
        systems: children,
    }];
    system
}
fn setup(roots: &[ParticleSystem]) -> (Runtime, Vec<EventState>) {
    let plan = Plan::new(roots).unwrap();
    let states = plan
        .templates
        .iter()
        .enumerate()
        .map(|(index, system)| {
            let params = make_uniform(system, [200, 100]).unwrap();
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
        .collect();
    (plan.finish(), states)
}
fn step(runtime: &mut Runtime, states: &mut [EventState], millis: u64) -> Vec<Snapshot> {
    runtime
        .prepare(
            &mut states.iter_mut().collect::<Vec<_>>(),
            &[],
            Duration::from_millis(millis),
        )
        .unwrap()
}
fn world(state: &EventState, instance: &Instance) -> [f32; 3] {
    std::array::from_fn(|row| {
        state.params.model[3][row]
            + (0..3)
                .map(|axis| state.params.model[axis][row] * instance.position_size[axis])
                .sum::<f32>()
    })
}
fn near(actual: [f32; 3], expected: [f32; 3]) {
    for (a, b) in actual.into_iter().zip(expected) {
        assert!(
            (a - b).abs() < 1e-5,
            "{actual:?} != independent {expected:?}"
        );
    }
}
#[test]
fn endpoint_birth_between_frames_freezes_composed_placement_and_own_child_motion() {
    let mut spark = child(1.);
    spark.emitter_origin = [2., 3., 5.];
    spark.velocity_min = [1., 2., 0.];
    spark.velocity_max = spark.velocity_min;
    spark.placement = ParticlePlacement {
        pivot: [0.; 2],
        worldspace: false,
        parallax_depth: [0.; 2],
        model: [
            [0., -3., 0., 0.],
            [2., 0., 0., 0.],
            [0., 0., -4., 0.],
            [30., -41., -41., 1.],
        ],
    };
    let mut firework = root(0.5, vec![spark]);
    firework.speed = 2.;
    firework.velocity_min = [4., 5., 6.];
    firework.velocity_max = firework.velocity_min;
    firework.placement = ParticlePlacement {
        pivot: [0.; 2],
        worldspace: false,
        parallax_depth: [0.; 2],
        model: [
            [2., 0., 0., 0.],
            [0., 3., 0., 0.],
            [0., 0., -4., 0.],
            [20., -20., 3., 1.],
        ],
    };
    let roots = [firework];
    let (mut coarse, mut states) = setup(&roots);
    let frames = step(&mut coarse, &mut states, 1000);
    assert_eq!(frames[1].instances.len(), 1);
    near(
        world(&states[1], &frames[1].instances[0]),
        [31., -62.75, -85.],
    );
    let (mut fine, mut fine_states) = setup(&roots);
    step(&mut fine, &mut fine_states, 500);
    let at_death = step(&mut fine, &mut fine_states, 750);
    near(
        world(&fine_states[1], &at_death[1].instances[0]),
        [32., -62., -85.],
    );
    let fine_frames = step(&mut fine, &mut fine_states, 1000);
    assert_eq!(frames[1].instances, fine_frames[1].instances);
    assert_eq!(states[1].params.model, fine_states[1].params.model);
    let frozen = states[1].params.model;
    step(&mut coarse, &mut states, 1250);
    assert_eq!(states[1].params.model, frozen);
    let replay = step(&mut coarse, &mut states, 1000);
    assert_eq!(frames[1].instances, replay[1].instances);
    assert_eq!(states[1].params.model, frozen);
}
#[test]
fn natural_death_ties_drop_without_queue_and_descendants_hold_record_capacity() {
    for descendants in [false, true] {
        let mut spark = child(0.5);
        if descendants {
            spark.event_children = vec![ParticleEventChild {
                trigger: wlr_content::ParticleEventTrigger::Death,
                probability: 1.,
                max_count: 1,
                systems: vec![child(0.5)],
            }];
        }
        let roots = [root(0.25, vec![spark])];
        let (mut runtime, mut states) = setup(&roots);
        for (millis, admitted_at) in if descendants {
            vec![
                (500, 500),
                (750, 500),
                (1000, 500),
                (1250, 500),
                (1500, 1500),
            ]
        } else {
            vec![
                (500, 500),
                (750, 500),
                (1000, 1000),
                (1250, 1000),
                (1500, 1500),
            ]
        } {
            step(&mut runtime, &mut states, millis);
            assert_eq!(
                runtime.slots[0].active.unwrap().at,
                Duration::from_millis(admitted_at)
            );
        }
        // Cleanup/reset does not synthesize natural-death events.
        runtime.reset(&mut states.iter_mut().collect::<Vec<_>>());
        assert!(runtime.slots.iter().all(|slot| slot.active.is_none()));
        assert!(
            states
                .iter()
                .all(|state| state.simulation.pending_deaths.is_empty())
        );
    }
    // f32 .6 has exact Duration expiry600000024ns. At600000000ns its
    // rendered age already rounds to .6, but lifecycle must retain the child.
    let mut spark = child(0.6);
    spark.event_children = vec![ParticleEventChild {
        trigger: wlr_content::ParticleEventTrigger::Death,
        probability: 1.,
        max_count: 1,
        systems: vec![child(0.5)],
    }];
    let (mut runtime, mut states) = setup(&[root(0.25, vec![spark])]);
    let before = step(&mut runtime, &mut states, 1100);
    assert!(
        before[1].instances.is_empty(),
        "causal fixture hits f32 visibility cutoff24ns before natural expiry"
    );
    assert_eq!(
        runtime.slots[0].active.unwrap().at,
        Duration::from_millis(500)
    );
    assert!(runtime.slots[1].active.is_none());
    let exact = Duration::new(1, 100_000_024);
    let frames = runtime
        .prepare(&mut states.iter_mut().collect::<Vec<_>>(), &[], exact)
        .unwrap();
    assert_eq!(
        runtime.slots[1].active.unwrap().at,
        exact,
        "exact natural death still creates its grandchild"
    );
    assert_eq!(frames[2].instances.len(), 1);
    step(&mut runtime, &mut states, 1250);
    assert_eq!(
        runtime.slots[0].active.unwrap().at,
        Duration::from_millis(500),
        "descendant keeps parent record occupied; no early release/admission"
    );
    // Reusing the first free storage slot must not regroup translucent birth order.
    let mut ordered = root(0.25, vec![child(0.6)]);
    ordered.event_children[0].max_count = 2;
    let (mut runtime, mut states) = setup(&[ordered]);
    step(&mut runtime, &mut states, 1250);
    assert_eq!(
        runtime.order,
        [0, 2, 1],
        "older slot1 draws before newly reused slot0"
    );
    // Capacity-dropped ROOT ticks do not become parent deaths.
    let roots = [root(1., vec![child(0.5)])];
    let (mut runtime, mut states) = setup(&roots);
    step(&mut runtime, &mut states, 1000);
    assert!(runtime.slots[0].active.is_none());
    step(&mut runtime, &mut states, 1250);
    assert_eq!(
        runtime.slots[0].active.unwrap().at,
        Duration::from_millis(1250)
    );
}
#[test]
fn prewarm_probability_parent_stream_and_burst_capacity_are_deterministic() {
    let mut system = root(0.25, vec![child(0.5)]);
    system.start_time = 1.;
    system.event_children[0].probability = 0.5;
    system.color_min = [0.2, 0.3, 0.4];
    system.color_max = [0.8, 0.9, 1.];
    system.size = [1., 3.];
    system.velocity_min = [-1., 2., 0.];
    system.velocity_max = [3., 4., 1.];
    system.rotation_min = [-0.5, 0.1, 0.2];
    system.rotation_max = [0.7, 0.5, 0.8];
    system.alpha = Some(ParticleAlpha {
        min: 0.2,
        max: 0.9,
        exponent: 2.,
    });
    let roots = [system];
    let (mut runtime, mut states) = setup(&roots);
    let first = step(&mut runtime, &mut states, 0);
    let (mut replay, mut other) = setup(&roots);
    let again = step(&mut replay, &mut other, 0);
    assert_eq!(runtime.order, replay.order);
    for (a, b) in first.iter().zip(again) {
        assert_eq!(a.instances, b.instances);
    }
    let [mut no_children] = roots;
    no_children.event_children.clear();
    let mut old = Simulation::new(&no_children, SEED).unwrap();
    assert_eq!(first[0].instances, old.snapshot(Duration::ZERO).unwrap());
    let mut burst = child(0.5);
    burst.emission_burst = Some(150);
    burst.max_count = 4;
    let mut simulation = Simulation::new(&burst, SEED).unwrap();
    assert_eq!(simulation.snapshot(Duration::ZERO).unwrap().len(), 4);
    assert!(
        simulation
            .snapshot(Duration::from_secs(1))
            .unwrap()
            .is_empty()
    );
}
#[test]
fn direct_graph_rejects_invalid_profiles_depth_and_weight_before_slot_allocation() {
    let mut invalid = root(1., vec![child(1.)]);
    invalid.event_children[0].probability = f32::NAN;
    assert!(Plan::new(&[invalid]).is_err());
    let mut invalid = root(1., vec![child(1.)]);
    invalid.event_children[0].systems[0].rate = 1.;
    assert!(Plan::new(&[invalid]).is_err());
    let mut invalid = root(1., vec![child(1.)]);
    invalid.event_children[0].systems[0].emission_burst = Some(0);
    assert!(Plan::new(&[invalid]).is_err());
    let mut deep = child(1.);
    for _ in 0..9 {
        let mut parent = child(1.);
        parent.event_children = vec![ParticleEventChild {
            trigger: wlr_content::ParticleEventTrigger::Death,
            probability: 1.,
            max_count: 1,
            systems: vec![deep],
        }];
        deep = parent;
    }
    deep.rate = 4.;
    deep.emission_burst = None;
    assert!(Plan::new(&[deep]).is_err());
    let mut weighted = root(1., vec![child(1.)]);
    weighted.event_children[0].max_count = 64;
    weighted.event_children[0].systems[0].max_count = MAX_PARTICLES;
    let mut nested = child(1.);
    nested.max_count = MAX_PARTICLES;
    weighted.event_children[0].systems[0].event_children = vec![ParticleEventChild {
        trigger: wlr_content::ParticleEventTrigger::Death,
        probability: 1.,
        max_count: 64,
        systems: vec![nested],
    }];
    assert!(Plan::new(&[weighted]).is_err());
}

#[test]
#[ignore = "requires Vulkan; finite fireworks children must execute through production draw_range"]
fn fireworks_child_executes_at_exact_death_location_through_actual_renderer() {
    let mut spark = child(1.);
    spark.perspective = false;
    spark.size = [2.; 2];
    spark.texture = wlr_content::ParticleTexture::Static(wlr_content::DecodedImage {
        width: 1,
        height: 1,
        rgba: vec![0, 0, 128, 255],
    });
    let mut firework = root(0.25, vec![spark]);
    firework.perspective = false;
    firework.size = [2.; 2];
    firework.emitter_origin = [-1.5, 0., 0.];
    firework.velocity_min = [4., 0., 0.];
    firework.velocity_max = firework.velocity_min;
    firework.texture = wlr_content::ParticleTexture::Static(wlr_content::DecodedImage {
        width: 1,
        height: 1,
        rgba: vec![64, 0, 0, 255],
    });
    let scene = Scene {
        draw_order: None,
        parallax: None,
        camera_zoom: wlr_content::CameraZoom::ONE,
        shake: None,
        width: 4,
        height: 1,
        clear_color: [0., 0., 0., 1.],
        images: vec![],
        particles: vec![firework],
        particle_atlases: vec![],
        sounds: vec![],
        property_animations: Vec::new(),
        property_modules: vec![],
        bloom: None,
    };
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit EventDeath GPU gate");
    let mut renderer = crate::pipeline_builds::scope(&gpu, |builds| {
        ParticleRenderer::new(&gpu, builds, &scene, wgpu::TextureFormat::Rgba8Unorm)
    })
    .unwrap();
    let mut render = |millis| {
        let prepared = renderer
            .prepare(&gpu, Duration::from_millis(millis))
            .unwrap();
        assert_eq!(
            prepared
                .systems
                .iter()
                .map(|system| system.count)
                .sum::<u32>(),
            2,
            "both parent and real event child must rasterize"
        );
        let target = ImageTarget::new(&gpu, 4, 1, wgpu::TextureFormat::Rgba8Unorm).unwrap();
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        drop(crate::begin_pass(
            &mut encoder,
            &target.view,
            wgpu::LoadOp::Clear(wgpu::Color {
                r: 0.,
                g: 0.,
                b: 0.,
                a: 1.,
            }),
        ));
        renderer
            .draw_range(&gpu, &mut encoder, &target.view, &prepared, 0, 1)
            .unwrap();
        gpu.queue.submit([encoder.finish()]);
        crate::readback(&gpu, &target, [4, 1]).unwrap()
    };
    let literal = [64, 0, 0, 255, 0, 0, 128, 255, 0, 0, 0, 255, 0, 0, 0, 255];
    assert_eq!(render(500), literal);
    assert_eq!(render(750), literal);
    assert_eq!(
        render(500),
        literal,
        "seek replay reproduces the same frozen fireworks placement"
    );
}

#[test]
fn worldspace_event_placement_is_frozen_once_and_child_owns_its_mode() {
    for child_worldspace in [false, true] {
        let basis = [
            [0., 2., 0., 0.],
            [-3., 0., 0., 0.],
            [0., 0., 1., 0.],
            [10., 20., 0., 1.],
        ];
        let mut spark = child(1.);
        spark.placement.model = basis;
        spark.placement.worldspace = child_worldspace;
        spark.velocity_min = [1., 0., 0.];
        spark.velocity_max = spark.velocity_min;
        let mut firework = root(0.5, vec![spark]);
        firework.placement.model = basis;
        firework.placement.worldspace = true;
        firework.velocity_min = [2., 0., 0.];
        firework.velocity_max = firework.velocity_min;
        let roots = [firework];
        let (mut runtime, mut states) = setup(&roots);
        let frames = step(&mut runtime, &mut states, 1000);
        assert_eq!(frames[1].instances.len(), 1);
        let instance = frames[1].instances[0];
        let model = if child_worldspace {
            assert_eq!(instance.birth_model, worldspace::IDENTITY);
            instance.birth_model
        } else {
            states[1].params.model
        };
        let point = worldspace::point(
            model,
            std::array::from_fn(|axis| f64::from(instance.position_size[axis])),
        );
        assert_eq!(point, [10., 22.5, 0.]);
        let (mut fine, mut fine_states) = setup(&roots);
        step(&mut fine, &mut fine_states, 500);
        step(&mut fine, &mut fine_states, 750);
        assert_eq!(
            step(&mut fine, &mut fine_states, 1000)[1].instances,
            frames[1].instances
        );
    }
}
