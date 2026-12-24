use super::*;
use wlr_content::ParticleAngularMotion;

#[test]
fn box_samples_preserve_independent_signs_reversed_endpoints_and_y_conversion() {
    let actual = box_position(
        [2., 4., 0.],
        [6., 0., 0.],
        [[0.25, 0.1], [0.75, 0.9], [1., 0.1]],
    );
    assert_eq!(actual, [-3., -3., 0.]);
    let mut system = super::tests::system();
    system.emitter_shape = ParticleEmitterShape::Box {
        distance_min: [2., 4., 0.],
        distance_max: [6., 0., 0.],
    };
    system.emitter_origin = [5., 7., 9.];
    system.directions = [0., 0.5, 0.];
    let simulation = Simulation::new(&system, SEED).unwrap();
    for birth in 1..100 {
        let point = simulation.particle(birth, 0.).unwrap().position_size;
        assert_eq!(point[0], 5.);
        assert_eq!(point[2], 9.);
        assert!(
            (-9. ..=-5.).contains(&point[1]),
            "authored Y origin and directions: {point:?}"
        );
    }
    system.sign = [1., 0., 0.];
    assert!(Simulation::new(&system, SEED).is_err());
    system.sign = [0.; 3];
    system.emitter_shape = ParticleEmitterShape::Box {
        distance_min: [-1., 0., 0.],
        distance_max: [1.; 3],
    };
    assert!(Simulation::new(&system, SEED).is_err());
}

#[test]
fn alpha_bias_preserves_authored_endpoint_order_and_multiplies_fade() {
    for (min, max, expected) in [(0.1, 0.2, [0.1, 0.125, 0.2]), (0.2, 0.1, [0.2, 0.175, 0.1])] {
        let distribution = ParticleAlpha {
            min,
            max,
            exponent: 2.,
        };
        for (sample, expected) in [0., 0.5, 1.].into_iter().zip(expected) {
            assert!((biased_alpha(distribution, sample) - expected).abs() < 1e-7);
        }
    }
    let mut system = super::tests::system();
    system.alpha = Some(ParticleAlpha {
        min: 0.25,
        max: 0.25,
        exponent: 2.,
    });
    let simulation = Simulation::new(&system, SEED).unwrap();
    assert!(
        (simulation.particle(1, 0.1).unwrap().color[3] - 0.125).abs() < 1e-7,
        "halfway through 0.2-second fade-in"
    );
    for bad in [0., -1., f32::NAN, f32::INFINITY] {
        system.alpha.as_mut().unwrap().exponent = bad;
        assert!(Simulation::new(&system, SEED).is_err());
    }
}

#[test]
fn alpha_one_keeps_sphere_geometry_colors_and_angular_stream_unchanged() {
    let mut system = super::tests::system();
    system.rotation_min = [-1.; 3];
    system.rotation_max = [1.; 3];
    system.angular_motion = Some(ParticleAngularMotion {
        velocity_min: [-2.; 3],
        velocity_max: [2.; 3],
        acceleration: [0.1; 3],
        drag: 0.,
    });
    system.emitter_shape = ParticleEmitterShape::Sphere {
        distance: [10., 20.],
    };
    let absent = Simulation::new(&system, SEED).unwrap();
    system.alpha = Some(ParticleAlpha {
        min: 1.,
        max: 1.,
        exponent: 2.,
    });
    let present = Simulation::new(&system, SEED).unwrap();
    for birth in 1..100 {
        assert_eq!(absent.particle(birth, 0.5), present.particle(birth, 0.5));
    }
}

#[test]
fn effective_leaf_rates_control_birth_boundaries_independently_of_count_and_speed() {
    for rate in [0., 4.3, 20.] {
        let mut system = super::tests::system();
        system.rate = rate;
        system.speed = 0.5;
        let mut simulation = Simulation::new(&system, SEED).unwrap();
        if rate == 0. {
            assert!(
                simulation
                    .snapshot(Duration::from_secs(100))
                    .unwrap()
                    .is_empty()
            );
            continue;
        }
        let birth = 1. / f64::from(rate);
        assert!(
            simulation
                .snapshot(Duration::from_secs_f64(birth - 1e-6))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            simulation
                .snapshot(Duration::from_secs_f64(birth + 1e-6))
                .unwrap()
                .len(),
            1
        );
    }
}

#[test]
fn affine_boundary_rejects_nonfinite_nonaffine_and_oversized_matrices() {
    for (column, row, value) in [
        (0, 0, f32::NAN),
        (3, 1, 1_000_001.),
        (1, 3, 0.5),
        (3, 3, 0.),
    ] {
        let mut system = super::tests::system();
        system.placement.model[column][row] = value;
        assert!(
            make_uniform(&system, [200, 200]).is_err(),
            "model[{column}][{row}]={value}"
        );
    }
}

