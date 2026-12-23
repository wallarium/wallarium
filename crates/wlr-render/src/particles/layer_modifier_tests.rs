//! Static layer overrides: declared compatibility policy; WE propagation unverified.
use super::*;

struct Fixture(std::path::PathBuf);
impl Fixture {
    fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let fixture = Self(std::env::temp_dir().join(format!(
            "wlr-layer-modifiers-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )));
        for directory in ["particles", "materials", "shaders"] {
            std::fs::create_dir_all(fixture.0.join(directory)).unwrap();
        }
        fixture.write(
            "project.json",
            br#"{"type":"scene","file":"scene.json","title":"Static layer policy"}"#,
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
        fixture.node(
            "root",
            (2, 4., 2., 0.),
            r#"[{"name":"particles/child.json","origin":"60 0 0"}]"#,
        );
        fixture.node(
            "child",
            (3, 2., 4., 1.),
            r#"[{"name":"particles/grand.json","origin":"0 80 0"}]"#,
        );
        fixture.node("grand", (4, 1., 6., 3.), "[]");
        fixture.node("untreated", (2, 4., 2., 0.), "[]");
        fixture
    }
    fn write(&self, name: &str, bytes: &[u8]) {
        std::fs::write(self.0.join(name), bytes).unwrap();
    }
    fn node(&self, name: &str, profile: (u32, f32, f32, f32), children: &str) {
        let (capacity, rate, lifetime, prewarm) = profile;
        self.write(&format!("particles/{name}.json"),format!(r#"{{"maxcount":{capacity},"material":"materials/root.json","starttime":{prewarm},"emitter":[{{"name":"sphererandom","distancemax":0,"rate":{rate}}}],"initializer":[{{"name":"lifetimerandom","min":{lifetime},"max":{lifetime}}},{{"name":"alpharandom","min":0.2,"max":0.2}},{{"name":"sizerandom","min":40,"max":40}},{{"name":"colorrandom","min":"204 153 102","max":"204 153 102"}},{{"name":"velocityrandom","min":"8 0 0","max":"8 0 0"}}],"operator":[{{"name":"alphafade","fadeintime":0.25,"fadeouttime":0.75}}],"children":{children}}}"#).as_bytes());
    }
    fn load(&self, modifiers: &str) -> Scene {
        self.write("scene.json",format!(r#"{{"general":{{"orthogonalprojection":{{"width":200,"height":200}}}},"objects":[{{"particle":"particles/root.json","origin":"40 40 0","scale":"2 1 1","instanceoverride":{modifiers}}},{{"particle":"particles/untreated.json","origin":"40 160 0"}}]}}"#).as_bytes());
        wlr_content::load_scene(&self.0, None).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const FACTORS: &str = r#"{"alpha":0.5,"lifetime":1.5,"count":1.5,"rate":0.5,"size":2,"speed":0.5,"colorn":"0.25 0.5 0.75"}"#;

#[test]
fn parsed_graph_applies_literal_factors_once_to_size_color_velocity_and_fade() {
    let fixture = Fixture::new();
    let scene = fixture.load(FACTORS);
    for (index, age) in [1., 2., 3.].into_iter().enumerate() {
        let simulation = Simulation::new(&scene.particles[index], SEED).unwrap();
        let instance = simulation.particle(1, age).unwrap();
        assert_eq!(instance.position_size, [4. * age, 0., 0., 40.]);
        for (actual, expected) in instance.color.into_iter().zip([0.25, 0.5, 0.75, 0.1]) {
            assert!((actual - expected).abs() < 1e-7, "node={index}");
        }
        assert_eq!(instance.rotation, [0.; 4]);
    }
    let untreated = Simulation::new(&scene.particles[3], SEED).unwrap();
    assert_eq!(
        untreated.particle(1, 1.).unwrap().position_size,
        [8., 0., 0., 20.]
    );
    for (actual, expected) in untreated
        .particle(1, 1.)
        .unwrap()
        .color
        .into_iter()
        .zip([0.8, 0.6, 0.4, 0.2])
    {
        assert!((actual - expected).abs() < 1e-7);
    }
}

#[test]
fn independent_clocks_and_effective_saturated_lifetime_survive_partition_seek_and_prewarm() {
    let fixture = Fixture::new();
    let scene = fixture.load(FACTORS);
    let mut simulations: Vec<_> = scene.particles[..3]
        .iter()
        .map(|p| Simulation::new(p, SEED).unwrap())
        .collect();
    for (micros, counts) in [
        (0, [0, 1, 1]),
        (499_999, [0, 1, 1]),
        (500_000, [1, 1, 1]),
        (1_000_000, [2, 2, 2]),
        (2_000_000, [3, 3, 2]),
    ] {
        for (index, simulation) in simulations.iter_mut().enumerate() {
            assert_eq!(
                simulation
                    .snapshot(Duration::from_micros(micros))
                    .unwrap()
                    .len(),
                counts[index],
                "node={index},time={micros}"
            );
        }
    }
    let before = Duration::from_micros(3_499_999);
    let boundary = Duration::from_millis(3500);
    simulations[0].snapshot(before).unwrap();
    assert_eq!(simulations[0].pool.as_ref().unwrap().admitted, 3);
    simulations[0].snapshot(boundary).unwrap();
    let pool = simulations[0].pool.as_ref().unwrap();
    assert_eq!(pool.admitted, 4);
    assert_eq!(pool.living.get(&4), Some(&boundary));
    assert!(!pool.living.contains_key(&1));
    for time in [
        Duration::from_micros(3_500_001),
        Duration::from_secs(4),
        Duration::from_millis(500),
    ] {
        for (index, simulation) in simulations.iter_mut().enumerate() {
            let mut fresh = Simulation::new(&scene.particles[index], SEED).unwrap();
            assert_eq!(
                simulation.snapshot(time).unwrap(),
                fresh.snapshot(time).unwrap(),
                "node={index},time={time:?}"
            );
        }
    }
    let mut zero_prewarm = Simulation::new(&scene.particles[2], SEED).unwrap();
    zero_prewarm.start_time = 0.;
    assert_eq!(
        simulations[2].snapshot(Duration::ZERO).unwrap(),
        zero_prewarm.snapshot(Duration::from_secs(3)).unwrap(),
        "grandchild prewarm3 is neither parent+child sum nor a layer-scaled time"
    );
}

#[test]
fn alpha_zero_keeps_all_node_admissions_but_rate_zero_keeps_them_all_empty() {
    let fixture = Fixture::new();
    for (factors, counts) in [
        (
            r#"{"alpha":0,"count":1.5,"lifetime":1.5,"rate":0.5}"#,
            [3, 3, 2],
        ),
        (r#"{"rate":0,"alpha":0.5}"#, [0, 0, 0]),
    ] {
        let scene = fixture.load(factors);
        for (index, particle) in scene.particles[..3].iter().enumerate() {
            let mut simulation = Simulation::new(particle, SEED).unwrap();
            let frame = simulation.snapshot(Duration::from_secs(2)).unwrap();
            assert_eq!(frame.len(), counts[index]);
            assert!(frame.iter().all(|p| p.color[3] == 0.));
        }
        let mut untreated = Simulation::new(&scene.particles[3], SEED).unwrap();
        assert_eq!(untreated.snapshot(Duration::from_secs(2)).unwrap().len(), 2);
    }
}

#[test]
#[ignore = "requires Vulkan; declared static-layer policy across all nodes and untreated control"]
fn static_layer_policy_composites_all_nodes_with_distinct_rectangles_and_exact_replay() {
    let fixture = Fixture::new();
    for (name, color, children) in [
        (
            "root",
            "255 0 0",
            r#"[{"name":"particles/child.json","origin":"60 0 0"}]"#,
        ),
        (
            "child",
            "0 255 0",
            r#"[{"name":"particles/grand.json","origin":"0 80 0"}]"#,
        ),
        ("grand", "0 0 255", "[]"),
        ("untreated", "255 255 255", "[]"),
    ] {
        let (lifetime, rate, prewarm) = if name == "untreated" {
            (6., 1. / 6., 7.)
        } else {
            (4., 1., 3.)
        };
        fixture.write(&format!("particles/{name}.json"),format!(r#"{{"maxcount":1,"material":"materials/root.json","starttime":{prewarm},"emitter":[{{"name":"sphererandom","distancemax":0,"rate":{rate}}}],"initializer":[{{"name":"lifetimerandom","min":{lifetime},"max":{lifetime}}},{{"name":"sizerandom","min":40,"max":40}},{{"name":"colorrandom","min":"{color}","max":"{color}"}}],"operator":[{{"name":"alphafade","fadeintime":0,"fadeouttime":0.5}}],"children":{children}}}"#).as_bytes());
    }
    let mut scene = fixture.load(r#"{"alpha":0.5,"lifetime":1.5,"count":1.5,"rate":0.5,"size":2}"#);
    scene.clear_color = [0., 0., 0., 1.];
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit P04 offscreen gate");
    eprintln!(
        "P04 capability: static layer overrides: declared compatibility policy; WE propagation unverified"
    );
    eprintln!("P04 adapter: {:?}", gpu.adapter.get_info());
    let mut renderer =
        crate::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let mut first = None;
    for (second, intensity, control_intensity) in [(0, 128u8, 255u8), (3, 85, 170), (0, 128, 255)] {
        let pixels = renderer
            .capture(&gpu, [200, 200], Duration::from_secs(second), 0)
            .unwrap();
        for y in 0..200 {
            for x in 0..200 {
                let mut expected = [0u8, 0, 0, 255];
                let mut boundary = false;
                // Scene origins are Y-up (decision `particles/center-mirror-both-cameras`): origin y 40 is raster row 160.
                for (cx, cy, halfwidth, halfheight, channel, value) in [
                    (40., 160., 40., 10., 0, intensity),
                    (160., 160., 40., 10., 1, intensity),
                    (160., 80., 40., 10., 2, intensity),
                ] {
                    let dx = (x as f64 + 0.5 - cx).abs();
                    let dy = (y as f64 + 0.5 - cy).abs();
                    if dx < halfwidth - 2. && dy < halfheight - 2. {
                        expected[channel] = value;
                    } else if dx <= halfwidth + 2. && dy <= halfheight + 2. {
                        boundary = true;
                    }
                }
                let dx = (x as f64 + 0.5 - 40.).abs();
                let dy = (y as f64 + 0.5 - 40.).abs();
                if dx < 8. && dy < 3. {
                    expected[..3].fill(control_intensity);
                } else if dx <= 12. && dy <= 7. {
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
                assert_eq!(&pixels, first, "exact graph replay");
            } else {
                first = Some(pixels);
            }
        }
    }
}
