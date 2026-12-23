//! Scene render graph: composition layers, cross-layer outputs, prefix reads
//! under bloom and native Tint blend modes. Oracles are literal pixels or
//! independent f64 equations, frozen before any GPU work.
use super::*;
use crate::scene_snapshot_tests::controls;
use crate::scene_thumbnail_gpu_tests::RED_COVER;
use std::time::Instant;
use wlr_content::shader::worker::ShaderCompileHost;
use wlr_content::{ImageSource, PassTexture, SceneDraw};

#[path = "../../wlr-content/tests/support/shader_host.rs"]
mod shader_host;

const EFFECT_VERTEX: &str = "attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 uv;void main(){uv=a_TexCoord;gl_Position=vec4(a_Position,1.0);}";
/// A screen-space compose pass: the quad covers the whole target and samples
/// the frame buffer at the layer's projected position (x, y, w), BGRA-swizzled.
const COMPOSE_VERTEX: &str = "uniform mat4 g_ModelViewProjectionMatrix;attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec3 v_Projected;void main(){vec4 clip=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);v_Projected=vec3(clip.x,clip.y,clip.w);gl_Position=vec4(a_TexCoord.x*2.0-1.0,a_TexCoord.y*2.0-1.0,0.0,1.0);}";
const COMPOSE_FRAGMENT: &str = "uniform sampler2D g_Texture0;varying vec3 v_Projected;void main(){vec2 ndc=v_Projected.xy/v_Projected.z;gl_FragColor=texSample2D(g_Texture0,ndc*0.5+vec2(0.5)).bgra;}";

const FLAT_VERTEX: &[u8] = br#"uniform mat4 g_ModelViewProjectionMatrix;
attribute vec3 a_Position;

#ifdef VERTEXCOLOR
attribute vec4 a_Color;
varying vec4 v_PointColor;
#endif

void main() {
#ifdef VERTEXCOLOR
    v_PointColor = a_Color;
#endif
    vec4 corner = vec4(a_Position, 1.0);
    gl_Position = mul(corner, g_ModelViewProjectionMatrix);
}
"#;

const FLAT_FRAGMENT: &[u8] = br#"uniform float g_Alpha;
uniform vec3 g_Color;

#ifdef VERTEXCOLOR
varying vec4 v_PointColor;
#endif

void main() {
    vec4 paint = vec4(g_Color, g_Alpha);
#ifdef VERTEXCOLOR
    paint = paint * v_PointColor;
#endif
    gl_FragColor = paint;
}
"#;

/// Distinct opaque pixels; multiples of 8 keep every channel exact.
fn pixel(x: u32, y: u32) -> [u8; 4] {
    [
        8 + 32 * x as u8,
        16 + 48 * y as u8,
        200 - 40 * x as u8 - 8 * y as u8,
        255,
    ]
}
fn pixels(width: u32, height: u32) -> Vec<u8> {
    (0..height)
        .flat_map(|y| (0..width).flat_map(move |x| pixel(x, y)))
        .collect()
}

fn image_fixture(fixture: &controls::Fixture, name: &str, extent: [u32; 2], rgba: &[u8]) {
    fixture
        .write(
            &format!("models/{name}.json"),
            format!(
                "{{\"material\":\"materials/{name}.json\",\"width\":{},\"height\":{}}}",
                extent[0], extent[1]
            )
            .as_bytes(),
        )
        .unwrap();
    fixture
        .write(
            &format!("materials/{name}.json"),
            format!("{{\"passes\":[{{\"shader\":\"genericimage2\",\"textures\":[\"{name}\"]}}]}}")
                .as_bytes(),
        )
        .unwrap();
    fixture
        .write(
            &format!("materials/{name}.tex"),
            &controls::tex(extent, extent, rgba),
        )
        .unwrap();
}

fn effect_fixture(fixture: &controls::Fixture, name: &str, body: &str) {
    fixture
        .write(
            &format!("effects/{name}/effect.json"),
            format!("{{\"passes\":[{{\"material\":\"materials/{name}.json\"}}]}}").as_bytes(),
        )
        .unwrap();
    fixture
        .write(
            &format!("materials/{name}.json"),
            format!("{{\"passes\":[{{\"shader\":\"{name}\"}}]}}").as_bytes(),
        )
        .unwrap();
    fixture
        .write(&format!("shaders/{name}.vert"), EFFECT_VERTEX.as_bytes())
        .unwrap();
    fixture
        .write(
            &format!("shaders/{name}.frag"),
            format!(
                "varying vec2 uv;uniform sampler2D g_Texture0;uniform sampler2D g_Texture1;void main(){{gl_FragColor={body};}}"
            )
            .as_bytes(),
        )
        .unwrap();
}

fn load(fixture: &controls::Fixture, scene: serde_json::Value) -> Result<Scene, String> {
    fixture
        .write("scene.json", &serde_json::to_vec(&scene).unwrap())
        .unwrap();
    let worker = controls::worker()?;
    fixture
        .load(
            &wlr_shader_worker::ShaderWorkerLauncher::new(&worker),
            Instant::now() + Duration::from_secs(60),
        )
        .map_err(|e| e.to_string())
}

fn capture(scene: &Scene, size: [u32; 2]) -> Vec<u8> {
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    let mut renderer = SceneRenderer::new(&gpu, scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    renderer.capture(&gpu, size, Duration::ZERO, 0).unwrap()
}

fn compose_fixture() -> controls::Fixture {
    let fixture =
        controls::Fixture::new(&controls::Case::new(controls::Kind::P)).expect("fixture root");
    image_fixture(&fixture, "bg", [4, 4], &pixels(4, 4));
    fixture
        .write(
            "models/compose.json",
            br#"{"material":"materials/compose.json","passthrough":true}"#,
        )
        .unwrap();
    fixture
        .write(
            "materials/compose.json",
            br#"{"passes":[{"shader":"compose","blending":"translucent","textures":["_rt_FullFrameBuffer"]}]}"#,
        )
        .unwrap();
    fixture
        .write("shaders/compose.vert", COMPOSE_VERTEX.as_bytes())
        .unwrap();
    fixture
        .write("shaders/compose.frag", COMPOSE_FRAGMENT.as_bytes())
        .unwrap();
    fixture
}

fn compose_scene(layer: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "general": {"orthogonalprojection": {"width": 4, "height": 4}, "clearcolor": "0 0 0"},
        "objects": [
            {"id": 1, "image": "models/bg.json", "origin": "2 2 0", "size": "4 4"},
            layer,
        ]
    })
}

