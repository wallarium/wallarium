//! Pinned Almamu assignment law; original-WE composition unverified.
use super::*;

fn change(start_time: f32, end_time: f32, start_value: f32, end_value: f32) -> ParticleSizeChange {
    ParticleSizeChange {
        start_time,
        end_time,
        start_value,
        end_value,
    }
}

#[test]
fn ordered_magic_torch_and_ember_tables_distinguish_assignment_from_products() {
    let magic = [change(0., 0.5, 0., 1.), change(0.5, 1., 1., 0.)];
    let torch = [change(0., 0.2, 0., 1.), change(0.2, 1., 1., 0.5)];
    let ember = [change(0.7, 1., 1., 0.)];
    let reversed_magic = [magic[1], magic[0]];
    let reversed_torch = [torch[1], torch[0]];
    for (operators, lives, expected) in [
        (
            magic.as_slice(),
            [0., 0.25, 0.5, 0.75, 1.],
            [1., 1., 1., 0.5, 0.],
        ),
        (
            reversed_magic.as_slice(),
            [0., 0.25, 0.5, 0.75, 1.],
            [0., 0.5, 1., 1., 1.],
        ),
        (
            torch.as_slice(),
            [0., 0.1, 0.2, 0.6, 1.],
            [1., 1., 1., 0.75, 0.5],
        ),
        (
            reversed_torch.as_slice(),
            [0., 0.1, 0.2, 0.6, 1.],
            [0., 0.5, 1., 1., 1.],
        ),
        (
            ember.as_slice(),
            [0., 0.5, 0.7, 0.85, 1.],
            [1., 1., 1., 0.5, 0.],
        ),
    ] {
        let mut system = super::tests::system();
        system.lifetime = [4.; 2];
        system.size = [80.; 2];
        system.size_changes = operators.to_vec();
        let simulation = Simulation::new(&system, SEED).unwrap();
        for (life, expected) in lives.into_iter().zip(expected) {
            let mut scale = 1.;
            for op in operators {
                scale = size_change(op, life);
            }
            assert!(
                (scale - expected).abs() < 1e-6,
                "life={life},operators={operators:?}"
            );
            if life < 1. {
                assert!(
                    (simulation.particle(1, life * 4.).unwrap().position_size[3] - 40. * expected)
                        .abs()
                        < 1e-4
                );
            }
        }
    }
    // Each component alone has its own full meaning, not just the last field.
    assert_eq!(size_change(&magic[0], 0.25), 0.5);
    assert_eq!(size_change(&magic[1], 0.25), 1.);
}

#[test]
fn equal_times_and_zero_size_preserve_life_capacity_replay_and_effective_clock() {
    let mut system = super::tests::system();
    system.rate = 1.;
    system.max_count = 1;
    system.lifetime = [4.; 2];
    system.size = [80.; 2];
    system.size_changes = vec![change(0.5, 0.5, 0., 1.)];
    for speed in [0.5, 2.] {
        system.speed = speed;
        let mut simulation = Simulation::new(&system, SEED).unwrap();
        for (age, size) in [(1.999_999, 0.), (2., 0.), (2.000_001, 40.)] {
            assert_eq!(simulation.particle(1, age).unwrap().position_size[3], size);
        }
        for second in [1, 2, 3, 4] {
            let frame = simulation.snapshot(Duration::from_secs(second)).unwrap();
            assert_eq!(frame.len(), 1);
            assert_eq!(
                simulation.pool.as_ref().unwrap().admitted,
                1,
                "zero size does not free capacity"
            );
        }
        assert_eq!(
            simulation.snapshot(Duration::from_secs(5)).unwrap().len(),
            1
        );
        assert_eq!(simulation.pool.as_ref().unwrap().admitted, 2);
        for time in [
            Duration::from_millis(3500),
            Duration::from_millis(1000),
            Duration::from_millis(5500),
        ] {
            let mut direct = Simulation::new(&system, SEED).unwrap();
            assert_eq!(
                simulation.snapshot(time).unwrap(),
                direct.snapshot(time).unwrap()
            );
        }
        let mut prewarmed = Simulation::new(&system, SEED).unwrap();
        prewarmed.start_time = 3.5;
        assert_eq!(
            prewarmed.snapshot(Duration::ZERO).unwrap(),
            simulation.snapshot(Duration::from_millis(3500)).unwrap()
        );
        system.lifetime = [2.; 2];
        let effective = Simulation::new(&system, SEED).unwrap();
        assert_eq!(effective.particle(1, 1.).unwrap().position_size[3], 0.);
        assert_eq!(
            effective.particle(1, 1.000_001).unwrap().position_size[3],
            40.
        );
        system.lifetime = [4.; 2];
    }
    let step = change(0.5, 0.5, 2., 0.25);
    for (life, expected) in [(0.499_999, 2.), (0.5, 2.), (0.500_001, 0.25)] {
        assert_eq!(size_change(&step, life), expected);
    }
}

