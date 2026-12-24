//! Particle placement and motion follow Wallpaper Engine's Y-up scene axis
//! (Winter Comfy 2282120494: snow with velocity -Y falls from the top).
use super::*;

struct Fixture(std::path::PathBuf);
impl Fixture {
    fn new(origin: &str, velocity: &str, flags: u32) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let fixture = Self(std::env::temp_dir().join(format!(
            "wlr-scene-axis-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )));
        for directory in ["particles", "materials", "shaders"] {
            std::fs::create_dir_all(fixture.0.join(directory)).unwrap();
        }
        fixture.write(
            "project.json",
            br#"{"type":"scene","file":"scene.json","title":"Scene axis"}"#,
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
        fixture.write("particles/dot.json",format!(r#"{{"maxcount":1,"flags":{flags},"material":"materials/root.json","starttime":5,"emitter":[{{"name":"sphererandom","distancemax":0,"rate":0.25}}],"initializer":[{{"name":"lifetimerandom","min":4,"max":4}},{{"name":"sizerandom","min":20,"max":20}},{{"name":"colorrandom","min":"255 0 0","max":"255 0 0"}},{{"name":"velocityrandom","min":"{velocity}","max":"{velocity}"}}],"operator":[{{"name":"movement","gravity":"0 0 0"}}]}}"#).as_bytes());
        fixture.write("scene.json",format!(r#"{{"general":{{"orthogonalprojection":{{"width":200,"height":200}},"clearcolor":"0 0 0"}},"objects":[{{"particle":"particles/dot.json","origin":"{origin}"}}]}}"#).as_bytes());
        fixture
    }
    fn write(&self, name: &str, bytes: &[u8]) {
        std::fs::write(self.0.join(name), bytes).unwrap();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Centroid (column, row; top-left raster) of red pixels.
fn red_centroid(pixels: &[u8], size: u32) -> [f64; 2] {
    let (mut sum, mut count) = ([0.; 2], 0.);
    for (index, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
        if pixel[0] > 128 && pixel[1] < 64 {
            sum[0] += (index as u32 % size) as f64 + 0.5;
            sum[1] += (index as u32 / size) as f64 + 0.5;
            count += 1.;
        }
    }
    assert!(count > 0., "particle visible");
    [sum[0] / count, sum[1] / count]
}

#[test]
#[ignore = "requires Vulkan; Y-up scene origin and -Y velocity fall on the raster"]
fn origin_is_y_up_and_negative_velocity_falls() {
    // Scene origin (100, 150) is 150 above the bottom: raster row 50.
    let fixture = Fixture::new("100 150 0", "0 -40 0", 0);
    let scene = wlr_content::load_scene(&fixture.0, None).unwrap();
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit offscreen gate");
    let mut renderer =
        crate::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let at = |renderer: &mut crate::SceneRenderer, millis| {
        let pixels = renderer
            .capture(&gpu, [200, 200], Duration::from_millis(millis), 0)
            .unwrap();
        red_centroid(&pixels, 200)
    };
    // Prewarmed by 5 s at rate 0.25 and lifetime 4: the one live particle is
    // 1 s old at t=0 and 2 s old at t=1 (the ordered-sizechange fixture law).
    let early = at(&mut renderer, 0);
    let late = at(&mut renderer, 1000);
    assert!((early[0] - 100.).abs() < 2., "column {early:?}");
    // Born at row 50, 40 scene px/s downward: rows 90 and 130. The mirrored
    // upstream axis gave rows 110 and 70 (born at 150, rising).
    assert!((early[1] - 90.).abs() < 3., "t=0: {early:?}");
    assert!((late[1] - 130.).abs() < 3., "fell 40 rows by t=1: {late:?}");
}

#[test]
#[ignore = "requires Vulkan; the perspective camera sees the same Y-up scene"]
fn perspective_system_falls_and_sits_at_its_origin_like_an_orthographic_one() {
    // The engine's snowperspective (emitter 550 above, velocity -Y) falls
    // from the top of an unrotated layer (2068918000, 1592285120). The z=1000 perspective camera shrinks scene units: -200/s is ~40 rows/s here.
    let fixture = Fixture::new("100 350 0", "0 -200 0", 4);
    let scene = wlr_content::load_scene(&fixture.0, None).unwrap();
    assert!(scene.particles[0].perspective);
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit offscreen gate");
    let mut renderer =
        crate::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let mut at = |millis| {
        let pixels = renderer
            .capture(&gpu, [200, 200], Duration::from_millis(millis), 0)
            .unwrap();
        red_centroid(&pixels, 200)
    };
    let early = at(0);
    let late = at(1000);
    assert!((early[0] - 100.).abs() < 2., "column {early:?}");
    assert!(
        early[1] < 100.,
        "above the middle like its origin: {early:?}"
    );
    assert!(late[1] > early[1] + 20., "falls: {early:?} -> {late:?}");
}

/// Instance `rate` is the playback rate of the whole system, prewarm included.
#[test]
#[ignore = "requires Vulkan; the instance playback rate runs the system's clock"]
fn playback_rate_shows_the_system_at_its_own_time() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit offscreen gate");
    let frame = |rate: f32, millis| {
        let fixture = Fixture::new("100 150 0", "0 -40 0", 0);
        let mut scene: serde_json::Value =
            serde_json::from_slice(&std::fs::read(fixture.0.join("scene.json")).unwrap()).unwrap();
        scene["objects"][0]["instanceoverride"] = serde_json::json!({ "rate": rate });
        fixture.write("scene.json", &serde_json::to_vec(&scene).unwrap());
        let scene = wlr_content::load_scene(&fixture.0, None).unwrap();
        crate::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
            .unwrap()
            .capture(&gpu, [200, 200], Duration::from_millis(millis), 0)
            .unwrap()
    };
    // Prewarmed by 5 s: 2 · (0.5 + 5) = 6 + 5 and 0.5 · (7 + 5) = 1 + 5.
    let normal = frame(1., 1000);
    assert!(frame(1., 6000) == frame(2., 500), "twice as fast");
    assert!(normal == frame(0.5, 7000), "half speed");
    assert!(red_centroid(&normal, 200) != red_centroid(&frame(1., 1500), 200));
}

/// The laser of 2096386795: narrow sprites on rotated layers that converge on
/// one point only when the layer turns them counterclockwise.
#[test]
#[ignore = "requires Vulkan; the layer rotation turns the sprite quad counterclockwise"]
fn a_stretched_sprite_turns_with_its_layer() {
    let fixture = Fixture::new("100 100 0", "0 0 0", 0);
    let mut scene: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture.0.join("scene.json")).unwrap()).unwrap();
    scene["objects"][0]["scale"] = serde_json::json!("0.5 6 1");
    scene["objects"][0]["angles"] = serde_json::json!([0, 0, std::f32::consts::FRAC_PI_4]);
    fixture.write("scene.json", &serde_json::to_vec(&scene).unwrap());
    let scene = wlr_content::load_scene(&fixture.0, None).unwrap();
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit offscreen gate");
    let mut renderer =
        crate::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let pixels = renderer
        .capture(&gpu, [200, 200], Duration::ZERO, 0)
        .unwrap();
    let red = |x: usize, y: usize| pixels[(y * 200 + x) * 4] > 128;
    // The vertical sprite leans to the left: from bottom right to top left.
    assert!(red(100, 100) && red(90, 90) && red(110, 110));
    assert!(!red(110, 90) && !red(90, 110));
}

fn pointer_attraction_system() -> ParticleSystem {
    let mut system = super::tests::system();
    system.perspective = false;
    // The quarter turn maps local X onto scene Y. The translation puts the
    // orthographic emitter on raster row 116, below the cursor on row 50.
    system.placement.model = [
        [0., 2., 0., 0.],
        [-1., 0., 0., 0.],
        [0., 0., 1., 0.],
        [0., 16., 0., 1.],
    ];
    system.rate = 1.;
    system.max_count = 2;
    system.velocity_min = [0.; 3];
    system.velocity_max = [0.; 3];
    system.size = [16.; 2];
    system.color_min = [1., 0., 0.];
    system.color_max = system.color_min;
    system.fade_in = 0.;
    system.control_points.points[1].follows_pointer = true;
    system
        .control_points
        .attractions
        .push(wlr_content::ParticleControlPointAttract {
            control_point: 1,
            origin: [0.; 3],
            scale: 100.,
            threshold: 256.,
            before_movement: false,
        });
    system
}

fn assert_visible_pointer_attraction(gpu: &Gpu, system: ParticleSystem, emitter_row: f64) {
    const SIZE: [u32; 2] = [200, 200];
    const POINTER: [f64; 2] = [0.5, 0.25];
    const TIME: Duration = Duration::from_millis(1_500);

    let placement = system.placement;
    let scene = Scene {
        width: SIZE[0],
        height: SIZE[1],
        clear_color: [0., 0., 0., 1.],
        draw_order: None,
        particles: vec![system],
        images: Vec::new(),
        particle_atlases: Vec::new(),
        sounds: Vec::new(),
        property_animations: Vec::new(),
        property_modules: Vec::new(),
        bloom: None,
        parallax: None,
        camera_zoom: wlr_content::CameraZoom::ONE,
        shake: None,
    };
    let new = || {
        crate::SceneRenderer::new(gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
            .expect("pointer attraction scene")
    };
    let centroid = |renderer: &mut crate::SceneRenderer| {
        let pixels = renderer
            .capture(gpu, SIZE, TIME, 0)
            .expect("particle frame");
        red_centroid(&pixels, SIZE[0])
    };
    // Exactly one particle has spawned at t=1 s and stays at the emitter
    // without a pointer. A pointer moves only what comes after it, so the other
    // capture is of a scene that had it from the start.
    let baseline = centroid(&mut new());
    let mut renderer = new();
    renderer
        .set_camera_sample(Some(POINTER), SIZE)
        .expect("pointer sample above the emitter");
    let moved = centroid(&mut renderer);
    let cursor: [f64; 2] = std::array::from_fn(|axis| POINTER[axis] * f64::from(SIZE[axis]));
    let distance = |[x, y]: [f64; 2]| (x - cursor[0]).hypot(y - cursor[1]);

    assert!(
        (baseline[1] - emitter_row).abs() < 1. && cursor[1] < baseline[1],
        "expected the particle at row {emitter_row}, below the cursor {cursor:?}, got {baseline:?}"
    );
    assert!(
        moved[1] < baseline[1] - 1.,
        "particle must move up for {placement:?}: {baseline:?} -> {moved:?}"
    );
    assert!(
        distance(moved) < distance(baseline),
        "particle must approach {cursor:?}: {baseline:?} -> {moved:?}"
    );
}

#[test]
fn particle_pointer_visible_orthographic_local() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    assert_visible_pointer_attraction(&gpu, pointer_attraction_system(), 116.);
}

#[test]
fn particle_pointer_visible_orthographic_worldspace() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    for x_scale in [1., 0.] {
        let mut system = pointer_attraction_system();
        system.placement.worldspace = true;
        system.placement.model[0][1] *= x_scale;
        assert_visible_pointer_attraction(&gpu, system, 116.);
    }
}

#[test]
fn particle_pointer_visible_perspective_worldspace_with_singular_placement() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    let mut system = pointer_attraction_system();
    system.perspective = true;
    system.perspective_fov = 50_f32.to_radians();
    system.placement.worldspace = true;
    system.placement.model[0] = [0.; 4];
    // At z=0 the perspective camera (50° vertical FOV, z=1000) puts the
    // emitter's +16 Y (down, as in the orthographic cases above) at row
    // 100 + 16 * 100 / (1000 * tan(25°)) ≈ 103.4.
    assert_visible_pointer_attraction(&gpu, system, 103.4);
}