fn solid_fixture() -> controls::Fixture {
    let fixture = compose_fixture();
    fixture
        .write(
            "models/util/solidlayer.json",
            br#"{"material":"materials/util/solidlayer.json","solidlayer":true}"#,
        )
        .unwrap();
    solid_material(&fixture, "flat");
    fixture
        .write("shared/shaders/flat.vert", FLAT_VERTEX)
        .unwrap();
    fixture
        .write("shared/shaders/flat.frag", FLAT_FRAGMENT)
        .unwrap();
    fixture
}

fn solid_material(fixture: &controls::Fixture, shader: &str) {
    let material = serde_json::json!({"passes":[{"shader":shader,"blending":"translucent"}]});
    fixture
        .write(
            "materials/util/solidlayer.json",
            &serde_json::to_vec(&material).unwrap(),
        )
        .unwrap();
}

fn solid_scene(alpha: serde_json::Value) -> serde_json::Value {
    compose_scene(serde_json::json!({
        "id": 2, "image": "models/util/solidlayer.json",
        "origin": "3 3 0", "size": "2 2", "color": "1 0 0", "alpha": alpha,
    }))
}

fn solid_load(
    fixture: &controls::Fixture,
    scene: &serde_json::Value,
    options: &wlr_content::SceneLoadOptions<'_>,
) -> Scene {
    fixture
        .write("scene.json", &serde_json::to_vec(scene).unwrap())
        .unwrap();
    let root = fixture.root();
    let metadata = wlr_content::load_project(root).unwrap();
    wlr_content::load_scene_with_options(root, Some(&root.join("shared")), &metadata, options)
        .unwrap()
}

fn solid_options(host: &(dyn ShaderCompileHost + Sync)) -> wlr_content::SceneLoadOptions<'_> {
    wlr_content::SceneLoadOptions {
        shader_host: host,
        deadline: Instant::now() + Duration::from_secs(60),
        cancel: &|| false,
    }
}

#[test]
fn only_solid_bases_with_constant_zero_alpha_and_no_effects_can_skip() {
    use serde_json::json;

    let fixture = solid_fixture();
    fixture
        .write(
            "project.json",
            br#"{"type":"scene","file":"scene.json","general":{"properties":{"opacity":{"type":"slider","value":0}}}}"#,
        )
        .unwrap();
    let is_identity = |scene: &Scene, blend, blend_prefix, mode| {
        let image = &scene.images[1];
        assert!(matches!(&image.source, ImageSource::AuthoredBase(_)));
        let mut params = image_composite_params(image, [scene.width, scene.height]);
        assert_eq!(params.v[9][3], 1.0);
        params.v[0][0] = mode;
        let live = LiveSource::for_image(image, None, 0, true);
        composite_is_identity(&params, blend, blend_prefix, &live)
    };
    let load = |scene: &serde_json::Value| {
        solid_load(&fixture, scene, &solid_options(&shader_host::InProcess))
    };
    let stock_scene = load(&solid_scene(json!(0.0)));
    assert!(
        is_identity(&stock_scene, 1, None, 0.0),
        "a rewritten shader with the same math"
    );
    let animated = json!({
        "value":0,
        "animation":{
            "c0":[{"frame":0,"value":0},{"frame":1,"value":1}],
            "options":{"fps":1,"length":1,"mode":"single"}
        }
    });

    for (name, alpha, expected) in [
        ("negative zero", json!(-0.0), true),
        ("half opacity", json!(0.5), false),
        (
            "user property",
            json!({"value":0.5,"user":"opacity"}),
            false,
        ),
        (
            "nested user property",
            json!({"value":{"user":"opacity","value":0.5}}),
            false,
        ),
        ("timeline", animated, false),
    ] {
        let scene = load(&solid_scene(alpha));
        if matches!(name, "user property" | "nested user property") {
            assert_eq!(scene.images[1].color[3], 0.0, "{name}");
        }
        if name == "timeline" {
            assert_eq!(scene.property_animations.len(), 1);
        }
        assert_eq!(is_identity(&scene, 1, None, 0.0), expected, "{name}");
    }
    let scene = stock_scene;
    assert!(is_identity(&scene, 2, None, 0.0), "additive");
    assert!(!is_identity(&scene, 0, None, 0.0), "replace");
    assert!(
        !is_identity(&scene, 3, None, Params::COLOR_BLEND_COMPOSITE),
        "multiply"
    );
    assert!(!is_identity(&scene, 1, Some(0), 0.0), "prefix read");
    assert!(!is_identity(&scene, 1, None, 1.0), "other shader mode");

    effect_fixture(&fixture, "after-flat", "texSample2D(g_Texture0,uv)");
    let mut scene = solid_scene(json!(0));
    scene["objects"][1]["effects"] =
        json!([{"file":"effects/after-flat/effect.json","passes":[{}]}]);
    let scene = load(&scene);
    assert_eq!(scene.images[1].effects.len(), 1);
    assert!(!is_identity(&scene, 1, None, 0.0), "effect after base");

    let root = fixture.root();
    let shared = root.join("shared");
    let resolved = wlr_content::resolve_project(root, &Default::default()).unwrap();
    let script = "export function update(value) { return value; }";
    for (name, field, value, init_alpha, expected) in [
        ("alpha script", "alpha", json!(0), None, false),
        (
            "indirect init alpha write",
            "origin",
            json!("3 3 0"),
            Some(0.0),
            false,
        ),
        ("origin script", "origin", json!("3 3 0"), None, true),
    ] {
        let mut scene = solid_scene(json!(0));
        scene["objects"][1][field] = json!({"value":value, "script":script});
        fixture
            .write("scene.json", &serde_json::to_vec(&scene).unwrap())
            .unwrap();
        let plan = wlr_content::SceneScriptPlan::read(&resolved, Some(&shared))
            .unwrap()
            .unwrap();
        let mut outcome = plan.authored_outcome();
        outcome.layers[1].changes.alpha = init_alpha;
        let scene = plan
            .load_with_options(
                &resolved,
                Some(&shared),
                &outcome,
                wlr_content::SceneCpuBudget::default(),
                Some(&solid_options(&shader_host::InProcess)),
            )
            .unwrap();
        assert_eq!(is_identity(&scene, 1, None, 0.0), expected, "{name}");
    }

    solid_material(&fixture, "other");
    fixture
        .write("shared/shaders/other.vert", FLAT_VERTEX)
        .unwrap();
    fixture
        .write("shared/shaders/other.frag", FLAT_FRAGMENT)
        .unwrap();
    let scene = load(&solid_scene(json!(0)));
    assert!(is_identity(&scene, 1, None, 0.0), "renamed stock shader");

    solid_material(&fixture, "flat");
    let modified_fragment = std::str::from_utf8(FLAT_FRAGMENT)
        .unwrap()
        .replace("vec4(g_Color, g_Alpha)", "vec4(g_Color, 1.0)");
    fixture
        .write("shared/shaders/flat.frag", modified_fragment.as_bytes())
        .unwrap();
    let scene = load(&solid_scene(json!(0)));
    assert!(!is_identity(&scene, 1, None, 0.0), "modified shared shader");

    fixture
        .write("shared/shaders/flat.frag", FLAT_FRAGMENT)
        .unwrap();
    fixture.write("shaders/flat.vert", FLAT_VERTEX).unwrap();
    fixture.write("shaders/flat.frag", FLAT_FRAGMENT).unwrap();
    let scene = load(&solid_scene(json!(0)));
    assert!(
        is_identity(&scene, 1, None, 0.0),
        "project-local stock copy"
    );

    fixture
        .write("shaders/flat.frag", modified_fragment.as_bytes())
        .unwrap();
    let scene = load(&solid_scene(json!(0)));
    assert!(
        !is_identity(&scene, 1, None, 0.0),
        "modified project-local shader"
    );
}