#[test]
fn biased_size_uses_one_existing_draw_and_exponent_one_keeps_exact_legacy_stream() {
    for (sample, expected) in [(0., 50.), (0.5, 62.5), (1., 450.)] {
        assert_eq!(biased_size([50., 450.], 5., sample), expected);
    }
    let mut system = super::tests::system();
    system.size = [50., 450.];
    system.size_multiplier = 2.;
    system.color_min = [0.1, 0.2, 0.3];
    system.color_max = [0.8, 0.9, 1.];
    system.rotation_min = [-1.; 3];
    system.rotation_max = [1.; 3];
    system.alpha = Some(ParticleAlpha {
        min: 0.1,
        max: 0.9,
        exponent: 2.,
    });
    let legacy = Simulation::new(&system, SEED)
        .unwrap()
        .particle(1, 0.5)
        .unwrap();
    // Independent five-draw SplitMix64 table: size sample0x3f09707e,
    // old range50..450 gives264.74908447265625, rounded to this f32 literal.
    assert_eq!(legacy.position_size[3], 264.74908);
    system.size = [450., 50.];
    assert_eq!(
        Simulation::new(&system, SEED)
            .unwrap()
            .particle(1, 0.5)
            .unwrap(),
        legacy
    );
    system.size = [50., 450.];
    system.size_exponent = 5.;
    let biased = Simulation::new(&system, SEED)
        .unwrap()
        .particle(1, 0.5)
        .unwrap();
    assert!((biased.position_size[3] - 67.8409).abs() < 2e-5);
    assert_eq!(&biased.position_size[..3], &legacy.position_size[..3]);
    assert_eq!(biased.color, legacy.color);
    assert_eq!(biased.rotation, legacy.rotation);
    system.size_exponent = 1.;
    system.size_changes = vec![change(0., 1., 1., 1.)];
    assert_eq!(
        Simulation::new(&system, SEED)
            .unwrap()
            .particle(1, 0.5)
            .unwrap(),
        legacy,
        "identity does not add RNG draws or alter birth size"
    );
}