#[test]
#[ignore = "requires Vulkan; first-party static graph parser-to-GPU affine coverage"]
fn compound_graph_places_distinct_sprites_and_preserves_independent_child_prewarm() {
    use std::path::PathBuf;
    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let fixture =
        Fixture(std::env::temp_dir().join(format!("wlr-compound-gpu-{}", std::process::id())));
    for directory in ["particles", "materials", "shaders"] {
        std::fs::create_dir_all(fixture.0.join(directory)).unwrap();
    }
    let write = |name: &str, bytes: &[u8]| std::fs::write(fixture.0.join(name), bytes).unwrap();
    write(
        "project.json",
        br#"{"type":"scene","file":"scene.json","title":"Compound GPU"}"#,
    );
    write("scene.json",br#"{"general":{"orthogonalprojection":{"width":200,"height":200}},"objects":[{"particle":"particles/root.json","origin":"100 100 0","scale":"2 1 1"}]}"#);
    write("particles/root.json",br#"{"maxcount":8,"material":"materials/root.json","starttime":1,"emitter":[{"name":"boxrandom","distancemax":0,"rate":1}],"initializer":[{"name":"lifetimerandom","min":0.25,"max":0.25},{"name":"sizerandom","min":80,"max":80},{"name":"colorrandom","min":"51 0 0","max":"51 0 0"}],"operator":[],"children":[{"name":"particles/child.json","origin":"20 10 0","angles":"0 0 0.7853981633974483"}]}"#);
    write("particles/child.json",br#"{"maxcount":16,"material":"materials/child.json","starttime":3,"emitter":[{"name":"boxrandom","distancemax":0,"rate":1}],"initializer":[{"name":"lifetimerandom","min":10,"max":10},{"name":"sizerandom","min":40,"max":40},{"name":"colorrandom","min":"0 51 0","max":"0 51 0"}],"operator":[],"children":[]}"#);
    write(
        "materials/root.json",
        br#"{"passes":[{"shader":"genericparticle","blending":"additive","textures":["root"]}]}"#,
    );
    write(
        "materials/child.json",
        br#"{"passes":[{"shader":"genericparticle","blending":"additive","textures":["child"]}]}"#,
    );
    write(
        "shaders/genericparticle.vert",
        include_bytes!("../../../wlr-content/src/shader/reference/genericparticle.vert"),
    );
    write(
        "shaders/genericparticle.frag",
        include_bytes!("../../../wlr-content/src/shader/reference/genericparticle.frag"),
    );
    for (name, width) in [("root", 1u32), ("child", 2u32)] {
        let mut texture = b"TEXV0005\0TEXI0001\0".to_vec();
        for value in [0u32, 2, width, 1, width, 1, 0] {
            texture.extend_from_slice(&value.to_le_bytes());
        }
        texture.extend_from_slice(b"TEXB0001\0");
        for value in [1u32, 1, width, 1, width * 4] {
            texture.extend_from_slice(&value.to_le_bytes());
        }
        texture.extend(std::iter::repeat_n(255, width as usize * 4));
        write(&format!("materials/{name}.tex"), &texture);
    }
    let scene = wlr_content::load_scene(&fixture.0, None).unwrap();
    assert_eq!(scene.particles.len(), 2);
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit compound sprite offscreen gate");
    let mut renderer =
        crate::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let first = renderer
        .capture(&gpu, [200, 200], Duration::ZERO, 0)
        .unwrap();
    let later = renderer
        .capture(&gpu, [200, 200], Duration::from_millis(500), 0)
        .unwrap();
    assert_eq!(
        first,
        renderer
            .capture(&gpu, [200, 200], Duration::ZERO, 0)
            .unwrap(),
        "backward graph replay"
    );
    for (pixels, parent_alive) in [(&first, true), (&later, false)] {
        let mut checked = 0;
        for y in 0..200 {
            for x in 0..200 {
                let dx = (x as f64 + 0.5 - 100.).abs();
                let dy = (y as f64 + 0.5 - 100.).abs();
                let parent = if dx < 38. && dy < 18. {
                    Some(true)
                } else if dx > 42. || dy > 22. {
                    Some(false)
                } else {
                    None
                };
                // Independent inverse of parent S(2,1) then child Rz(+pi/4) in
                // the Y-up scene: the child centre (+10 scene Y) is raster row 90
                // and its quad turns counterclockwise (decision `particles/sprite-extent-turns-with-layer`).
                let a = (x as f64 + 0.5 - 140.) / 2.;
                let b = 90. - (y as f64 + 0.5);
                let c = std::f64::consts::FRAC_1_SQRT_2;
                let u = (c * (a + b)).abs();
                let v = (c * (a - b)).abs();
                let child = if u < 9. && v < 4. {
                    Some(true)
                } else if u > 11. || v > 6. {
                    Some(false)
                } else {
                    None
                };
                if let (Some(parent), Some(child)) = (parent, child) {
                    let expected = [
                        if parent && parent_alive { 51 } else { 0 },
                        if child { 153 } else { 0 },
                        0,
                        255,
                    ];
                    let offset = (y * 200 + x) * 4;
                    assert_eq!(
                        &pixels[offset..offset + 4],
                        &expected,
                        "parent alive={parent_alive},pixel {x},{y}"
                    );
                    checked += 1;
                }
            }
        }
        assert!(
            checked > 37_000,
            "independent affine mask coverage: {checked}"
        );
    }
    assert_ne!(
        first, later,
        "parent particle death is visible while static child remains"
    );
}