#[test]
#[ignore = "requires matched WLR_SHADER_WORKER and Vulkan GPU"]
fn skipping_the_stock_zero_alpha_solid_preserves_rgba_in_both_compositors() {
    let worker = controls::worker().unwrap();
    let launcher = wlr_shader_worker::ShaderWorkerLauncher::new(&worker);
    let fixture = solid_fixture();
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    let format = wgpu::TextureFormat::Rgba8Unorm;
    for snapshot in [false, true] {
        let mut scene = solid_scene(serde_json::json!(0));
        if snapshot {
            scene["objects"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({
                    "id": 3, "image": "models/compose.json",
                    "origin": "1 1 0", "size": "2 2", "copybackground": true,
                }));
        }
        let scene = solid_load(&fixture, &scene, &solid_options(&launcher));
        let size = [scene.width, scene.height];
        let mut renderer = SceneRenderer::new(&gpu, &scene, format).unwrap();
        assert_eq!(renderer.snapshot.is_some(), snapshot);
        let skipped = renderer.capture(&gpu, size, Duration::ZERO, 0).unwrap();
        let stats = renderer.production_statistics().unwrap();
        assert_eq!(stats.skipped_composites, 1, "snapshot={snapshot}");

        let mut forced = SceneRenderer::new(&gpu, &scene, format).unwrap();
        forced.draw_identity_composites = true;
        let drawn = forced.capture(&gpu, size, Duration::ZERO, 0).unwrap();
        assert_eq!(
            forced.production_statistics().unwrap().skipped_composites,
            0
        );
        assert_eq!(skipped, drawn, "snapshot={snapshot}");
        if !snapshot {
            assert_eq!(stats.composite_passes, 1);
            assert_eq!(forced.production_statistics().unwrap().composite_passes, 1);
        }

        let solid = &scene.images[1];
        let state = wlr_content::ImageLayerState {
            pivot: solid.pivot,
            origin: solid.origin,
            size: solid.size,
            scale: solid.scale,
            angles: solid.angles,
            color: [1.0, 0.0, 0.0, 1.0],
            visible: true,
        };
        renderer.set_image_layer(&gpu, 1, &state).unwrap();
        let visible = renderer
            .capture(&gpu, size, Duration::from_millis(16), 0)
            .unwrap();
        assert_ne!(visible, drawn, "live alpha must reach the composite");
        assert_eq!(
            renderer.production_statistics().unwrap().skipped_composites,
            0
        );
    }
}

/// Only the top-right quadrant (scene x 2..4, y 2..4 bottom-up) is the layer:
/// its prefix pixels come back channel-swapped, everything else is the prefix.
fn quadrant_expected() -> Vec<u8> {
    let mut expected = Vec::new();
    for y in 0..4 {
        for x in 0..4 {
            let [r, g, b, a] = pixel(x, y);
            expected.extend(if x >= 2 && y < 2 {
                [b, g, r, a]
            } else {
                [r, g, b, a]
            });
        }
    }
    expected
}

#[test]
#[ignore = "requires matched WLR_SHADER_WORKER and Vulkan GPU"]
fn composition_layer_reads_the_prefix_under_its_own_transformed_quad() {
    let expected = quadrant_expected();
    // A mirrored (GL-orientation) read would swap the BOTTOM-right quadrant.
    let mirrored: Vec<u8> = (0..4u32)
        .flat_map(|y| {
            (0..4u32).flat_map(move |x| {
                let [r, g, b, a] = pixel(x, y);
                if x >= 2 && y >= 2 {
                    [b, g, r, a]
                } else {
                    [r, g, b, a]
                }
            })
        })
        .collect();
    assert_ne!(expected, mirrored);
    let fixture = compose_fixture();
    for layer in [
        serde_json::json!({"id": 2, "image": "models/compose.json", "origin": "3 3 0", "size": "2 2", "copybackground": true}),
        // Rotation about its own center reads the same screen region.
        serde_json::json!({"id": 2, "image": "models/compose.json", "origin": "3 3 0", "size": "2 2", "angles": [0, 0, std::f32::consts::PI], "copybackground": true}),
        // Alignment moves the quad before the read, exactly as for the draw.
        serde_json::json!({"id": 2, "image": "models/compose.json", "origin": "2 2 0", "size": "2 2", "alignment": "bottomleft", "copybackground": true}),
    ] {
        let scene = load(&fixture, compose_scene(layer)).unwrap();
        let ImageSource::AuthoredBase(base) = &scene.images[1].source else {
            panic!("composition layer is an authored base");
        };
        assert!(matches!(
            base.textures.get(&0),
            Some(PassTexture::SceneSnapshot(read)) if read.before_draw == 1 && read.extent == [4, 4]
        ));
        assert_eq!(
            base.output_extent,
            [2, 2],
            "layer-sized target, not the scene"
        );
        assert_eq!(capture(&scene, [4, 4]), expected);
    }
    // A parallax scene composes the prefix with the production camera, and the
    // layer read moves with its own depth.
    let mut parallax = compose_scene(
        serde_json::json!({"id": 2, "image": "models/compose.json", "origin": "2.5 2.5 0", "size": "2 2", "copybackground": true, "parallaxDepth": "1 1"}),
    );
    // At rest the layer sits twice as far from the centre as authored: at (3, 3).
    parallax["general"]["cameraparallax"] = serde_json::json!(true);
    parallax["general"]["cameraparallaxamount"] = serde_json::json!(1);
    let scene = load(&fixture, parallax).unwrap();
    assert!(scene.parallax.is_some());
    assert_eq!(capture(&scene, [4, 4]), expected);
}