#[test]
fn direct_dto_limits_check_all_operators_before_copy_or_half_size_multiplication() {
    let mut system = super::tests::system();
    system.size_changes = vec![change(0., 1., 1., 1.); 65];
    assert!(Simulation::new(&system, SEED).is_err());
    for invalid in [
        change(-0.1, 1., 1., 0.),
        change(0.8, 0.2, 1., 0.),
        change(0., 1., -1., 0.),
        change(0., 1., 1., f32::NAN),
        change(0., f32::INFINITY, 1., 0.),
        change(0., 1., 1_000_001., 0.),
    ] {
        system.size_changes = vec![invalid];
        assert!(Simulation::new(&system, SEED).is_err());
    }
    system.size_changes = vec![change(0., 1., 1., 1.)];
    system.size = [1_000_000.; 2];
    system.size_multiplier = 1_000_000.;
    let boundary = Simulation::new(&system, SEED)
        .unwrap()
        .particle(1, 0.5)
        .unwrap();
    assert_eq!(boundary.position_size[3], 500_000_000_000_f32);
    for invalid in [change(0., 1., 2., 1.), change(0., 1., 1., 2.)] {
        system.size_changes = vec![invalid, change(0., 1., 1., 1.)];
        assert!(
            Simulation::new(&system, SEED).is_err(),
            "last-wins does not hide an invalid earlier endpoint"
        );
    }
    system.size_changes.clear();
    for invalid in [0., -1., 1_000_001., f32::NAN, f32::INFINITY] {
        system.size_exponent = invalid;
        assert!(Simulation::new(&system, SEED).is_err());
    }
    system.size = [450., 50.];
    system.size_exponent = 5.;
    assert!(Simulation::new(&system, SEED).is_err());
    system.size_exponent = 1.;
    assert!(Simulation::new(&system, SEED).is_ok());
}

const MAGIC: &str = r#"[{"name":"sizechange","endtime":0.5,"startvalue":0,"endvalue":1},{"name":"sizechange","starttime":0.5}]"#;
const REVERSED: &str = r#"[{"name":"sizechange","starttime":0.5},{"name":"sizechange","endtime":0.5,"startvalue":0,"endvalue":1}]"#;
const GROW: &str =
    r#"[{"name":"sizechange","starttime":0.5,"endtime":0.5,"startvalue":0,"endvalue":1}]"#;

