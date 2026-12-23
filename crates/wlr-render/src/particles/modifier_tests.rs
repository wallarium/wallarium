use super::*;

struct Fixture(std::path::PathBuf);

impl Fixture {
    fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let fixture = Self(std::env::temp_dir().join(format!(
            "wlr-modifier-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )));
        for directory in ["particles", "materials", "shaders"] {
            std::fs::create_dir_all(fixture.0.join(directory)).unwrap();
        }
        fixture.write(
            "project.json",
            br#"{"type":"scene","file":"scene.json","title":"Leaf modifiers"}"#,
        );
        fixture.write("particles/root.json", br#"{"maxcount":1,"material":"materials/root.json","emitter":[{"name":"sphererandom","distancemax":0,"rate":1}],"initializer":[{"name":"lifetimerandom","min":4,"max":4},{"name":"alpharandom","min":0.2,"max":0.2},{"name":"sizerandom","min":80,"max":80}],"operator":[{"name":"alphafade","fadeintime":0.25,"fadeouttime":0.75}]}"#);
        fixture.write("materials/root.json", br#"{"passes":[{"shader":"genericparticle","blending":"additive","textures":["root"]}]}"#);
        fixture.write(
            "shaders/genericparticle.vert",
            include_bytes!("../../../wlr-content/src/shader/reference/genericparticle.vert"),
        );
        fixture.write(
            "shaders/genericparticle.frag",
            include_bytes!("../../../wlr-content/src/shader/reference/genericparticle.frag"),
        );
        let mut texture = b"TEXV0005\0TEXI0001\0".to_vec();
        for value in [0u32, 2, 2, 1, 2, 1, 0] {
            texture.extend_from_slice(&value.to_le_bytes());
        }
        texture.extend_from_slice(b"TEXB0001\0");
        for value in [1u32, 1, 2, 1, 8] {
            texture.extend_from_slice(&value.to_le_bytes());
        }
        texture.extend_from_slice(&[255; 8]);
        fixture.write("materials/root.tex", &texture);
        fixture
    }

    fn write(&self, name: &str, bytes: &[u8]) {
        std::fs::write(self.0.join(name), bytes).unwrap();
    }

    fn load(&self, overrides: &str) -> Scene {
        self.write("scene.json", format!(r#"{{"general":{{"orthogonalprojection":{{"width":200,"height":200}}}},"objects":[{{"particle":"particles/root.json","origin":"50 100 0","instanceoverride":{overrides}}},{{"particle":"particles/root.json","origin":"150 100 0","instanceoverride":{{"lifetime":1.5}}}}]}}"#).as_bytes());
        wlr_content::load_scene(&self.0, None).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn parsed_alpha_and_lifetime_follow_independent_seconds_and_fade_table() {
    let fixture = Fixture::new();
    for speed in [0.5, 2.] {
        let scene = fixture.load(&format!(
            r#"{{"alpha":0.5,"lifetime":1.5,"speed":{speed}}}"#
        ));
        let system = &scene.particles[0];
        assert_eq!(system.lifetime, [6.; 2]);
        assert_eq!(system.rate, 1.);
        assert_eq!(system.start_time, 0.);
        let mut simulation = Simulation::new(system, SEED).unwrap();
        for (age, expected) in [(0., 0.), (1.5, 0.1), (3., 0.1), (4.5, 0.1), (5.25, 0.05)] {
            let actual = simulation.particle(1, age).unwrap();
            assert!(
                (actual.color[3] - expected).abs() < 1e-7,
                "speed={speed}, age={age}"
            );
        }
        assert!(simulation.particle(1, 6.).is_none());
        assert!(
            simulation
                .snapshot(Duration::from_micros(999_999))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            simulation.snapshot(Duration::from_secs(1)).unwrap().len(),
            1
        );
    }
}

#[test]
fn effective_lifetime_controls_capacity_drop_death_replay_and_prewarm() {
    let fixture = Fixture::new();
    for (overrides, expiry) in [(r#"{"lifetime":0.5}"#, 3u64), (r#"{"lifetime":1}"#, 5)] {
        let mut scene = fixture.load(overrides);
        let system = &mut scene.particles[0];
        let mut incremental = Simulation::new(system, SEED).unwrap();
        assert!(
            incremental.pool.is_some(),
            "effective lifetime must select saturation path"
        );
        for second in 1..expiry {
            assert_eq!(
                incremental
                    .snapshot(Duration::from_secs(second))
                    .unwrap()
                    .len(),
                1
            );
            assert_eq!(
                incremental.pool.as_ref().unwrap().admitted,
                1,
                "full-pool births are dropped"
            );
        }
        let just_before = Duration::from_secs(expiry) - Duration::from_micros(1);
        assert_eq!(incremental.snapshot(just_before).unwrap().len(), 1);
        assert_eq!(incremental.pool.as_ref().unwrap().admitted, 1);
        let at_expiry = incremental.snapshot(Duration::from_secs(expiry)).unwrap();
        let pool = incremental.pool.as_ref().unwrap();
        assert_eq!(pool.admitted, 2);
        assert_eq!(pool.living.get(&2), Some(&Duration::from_secs(expiry)));
        assert!(!pool.living.contains_key(&1));
        assert_eq!(at_expiry, vec![incremental.particle(2, 0.).unwrap()]);
        let after = Duration::from_secs(expiry) + Duration::from_micros(1);
        let after_frame = incremental.snapshot(after).unwrap();
        let mut seek = Simulation::new(system, SEED).unwrap();
        assert_eq!(after_frame, seek.snapshot(after).unwrap());
        assert_eq!(
            seek.snapshot(just_before).unwrap(),
            incremental.snapshot(just_before).unwrap()
        );
        assert_eq!(
            seek.pool.as_ref().unwrap().admitted,
            1,
            "backward replay restores dropped ticks"
        );
        system.start_time = after.as_secs_f32();
        let mut prewarmed = Simulation::new(system, SEED).unwrap();
        // Use the rounded public f32 prewarm timestamp for the comparison too.
        assert_eq!(
            prewarmed.snapshot(Duration::ZERO).unwrap(),
            seek.snapshot(Duration::from_secs_f32(system.start_time))
                .unwrap()
        );
    }
    let mut system = super::tests::system();
    system.rate = 1.;
    system.max_count = 3;
    system.lifetime = [2.; 2];
    assert!(Simulation::new(&system, SEED).unwrap().pool.is_none());
    system.lifetime = [4.; 2];
    assert!(
        Simulation::new(&system, SEED).unwrap().pool.is_some(),
        "effective endpoint selects pool path"
    );
}

#[test]
fn opacity_multipliers_preserve_geometry_rng_and_invisible_lifecycle() {
    let mut system = super::tests::system();
    system.fade_in = 0.;
    system.fade_out = 1.;
    system.rotation_min = [-1.; 3];
    system.rotation_max = [1.; 3];
    for distribution in [
        None,
        Some(ParticleAlpha {
            min: 0.1,
            max: 0.8,
            exponent: 2.,
        }),
    ] {
        system.alpha = distribution;
        system.alpha_multiplier = 1.;
        let original = Simulation::new(&system, SEED).unwrap();
        for multiplier in [0., 0.3, 1.] {
            system.alpha_multiplier = multiplier;
            let mut modified = Simulation::new(&system, SEED).unwrap();
            for birth in 1..40 {
                let mut expected = original.particle(birth, 0.5).unwrap();
                expected.color[3] *= multiplier;
                assert_eq!(modified.particle(birth, 0.5).unwrap(), expected);
            }
            assert_eq!(
                modified.snapshot(Duration::from_secs(1)).unwrap().len(),
                10,
                "alpha zero does not suppress admission"
            );
            assert!(modified.particle(1, 2.).is_none());
        }
    }
}

#[test]
fn render_boundary_rejects_nonfinite_or_out_of_range_opacity_and_lifetime() {
    let mut system = super::tests::system();
    // Opacity above one is legal (the UNORM target clamps); the finite cap is 1e6.
    for invalid in [-0.1, 1.01e6, f32::NAN, f32::INFINITY] {
        system.alpha_multiplier = invalid;
        assert!(Simulation::new(&system, SEED).is_err());
    }
    system.alpha_multiplier = 0.;
    for invalid in [0., -1., 3600.01, f32::NAN, f32::INFINITY] {
        system.lifetime = [invalid; 2];
        assert!(Simulation::new(&system, SEED).is_err());
    }
}

#[test]
#[ignore = "requires Vulkan; parsed opacity/lifetime rectangular-mask and temporal controls"]
fn parsed_leaf_modifiers_composite_independent_opacity_masks_over_time() {
    let fixture = Fixture::new();
    let mut scene = fixture.load(r#"{"alpha":0.5,"lifetime":1.5}"#);
    scene.clear_color = [0., 0., 0., 1.];
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit P03 offscreen gate");
    eprintln!("P03 adapter: {:?}", gpu.adapter.get_info());
    let mut renderer =
        crate::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let mut first = None;
    for (millis, left, right) in [(2500, 26u8, 51u8), (6250, 13, 26), (2500, 26, 51)] {
        let pixels = renderer
            .capture(&gpu, [200, 200], Duration::from_millis(millis), 0)
            .unwrap();
        for y in 0..200 {
            for x in 0..200 {
                let dx_left = (x as f64 + 0.5 - 50.).abs();
                let dx_right = (x as f64 + 0.5 - 150.).abs();
                let dy = (y as f64 + 0.5 - 100.).abs();
                let expected = if dx_left < 18. && dy < 8. {
                    Some(left)
                } else if dx_right < 18. && dy < 8. {
                    Some(right)
                } else if (dx_left > 22. && dx_right > 22.) || dy > 12. {
                    Some(0)
                } else {
                    None
                };
                if let Some(expected) = expected {
                    let offset = (y * 200 + x) * 4;
                    for value in &pixels[offset..offset + 3] {
                        assert!(
                            value.abs_diff(expected) <= 1,
                            "time={millis}, pixel={x},{y}, expected={expected}"
                        );
                    }
                    assert_eq!(pixels[offset + 3], 255);
                }
            }
        }
        if millis == 2500 {
            if let Some(first) = &first {
                assert_eq!(&pixels, first, "backward seek restores exact pixels");
            } else {
                first = Some(pixels);
            }
        }
    }
}