/// Second opaque pattern, distinct from [`pixel`] everywhere.
/// An effect that widens the alpha of a `copybackground` text layer (a blurred
/// halo, here all of the quad) shows the scene there, not the glyph colour.
#[test]
#[ignore = "requires matched WLR_SHADER_WORKER and Vulkan GPU"]
fn text_effects_start_from_the_scene_behind_the_layer() {
    const SIDE: u32 = 64;
    const QUADRANTS: [[u8; 4]; 4] = [
        [200, 0, 0, 255],
        [0, 200, 0, 255],
        [0, 0, 200, 255],
        [200, 200, 200, 255],
    ];
    let fixture =
        controls::Fixture::new(&controls::Case::new(controls::Kind::P)).expect("fixture root");
    let background: Vec<u8> = (0..SIDE * SIDE)
        .flat_map(|i| {
            let (x, y) = (i % SIDE, i / SIDE);
            QUADRANTS[(2 * (y / (SIDE / 2)) + x / (SIDE / 2)) as usize]
        })
        .collect();
    image_fixture(&fixture, "bg", [SIDE; 2], &background);
    effect_fixture(
        &fixture,
        "widen",
        "vec4(texSample2D(g_Texture0,uv).rgb,1.0)",
    );
    fixture
        .write(
            "font.ttf",
            include_bytes!("../../../fixtures/fonts/dejavu-sans/DejaVuSans.ttf"),
        )
        .unwrap();
    for angle in [0., std::f32::consts::FRAC_PI_2] {
        let scene = load(
            &fixture,
            serde_json::json!({
                "general": {"orthogonalprojection": {"width": SIDE, "height": SIDE}, "clearcolor": "0 0 0"},
                "objects": [
                    {"id": 1, "image": "models/bg.json", "origin": "32 32 0", "size": "64 64"},
                    {"id": 2, "text": ".", "font": "font.ttf", "pointsize": 16, "padding": 16,
                     "origin": "32 32 0", "angles": [0, 0, angle], "color": "1 1 0", "copybackground": true,
                     "effects": [{"file": "effects/widen/effect.json", "passes": [{}]}]},
                ]
            }),
        )
        .unwrap();
        assert!(scene.images[1].copies_background());
        let frame = capture(&scene, [SIDE; 2]);
        let at = |x: u32, y: u32| {
            let i = ((y * SIDE + x) * 4) as usize;
            <[u8; 4]>::try_from(&frame[i..i + 4]).unwrap()
        };
        assert_eq!(at(32, 32), [255, 255, 0, 255], "the glyph keeps its colour");
        let quadrants = [at(20, 20), at(44, 20), at(20, 44), at(44, 44)];
        assert_eq!(quadrants, QUADRANTS, "angle {angle}");
    }
}

/// The law itself is `camera::tests::an_off_centre_layer_is_displaced_…`; here
/// the authored origin reaches it through the loader and the renderer.
#[test]
#[ignore = "requires matched WLR_SHADER_WORKER and Vulkan GPU"]
fn camera_parallax_draws_an_off_centre_layer_away_from_the_centre() {
    let fixture =
        controls::Fixture::new(&controls::Case::new(controls::Kind::P)).expect("fixture root");
    image_fixture(&fixture, "mark", [4, 4], &[255; 64]);
    let centre_of_mark = |depth: &str| {
        let scene = load(
            &fixture,
            serde_json::json!({
                "general": {"orthogonalprojection": {"width": 64, "height": 64}, "clearcolor": "0 0 0",
                    "cameraparallax": true, "cameraparallaxamount": 0.5, "cameraparallaxmouseinfluence": 0.1},
                "objects": [{"id": 1, "image": "models/mark.json", "origin": "40 20 0", "size": "4 4",
                    "parallaxDepth": depth}]
            }),
        )
        .unwrap();
        let frame = capture(&scene, [64; 2]);
        let lit: Vec<[u32; 2]> = (0..64 * 64)
            .filter(|i| frame[i * 4] > 128)
            .map(|i| [i as u32 % 64, i as u32 / 64])
            .collect();
        assert_eq!(lit.len(), 16, "depth {depth}");
        [0, 1].map(|axis| lit.iter().map(|p| p[axis] as f32 + 0.5).sum::<f32>() / 16.)
    };
    assert_eq!(centre_of_mark("0 0"), [40., 44.]);
    // Half of (8, -12) from the centre, Y up.
    assert_eq!(centre_of_mark("1 1"), [44., 50.]);
}

fn kid(x: u32, y: u32) -> [u8; 4] {
    [16 + 48 * y as u8, 8 + 32 * x as u8, 120 + 8 * x as u8, 255]
}

#[test]
#[ignore = "requires matched WLR_SHADER_WORKER and Vulkan GPU"]
fn composition_group_draws_only_its_children_under_its_quad() {
    let fixture = compose_fixture();
    let kids: Vec<u8> = (0..4u32)
        .flat_map(|y| (0..4u32).flat_map(move |x| kid(x, y)))
        .collect();
    image_fixture(&fixture, "kid", [4, 4], &kids);
    // The group sits at the scene origin so a child's origin means the same
    // in scene and in parent space: the bottom-left quadrant is the layer.
    let group = serde_json::json!({"id": 2, "image": "models/compose.json", "origin": "0 0 0", "size": "4 4"});
    let child = serde_json::json!({"id": 3, "image": "models/kid.json", "origin": "2 2 0", "size": "4 4", "parent": 2});
    let mut scene_json = compose_scene(group.clone());
    scene_json["objects"]
        .as_array_mut()
        .unwrap()
        .push(child.clone());
    let scene = load(&fixture, scene_json).unwrap();
    let ImageSource::AuthoredBase(base) = &scene.images[1].source else {
        panic!("composition layer is an authored base");
    };
    assert!(matches!(
        base.textures.get(&0),
        Some(PassTexture::SceneSnapshot(read)) if read.group && read.layer_quad && read.extent == [4, 4]
    ));
    assert_eq!(
        scene.draw_order.as_deref(),
        Some(
            &[
                SceneDraw::Image(0),
                SceneDraw::GroupMember { group: 1, image: 2 },
                SceneDraw::Image(1),
            ][..]
        ),
        "the child composes into the group before the group's own draw"
    );
    // The child never reaches the scene; inside the quad the group shows the
    // child (channel-swapped by the compose shader), not the background.
    let mut expected = Vec::new();
    for y in 0..4 {
        for x in 0..4 {
            let [r, g, b, a] = if x < 2 && y >= 2 {
                kid(x, y)
            } else {
                pixel(x, y)
            };
            expected.extend(if x < 2 && y >= 2 {
                [b, g, r, a]
            } else {
                [r, g, b, a]
            });
        }
    }
    assert_eq!(capture(&scene, [4, 4]), expected);
    // An empty group is a transparent layer: the frame is the background.
    let scene = load(&fixture, compose_scene(group.clone())).unwrap();
    assert_eq!(capture(&scene, [4, 4]), pixels(4, 4));
    // A hidden group hides its members with it.
    let mut hidden = group;
    hidden["visible"] = serde_json::json!(false);
    let mut scene_json = compose_scene(hidden);
    scene_json["objects"].as_array_mut().unwrap().push(child);
    let scene = load(&fixture, scene_json).unwrap();
    assert_eq!(scene.images.len(), 1);
    assert_eq!(capture(&scene, [4, 4]), pixels(4, 4));
}