struct Fixture(std::path::PathBuf);
impl Fixture {
    fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let fixture = Self(std::env::temp_dir().join(format!(
            "wlr-sizechange-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )));
        for directory in ["particles", "materials", "shaders"] {
            std::fs::create_dir_all(fixture.0.join(directory)).unwrap();
        }
        fixture.write(
            "project.json",
            br#"{"type":"scene","file":"scene.json","title":"Ordered size lifecycle"}"#,
        );
        fixture.write("materials/root.json",br#"{"passes":[{"shader":"genericparticle","blending":"additive","textures":["root"]}]}"#);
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
        for (name, ops, color) in [
            ("magic", MAGIC, "255 0 0"),
            ("reversed", REVERSED, "0 255 0"),
            ("grow", GROW, "0 0 255"),
            ("control", "[]", "128 128 128"),
        ] {
            fixture.write(&format!("particles/{name}.json"),format!(r#"{{"maxcount":1,"material":"materials/root.json","starttime":5,"emitter":[{{"name":"sphererandom","distancemax":0,"rate":0.25}}],"initializer":[{{"name":"lifetimerandom","min":4,"max":4}},{{"name":"sizerandom","min":80,"max":80}},{{"name":"colorrandom","min":"{color}","max":"{color}"}}],"operator":{ops}}}"#).as_bytes());
        }
        fixture.write("scene.json",br#"{"general":{"orthogonalprojection":{"width":200,"height":200}},"objects":[{"particle":"particles/magic.json","origin":"50 50 0","instanceoverride":{"size":2}},{"particle":"particles/reversed.json","origin":"150 50 0","instanceoverride":{"size":2}},{"particle":"particles/grow.json","origin":"50 150 0","instanceoverride":{"size":2}},{"particle":"particles/control.json","origin":"150 150 0"}]}"#);
        fixture
    }
    fn write(&self, name: &str, bytes: &[u8]) {
        std::fs::write(self.0.join(name), bytes).unwrap();
    }
    fn load(&self) -> Scene {
        wlr_content::load_scene(&self.0, None).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn parsed_lifecycle_masks_have_literal_extents_and_zero_size_reappears_without_rebirth() {
    let fixture = Fixture::new();
    let scene = fixture.load();
    assert_eq!(scene.particles[0].size_changes.len(), 2);
    assert_eq!(scene.particles[1].size_changes.len(), 2);
    for (index, expected) in [[80., 40.], [40., 80.], [0., 80.], [40., 40.]]
        .into_iter()
        .enumerate()
    {
        let mut simulation = Simulation::new(&scene.particles[index], SEED).unwrap();
        for (second, size) in [(0, expected[0]), (2, expected[1])] {
            let frame = simulation.snapshot(Duration::from_secs(second)).unwrap();
            assert_eq!(frame.len(), 1);
            assert_eq!(frame[0].position_size[3], size);
        }
    }
    for speed in [0.5, 2.] {
        fixture.write("scene.json",format!(r#"{{"general":{{"orthogonalprojection":{{"width":200,"height":200}}}},"objects":[{{"particle":"particles/magic.json","instanceoverride":{{"size":2,"lifetime":0.5,"speed":{speed}}}}}]}}"#).as_bytes());
        let scene = fixture.load();
        let particle = &scene.particles[0];
        assert_eq!(particle.lifetime, [2.; 2]);
        assert_eq!(particle.rate, 0.25);
        assert_eq!(particle.start_time, 5.);
        let simulation = Simulation::new(particle, SEED).unwrap();
        for (age, width) in [(0.5, 80.), (1.5, 40.)] {
            assert_eq!(simulation.particle(1, age).unwrap().position_size[3], width);
        }
        assert!(simulation.particle(1, 2.).is_none());
    }
}

#[test]
#[ignore = "requires Vulkan; ordered sizechange masks, reversed list, zero-size reappearance and exact replay"]
fn ordered_sizechange_composites_independent_rectangular_masks_and_untouched_control() {
    let fixture = Fixture::new();
    let mut scene = fixture.load();
    scene.clear_color = [0., 0., 0., 1.];
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit P05 offscreen gate");
    eprintln!("P05 capability: pinned Almamu assignment law; original-WE composition unverified");
    eprintln!("P05 adapter: {:?}", gpu.adapter.get_info());
    let mut renderer =
        crate::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let mut first = None;
    for second in [0, 2, 0] {
        let pixels = renderer
            .capture(&gpu, [200, 200], Duration::from_secs(second), 0)
            .unwrap();
        let widths = if second == 0 {
            [80., 40., 0.]
        } else {
            [40., 80., 80.]
        };
        for y in 0..200 {
            for x in 0..200 {
                let mut expected = [0u8, 0, 0, 255];
                let mut boundary = false;
                // Scene origins are Y-up (decision `particles/center-mirror-both-cameras`): origin y 50 is raster row 150.
                for (index, (cx, cy)) in [(50., 150.), (150., 150.), (50., 50.)]
                    .into_iter()
                    .enumerate()
                {
                    let width = widths[index];
                    if width == 0. {
                        continue;
                    }
                    let dx = (x as f64 + 0.5 - cx).abs();
                    let dy = (y as f64 + 0.5 - cy).abs();
                    if dx < width * 0.5 - 2. && dy < width * 0.25 - 2. {
                        expected[index] = 255;
                    } else if dx <= width * 0.5 + 2. && dy <= width * 0.25 + 2. {
                        boundary = true;
                    }
                }
                let dx = (x as f64 + 0.5 - 150.).abs();
                let dy = (y as f64 + 0.5 - 50.).abs();
                if dx < 18. && dy < 8. {
                    expected[..3].fill(128);
                } else if dx <= 22. && dy <= 12. {
                    boundary = true;
                }
                if !boundary {
                    let offset = (y * 200 + x) * 4;
                    for channel in 0..4 {
                        assert!(
                            pixels[offset + channel].abs_diff(expected[channel]) <= 1,
                            "time={second},pixel={x},{y},expected={expected:?}"
                        );
                    }
                }
            }
        }
        if second == 0 {
            if let Some(first) = &first {
                assert_eq!(&pixels, first, "exact ordered lifecycle replay");
            } else {
                first = Some(pixels);
            }
        }
    }
}