#[test]
#[ignore = "requires matched WLR_SHADER_WORKER and Vulkan GPU"]
fn empty_composition_group_renders_and_clears_its_media_thumbnail() {
    let fixture = compose_fixture();
    fixture
        .write(
            "materials/compose.json",
            br#"{"passes":[{"shader":"compose","blending":"translucent","textures":["_rt_FullFrameBuffer"],"usertextures":[{"name":"$mediaThumbnail","type":"system"}]}]}"#,
        )
        .unwrap();
    let scene = load(
        &fixture,
        compose_scene(serde_json::json!({
            "id": 2, "image": "models/compose.json", "origin": "2 2 0", "size": "4 4"
        })),
    )
    .unwrap();
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let prepare = |draw_empty_groups| {
        crate::preparation::checked(&gpu, "empty composition group with media thumbnail", || {
            SceneRenderer::prepare_scene(&gpu, &scene, format, 0, false, draw_empty_groups)
        })
        .unwrap()
    };
    let mut optimized = prepare(false);
    let mut unelided = prepare(true);
    let capture =
        |renderer: &mut SceneRenderer| renderer.capture(&gpu, [4, 4], Duration::ZERO, 0).unwrap();
    let compare = |optimized: &mut SceneRenderer, unelided: &mut SceneRenderer, stage: &str| {
        let frame = capture(optimized);
        assert_eq!(frame, capture(unelided), "{stage}");
        frame
    };
    let background = pixels(4, 4);
    assert_eq!(
        compare(&mut optimized, &mut unelided, "before setting the cover"),
        background
    );

    for renderer in [&mut optimized, &mut unelided] {
        renderer
            .set_media_thumbnails(Some(RED_COVER), None)
            .unwrap();
    }
    // The compose shader swaps red and blue.
    assert_eq!(
        compare(&mut optimized, &mut unelided, "with the cover set"),
        [0, 0, 255, 255].repeat(16)
    );

    for renderer in [&mut optimized, &mut unelided] {
        renderer.set_media_thumbnails(None, None).unwrap();
    }
    assert_eq!(
        compare(&mut optimized, &mut unelided, "after clearing the cover"),
        background
    );
}

#[test]
#[ignore = "requires matched WLR_SHADER_WORKER and Vulkan GPU"]
fn empty_composition_group_snapshot_filters_scene_edges_when_scaled_without_bloom() {
    let fixture = compose_fixture();
    image_fixture(&fixture, "bg", [4, 4], &[255; 4 * 4 * 4]);
    let mut with_group = compose_scene(
        serde_json::json!({"id": 2, "image": "models/compose.json", "origin": "3 3 0", "size": "2 2"}),
    );
    let background = &mut with_group["objects"][0];
    background["origin"] = serde_json::json!("1 2 0");
    background["size"] = serde_json::json!("2 4");
    let mut without_group = with_group.clone();
    without_group["objects"].as_array_mut().unwrap().truncate(1);

    let grouped = load(&fixture, with_group.clone()).unwrap();
    let plain = load(&fixture, without_group.clone()).unwrap();
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let prepare = |scene: &Scene, draw_empty_groups| {
        crate::preparation::checked(&gpu, "empty composition group", || {
            SceneRenderer::prepare_scene(&gpu, scene, format, 0, false, draw_empty_groups)
        })
        .unwrap()
    };
    let capture_at =
        |renderer: &mut SceneRenderer, size, time| renderer.capture(&gpu, size, time, 0).unwrap();
    let capture = |renderer: &mut SceneRenderer, size| capture_at(renderer, size, Duration::ZERO);
    let mut original = prepare(&grouped, true);
    let mut optimized = prepare(&grouped, false);
    let mut background = prepare(&plain, false);
    assert_eq!(original.snapshot.as_ref().unwrap().groups.len(), 1);
    assert!(optimized.snapshot.as_ref().unwrap().groups.is_empty());
    assert_eq!(optimized.draw_order, [SceneDraw::Image(0)]);
    assert_eq!(optimized.image_quad_point(1, [3., 3.]), Some([0.5; 2]));
    assert!(optimized.images[1].targets.is_empty());
    assert!(optimized.images[1].passes.is_empty());
    assert_eq!(
        capture(&mut optimized, [4, 4]),
        capture(&mut background, [4, 4])
    );

    // Output x=4 maps to scene x=2.25, just outside the white quad.
    // The snapshot present samples 25% white from scene texel x=1.
    let snapshot = capture(&mut optimized, [8, 8]);
    let direct = capture(&mut background, [8, 8]);
    assert_eq!(snapshot, capture(&mut original, [8, 8]));
    assert_eq!(optimized.production_statistics().unwrap().effect_passes, 0);
    assert_eq!(&snapshot[16..20], &[64, 64, 64, 255]);
    assert_eq!(&direct[16..20], &[0, 0, 0, 255]);

    for scene in [&mut with_group, &mut without_group] {
        scene["general"]["bloom"] = serde_json::json!(true);
        scene["general"]["bloomstrength"] = serde_json::json!(2.0);
        scene["general"]["bloomthreshold"] = serde_json::json!(0.25);
    }
    let mut grouped = load(&fixture, with_group).unwrap();
    let plain = load(&fixture, without_group).unwrap();
    assert!(grouped.bloom.is_some() && plain.bloom.is_some());
    let mut original = prepare(&grouped, true);
    let mut optimized = prepare(&grouped, false);
    let mut background = prepare(&plain, false);
    assert_eq!(original.snapshot.as_ref().unwrap().groups.len(), 1);
    assert!(optimized.snapshot.is_none());
    assert_eq!(optimized.draw_order, [SceneDraw::Image(0)]);
    assert!(optimized.images[1].targets.is_empty());
    assert!(optimized.images[1].passes.is_empty());
    for size in [[4, 4], [8, 8]] {
        let bloomed = capture(&mut optimized, size);
        assert_eq!(bloomed, capture(&mut original, size));
        assert_eq!(bloomed, capture(&mut background, size));
        assert_eq!(optimized.production_statistics().unwrap().effect_passes, 0);
        if size == [8, 8] {
            assert_ne!(bloomed, direct);
        }
    }

    // Exercise the shared camera and particle pose with a moving image and
    // a sprite over an asymmetric, scaled output.
    grouped.parallax = Some(wlr_content::CameraParallax {
        amount: 1.0,
        delay: 0.0,
        mouse_influence: 1.0,
    });
    grouped.shake = Some(wlr_content::CameraShake {
        amplitude: 0.25,
        roughness: 0.0,
        speed: 1.0,
    });
    grouped.images[0].parallax_depth = [0.2; 2];
    let mut particle = particles::layer_test_system();
    particle.perspective = false;
    particle.max_count = 1;
    particle.rate = 1.0;
    particle.start_time = 1.0;
    particle.lifetime = [100.0; 2];
    particle.fade_in = 0.0;
    particle.fade_out = 0.0;
    particle.velocity_min = [0.0; 3];
    particle.velocity_max = [0.0; 3];
    particle.size = [2.0; 2];
    particle.emitter_origin = [0.5, 0.5, 0.0];
    particle.placement.parallax_depth = [0.1; 2];
    grouped.particles.push(particle);
    grouped
        .draw_order
        .as_mut()
        .unwrap()
        .push(SceneDraw::Particles { start: 0, len: 1 });
    let mut original = prepare(&grouped, true);
    let mut optimized = prepare(&grouped, false);
    assert!(optimized.snapshot.is_none());
    let time = Duration::from_millis(125);
    for renderer in [&mut original, &mut optimized] {
        renderer.set_placement(Placement::new(Fit::Cover, [0.25, 0.75]).unwrap());
        renderer
            .set_camera_sample(Some([0.75, 0.25]), [4, 4])
            .unwrap();
        renderer.advance_camera(Duration::ZERO).unwrap();
        renderer.advance_camera(time).unwrap();
    }
    assert_eq!(
        capture_at(&mut optimized, [10, 8], time),
        capture_at(&mut original, [10, 8], time)
    );
}

#[test]
fn resolution_only_does_not_produce_hidden_source() {
    let fixture =
        controls::Fixture::new(&controls::Case::new(controls::Kind::P)).expect("fixture root");
    std::fs::create_dir_all(fixture.root().join("shared")).unwrap();
    image_fixture(&fixture, "consumer", [4, 2], &pixels(4, 2));
    image_fixture(&fixture, "animated", [2, 1], &[0; 8]);
    // One RGBA page contains two 2x1 frames playing for 125 ms each.
    let mut sheet = b"TEXV0005\0TEXI0001\0".to_vec();
    for word in [0u32, 2 | 4, 2, 1, 2, 1, 0] {
        sheet.extend_from_slice(&word.to_le_bytes());
    }
    sheet.extend_from_slice(b"TEXB0002\0");
    for word in [1u32, 1, 4, 1, 0, 0, 16] {
        sheet.extend_from_slice(&word.to_le_bytes());
    }
    sheet.extend_from_slice(&[255, 0, 0, 255].repeat(2));
    sheet.extend_from_slice(&[0, 255, 0, 255].repeat(2));
    sheet.extend_from_slice(b"TEXS0002\0");
    sheet.extend_from_slice(&2u32.to_le_bytes());
    for x in [0.0f32, 2.0] {
        sheet.extend_from_slice(&0u32.to_le_bytes());
        for value in [0.125, x, 0.0, 2.0, 0.0, 0.0, 1.0] {
            sheet.extend_from_slice(&value.to_le_bytes());
        }
    }
    fixture.write("materials/animated.tex", &sheet).unwrap();
    effect_fixture(&fixture, "swap", "texSample2D(g_Texture0,uv).bgra");
    effect_fixture(&fixture, "pick", "texSample2D(g_Texture1,uv)");
    let scene = serde_json::json!({
        "general": {"orthogonalprojection": {"width": 4, "height": 2}, "clearcolor": "0 0 0"},
        "objects": [
            {"id": 7, "image": "models/animated.json", "origin": "1 0.5 0", "size": "2 1", "visible": false,
             "effects": [{"file": "effects/swap/effect.json", "passes": [{}]}]},
            {"id": 3, "image": "models/consumer.json", "origin": "2 1 0", "size": "4 2",
             "effects": [{"file": "effects/pick/effect.json", "passes": [{"textures": [null, "_rt_imageLayerComposite_7_a"]}]}]},
        ]
    });
    let options = solid_options(&shader_host::InProcess);
    let samples = solid_load(&fixture, &scene, &options);
    fixture
        .write(
            "shaders/pick.frag",
            br#"varying vec2 uv;
uniform sampler2D g_Texture1;
uniform vec4 g_Texture1Resolution;
void main() {
    gl_FragColor = all(equal(g_Texture1Resolution, vec4(2.0, 1.0, 2.0, 1.0)))
        ? vec4(1.0, 1.0, 0.0, 1.0) : vec4(0.0, 0.0, 0.0, 1.0);
}"#,
        )
        .unwrap();
    let resolution_only = solid_load(&fixture, &scene, &options);

    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let mut metadata = SceneRenderer::new(&gpu, &resolution_only, format).unwrap();
    let mut sampled = SceneRenderer::new(&gpu, &samples, format).unwrap();
    let metadata_uploads = metadata.source_upload_count().unwrap();
    let sampled_uploads = sampled.source_upload_count().unwrap();
    for (millis, uploads, color) in [
        (0, 0, [0, 0, 255, 255]),
        (125, 1, [0, 255, 0, 255]),
        (250, 2, [0, 0, 255, 255]),
    ] {
        let time = Duration::from_millis(millis);
        assert_eq!(
            metadata.capture(&gpu, [4, 2], time, 0).unwrap(),
            [255, 255, 0, 255].repeat(8),
            "packed resolution at {millis} ms"
        );
        assert_eq!(
            metadata.source_upload_count(),
            Some(metadata_uploads),
            "{millis} ms"
        );
        assert_eq!(
            metadata.production_statistics().unwrap().effect_passes,
            u64::from(millis == 0),
            "only the consumer's first draw at {millis} ms"
        );
        assert_eq!(
            sampled.capture(&gpu, [4, 2], time, 0).unwrap(),
            color.repeat(8),
            "sampled effect output at {millis} ms"
        );
        assert_eq!(
            sampled.source_upload_count(),
            Some(sampled_uploads + uploads),
            "{millis} ms"
        );
        assert_eq!(
            sampled.production_statistics().unwrap().effect_passes,
            2,
            "{millis} ms"
        );
    }
}

#[test]
#[ignore = "requires matched WLR_SHADER_WORKER and Vulkan GPU"]
fn hidden_producer_output_feeds_an_earlier_consumer_effect() {
    let fixture =
        controls::Fixture::new(&controls::Case::new(controls::Kind::P)).expect("fixture root");
    let fg: Vec<u8> = (0..2u32)
        .flat_map(|y| (0..4u32).flat_map(move |x| [40 * x as u8, 64 + 8 * y as u8, 24, 255]))
        .collect();
    image_fixture(&fixture, "bg", [4, 2], &pixels(4, 2));
    image_fixture(&fixture, "fg", [4, 2], &fg);
    effect_fixture(&fixture, "pick", "texSample2D(g_Texture1,uv)");
    effect_fixture(&fixture, "swap", "texSample2D(g_Texture0,uv).bgra");
    let scene = serde_json::json!({
        "general": {"orthogonalprojection": {"width": 4, "height": 2}, "clearcolor": "0 0 0"},
        "objects": [
            {"id": 3, "image": "models/bg.json", "origin": "2 1 0", "size": "4 2", "effects": [
                {"file": "effects/pick/effect.json", "passes": [{"textures": [null, "_rt_imageLayerComposite_7_a"]}]}]},
            {"id": 7, "image": "models/fg.json", "origin": "2 1 0", "size": "4 2", "visible": false, "effects": [
                {"file": "effects/swap/effect.json", "passes": [{}]}]},
        ]
    });
    let scene = load(&fixture, scene).unwrap();
    // The producer is loaded first but drawn nowhere; the consumer keeps draw 0.
    assert_eq!(scene.images.len(), 2);
    assert_eq!(
        scene.draw_order.as_deref(),
        Some(&[SceneDraw::Image(1)][..])
    );
    assert_eq!(scene.layer_output_producers(), vec![true, false]);
    let expected: Vec<u8> = fg
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|[r, g, b, a]| [*b, *g, *r, *a])
        .collect();
    assert_eq!(
        capture(&scene, [4, 2]),
        expected,
        "consumer shows the producer's COMPLETED chain, not its source"
    );
    // A read that names no image object is invalid content, not a silent black.
    let missing = serde_json::json!({
        "general": {"orthogonalprojection": {"width": 4, "height": 2}},
        "objects": [{"id": 3, "image": "models/bg.json", "origin": "2 1 0", "size": "4 2", "effects": [
            {"file": "effects/pick/effect.json", "passes": [{"textures": [null, "_rt_imageLayerComposite_9_a"]}]}]}]
    });
    assert!(load(&fixture, missing).is_err());
}

#[test]
#[ignore = "requires matched WLR_SHADER_WORKER and Vulkan GPU"]
fn identity_prefix_layer_is_exact_under_bloom() {
    let fixture = compose_fixture();
    fixture
        .write(
            "models/identity.json",
            br#"{"material":"materials/identity.json","fullscreen":true,"passthrough":true}"#,
        )
        .unwrap();
    fixture
        .write(
            "materials/identity.json",
            br#"{"passes":[{"shader":"identity","blending":"translucent","textures":["_rt_FullFrameBuffer"]}]}"#,
        )
        .unwrap();
    fixture
        .write("shaders/identity.vert", EFFECT_VERTEX.as_bytes())
        .unwrap();
    fixture
        .write(
            "shaders/identity.frag",
            b"varying vec2 uv;uniform sampler2D g_Texture0;void main(){gl_FragColor=texSample2D(g_Texture0,uv);}",
        )
        .unwrap();
    let general = serde_json::json!({"orthogonalprojection": {"width": 4, "height": 4}, "clearcolor": "0 0 0",
        "bloom": true, "bloomstrength": 2.0, "bloomthreshold": 0.25});
    let bg =
        serde_json::json!({"id": 1, "image": "models/bg.json", "origin": "2 2 0", "size": "4 4"});
    let plain = load(
        &fixture,
        serde_json::json!({"general": general.clone(), "objects": [bg.clone()]}),
    )
    .unwrap();
    let graph = load(
        &fixture,
        serde_json::json!({"general": general, "objects": [bg,
            {"id": 2, "image": "models/identity.json", "size": "973 547", "origin": "0 0 0", "copybackground": true}]}),
    )
    .unwrap();
    assert!(plain.bloom.is_some() && graph.bloom.is_some());
    let reference = capture(&plain, [4, 4]);
    assert_ne!(
        reference,
        pixels(4, 4),
        "bloom must visibly change the frame"
    );
    assert_eq!(capture(&graph, [4, 4]), reference);
}

/// Decision `scene/camera-shake-with-snapshot`: the prefix composes with the production's shake, and a
/// fullscreen prefix reader stays fixed, so a shaken identity-prefix scene
/// equals the same shaken scene without the reader.
#[test]
#[ignore = "requires matched WLR_SHADER_WORKER and Vulkan GPU"]
fn shaken_prefix_layer_shows_the_shaken_scene() {
    let fixture = compose_fixture();
    identity_fixture(&fixture);
    let general = serde_json::json!({"orthogonalprojection": {"width": 4, "height": 4}, "clearcolor": "0 0 0",
        "camerashake": true, "camerashakeamplitude": 1.0, "camerashakeroughness": 0.0, "camerashakespeed": 1.0});
    let bg =
        serde_json::json!({"id": 1, "image": "models/bg.json", "origin": "2 2 0", "size": "4 4"});
    let plain = load(
        &fixture,
        serde_json::json!({"general": general.clone(), "objects": [bg.clone()]}),
    )
    .unwrap();
    let graph = load(
        &fixture,
        serde_json::json!({"general": general, "objects": [bg,
            {"id": 2, "image": "models/identity.json", "size": "973 547", "origin": "0 0 0", "copybackground": true}]}),
    )
    .unwrap();
    assert!(plain.shake.is_some() && graph.shake.is_some());
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    let at = |scene: &Scene, time| {
        let mut renderer =
            SceneRenderer::new(&gpu, scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
        renderer.capture(&gpu, [4, 4], time, 0).unwrap()
    };
    // Shake delta at 0.25 s: x = 1 px, y = sin(0.375π) px.
    let shaken = at(&plain, Duration::from_millis(250));
    assert_ne!(shaken, at(&plain, Duration::ZERO), "shake moves the frame");
    assert_eq!(at(&graph, Duration::from_millis(250)), shaken);
    assert_eq!(at(&graph, Duration::ZERO), at(&plain, Duration::ZERO));
    // Decision `scene/fullscreen-passthrough-prefix`: a fullscreen passthrough layer without `copybackground`
    // (3047405322) reads the prefix exactly like one with it.
    let mut objects = graph_objects();
    objects[1].as_object_mut().unwrap().remove("copybackground");
    let general = serde_json::json!({"orthogonalprojection": {"width": 4, "height": 4}, "clearcolor": "0 0 0",
        "camerashake": true, "camerashakeamplitude": 1.0, "camerashakeroughness": 0.0, "camerashakespeed": 1.0});
    let implicit = load(
        &fixture,
        serde_json::json!({"general": general, "objects": objects}),
    )
    .unwrap();
    assert_eq!(at(&implicit, Duration::from_millis(250)), shaken);
}

fn graph_objects() -> Vec<serde_json::Value> {
    vec![
        serde_json::json!({"id": 1, "image": "models/bg.json", "origin": "2 2 0", "size": "4 4"}),
        serde_json::json!({"id": 2, "image": "models/identity.json", "size": "973 547", "origin": "0 0 0", "copybackground": true}),
    ]
}

fn identity_fixture(fixture: &controls::Fixture) {
    fixture
        .write(
            "models/identity.json",
            br#"{"material":"materials/identity.json","fullscreen":true,"passthrough":true}"#,
        )
        .unwrap();
    fixture
        .write(
            "materials/identity.json",
            br#"{"passes":[{"shader":"identity","blending":"translucent","textures":["_rt_FullFrameBuffer"]}]}"#,
        )
        .unwrap();
    fixture
        .write("shaders/identity.vert", EFFECT_VERTEX.as_bytes())
        .unwrap();
    fixture
        .write(
            "shaders/identity.frag",
            b"varying vec2 uv;uniform sampler2D g_Texture0;void main(){gl_FragColor=texSample2D(g_Texture0,uv);}",
        )
        .unwrap();
}

fn tint_scene(blend_mode: u32, alpha: f32, color: [f32; 3]) -> Scene {
    Scene {
        draw_order: None,
        width: 4,
        height: 2,
        clear_color: [0., 0., 0., 1.],
        images: vec![wlr_content::SceneImage {
            pivot: [0.; 2],
            initially_visible: true,
            source: ImageSource::Texture(DecodedImage {
                width: 4,
                height: 2,
                rgba: pixels(4, 2),
            }),
            origin: [2., 1., 0.],
            parallax_depth: [0.; 2],
            perspective: false,
            size: [4., 2.],
            scale: [1.; 3],
            angles: [0.; 3],
            color: [1.; 4],
            blend_mode: BlendMode::Opaque,
            color_blend_mode: None,
            effects: vec![ImageEffect::Tint(wlr_content::Tint {
                mask: None,
                alpha,
                color,
                slot: None,
                enabled: true,
                blend_mode,
            })],
            puppet: None,
            mesh: None,
        }],
        particles: Vec::new(),
        particle_atlases: Vec::new(),
        sounds: Vec::new(),
        property_animations: Vec::new(),
        property_modules: Vec::new(),
        bloom: None,
        parallax: None,
        camera_zoom: wlr_content::CameraZoom::ONE,
        shake: None,
    }
}

/// `common_blending.h` ApplyBlending in f64, independent of the WGSL.
fn blend_reference(mode: u32, a: [f64; 3], b: [f64; 3], o: f64) -> [f64; 3] {
    let mix = |x: f64, y: f64| x * (1. - o) + y * o;
    let max = a[0].max(a[1]).max(a[2]);
    std::array::from_fn(|i| {
        let (a, b) = (a[i], b[i]);
        match mode {
            0 => mix(a, b),
            2 => mix(a, a * b),
            6 => mix(a, a.max(b)),
            18 => mix(a, (a - b).abs()),
            22 => mix(
                a,
                if a == 1. {
                    a
                } else {
                    (b * b / (1. - a)).min(1.)
                },
            ),
            25 => mix(a, 1. - (1. - a - b).abs()),
            30 => mix(a, max * b),
            31 => a + b * o,
            _ => unreachable!("mode not covered by this oracle"),
        }
    })
}

#[test]
fn tint_admits_every_common_blending_mode() {
    for mode in 0..=32 {
        assert!(
            native_tint::reservation(&tint_effect(mode), false).is_ok(),
            "{mode}"
        );
    }
    for mode in [33, 100] {
        assert!(
            native_tint::reservation(&tint_effect(mode), false).is_err(),
            "{mode}"
        );
    }
}

fn tint_effect(blend_mode: u32) -> wlr_content::Tint {
    let ImageEffect::Tint(tint) = tint_scene(blend_mode, 0.5, [0.2, 0.4, 0.6])
        .images
        .remove(0)
        .effects
        .remove(0)
    else {
        unreachable!()
    };
    tint
}

#[test]
#[ignore = "requires Vulkan GPU"]
fn native_tint_blend_modes_match_common_blending() {
    let color = [0.75, 0.25, 0.5];
    let alpha = 0.625;
    let source = pixels(4, 2);
    for mode in [0, 2, 6, 18, 22, 25, 30, 31] {
        let expected: Vec<u8> = source
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|[r, g, b, a]| {
                let rgb = blend_reference(
                    mode,
                    [*r, *g, *b].map(|v| f64::from(v) / 255.),
                    color.map(f64::from),
                    f64::from(alpha),
                );
                let rgb = rgb.map(|v| (v.clamp(0., 1.) * 255.).round() as u8);
                // Mode 0 alone writes opaque alpha; the others keep albedo alpha.
                [rgb[0], rgb[1], rgb[2], if mode == 0 { 255 } else { *a }]
            })
            .collect();
        let actual = capture(&tint_scene(mode, alpha, color), [4, 2]);
        let max = actual
            .iter()
            .zip(&expected)
            .map(|(x, y)| x.abs_diff(*y))
            .max()
            .unwrap();
        assert!(
            max <= 1,
            "mode {mode}: max LSB {max}\n{actual:?}\n{expected:?}"
        );
    }
}
