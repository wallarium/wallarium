use super::single_image_scene;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use wlr_content::{
    BlendMode, DecodedImage, ImageEffect, ImageLayerState, ImageMesh, Scene, SceneDraw, SceneImage,
    SceneLoadOptions, Tint,
};
use wlr_render::{Gpu, SceneRenderer};

fn normalize(rgb: [u8; 3]) -> [f64; 3] {
    rgb.map(|channel| f64::from(channel) / 255.0)
}

fn rgba8(rgb: [f64; 3]) -> [u8; 4] {
    let [r, g, b] = rgb.map(|channel| (channel.clamp(0., 1.) * 255.).round() as u8);
    [r, g, b, 255]
}

fn mix(a: f64, b: f64, opacity: f64) -> f64 {
    a + (b - a) * opacity
}

fn hsl([r, g, b]: [f64; 3]) -> [f64; 3] {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let lightness = (max + min) / 2.;
    let chroma = max - min;
    if chroma == 0. {
        return [0., 0., lightness];
    }
    let sector = if max == r {
        (g - b) / chroma
    } else if max == g {
        (b - r) / chroma + 2.
    } else {
        (r - g) / chroma + 4.
    };
    [
        sector.rem_euclid(6.) / 6.,
        chroma / (1. - (2. * lightness - 1.).abs()),
        lightness,
    ]
}

fn rgb([hue, saturation, lightness]: [f64; 3]) -> [f64; 3] {
    let chroma = (1. - (2. * lightness - 1.).abs()) * saturation;
    let sector = hue * 6.;
    let secondary = chroma * (1. - (sector.rem_euclid(2.) - 1.).abs());
    let components = match sector as u32 {
        0 => [chroma, secondary, 0.],
        1 => [secondary, chroma, 0.],
        2 => [0., chroma, secondary],
        3 => [0., secondary, chroma],
        4 => [secondary, 0., chroma],
        _ => [chroma, 0., secondary],
    };
    components.map(|channel| channel + lightness - chroma / 2.)
}

fn burn(a: f64, b: f64) -> f64 {
    if b == 0. {
        0.
    } else {
        (1. - (1. - a) / b).max(0.)
    }
}

fn dodge(a: f64, b: f64) -> f64 {
    if b == 1. { 1. } else { (a / (1. - b)).min(1.) }
}

fn overlay(a: f64, b: f64) -> f64 {
    if a < 0.5 {
        2. * a * b
    } else {
        1. - 2. * (1. - a) * (1. - b)
    }
}

fn vivid(a: f64, b: f64) -> f64 {
    if b < 0.5 {
        burn(a, 2. * b)
    } else {
        dodge(a, 2. * b - 1.)
    }
}

fn reflect(a: f64, b: f64) -> f64 {
    if b == 1. {
        1.
    } else {
        (a * a / (1. - b)).min(1.)
    }
}

fn reference(mode: u32, base: [f64; 3], layer: [f64; 3], opacity: f64) -> [f64; 3] {
    let hsl_rgb = if (26..=29).contains(&mode) {
        let [ha, sa, la] = hsl(base);
        let [hb, sb, lb] = hsl(layer);
        rgb(match mode {
            26 => [hb, sa, la],
            27 => [ha, sb, la],
            28 => [hb, sb, la],
            _ => [ha, sa, lb],
        })
    } else {
        [0.; 3]
    };
    std::array::from_fn(|i| {
        let (a, b) = (base[i], layer[i]);
        let blended = match mode {
            0 => b,
            1 => a.min(b),
            2 => a * b,
            3 => burn(a, b),
            4 | 20 => (a + b - 1.).max(0.),
            5 => return a.min(b),
            6 => a.max(b),
            7 => a + b - a * b,
            8 => dodge(a, b),
            9 => (a + b).min(1.),
            10 => return a.max(b),
            11 => overlay(a, b),
            12 if b < 0.5 => 2. * a * b + a * a * (1. - 2. * b),
            12 => a.sqrt() * (2. * b - 1.) + 2. * a * (1. - b),
            13 => overlay(b, a),
            14 => vivid(a, b),
            15 if b < 0.5 => (a + 2. * b - 1.).max(0.),
            15 => a + 2. * b - 1.,
            16 if b < 0.5 => a.min(2. * b),
            16 => a.max(2. * b - 1.),
            17 => f64::from(u8::from(vivid(a, b) >= 0.5)),
            18 => (a - b).abs(),
            19 => a + b - 2. * a * b,
            21 => reflect(a, b),
            22 => reflect(b, a),
            23 => 1. - (a - b).abs(),
            24 => (a + b) / 2.,
            25 => 1. - (1. - a - b).abs(),
            26..=29 => hsl_rgb[i],
            30 => base.into_iter().fold(0., f64::max) * b,
            31 => return a + b * opacity,
            32 => a + a * b,
            _ => unreachable!("unexpected oracle mode {mode}"),
        };
        mix(a, blended, opacity)
    })
}

fn assert_pixels(actual: &[u8], expected: &[[u8; 4]], case: &str) {
    assert_eq!(actual.len(), 4 * expected.len(), "{case}");
    for (i, (actual, expected)) in actual.as_chunks::<4>().0.iter().zip(expected).enumerate() {
        assert!(
            actual
                .iter()
                .zip(expected)
                .all(|(&a, &b)| a.abs_diff(b) <= 1),
            "{case} at pixel {i}: {actual:?} != {expected:?}"
        );
        assert_eq!(actual[3], expected[3], "{case} alpha at pixel {i}");
    }
}

#[test]
#[ignore = "requires Vulkan; all native Tint ApplyBlending modes against an independent f64 oracle"]
fn native_tint_blends_all_modes() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
    // RGBA8 brackets 0.5 with 127/128. Tint's uniform reaches 0.5 exactly.
    let base = [
        [0, 48, 127],
        [81, 128, 255],
        [128, 240, 67],
        [255, 0, 205],
        [127, 255, 0],
        [96, 96, 96],
    ];
    let size = [base.len() as u32, 1];
    let pixels: Vec<_> = base
        .into_iter()
        .flat_map(|[r, g, b]| [r, g, b, 255])
        .collect();
    let opacity = 0.37;
    for mode in 1..=32 {
        for color in [
            [0., 0.5, 1.],
            [0.5, 1., 0.],
            [1., 0., 0.5],
            [0.31, 0.74, 0.18],
        ] {
            let effects = vec![ImageEffect::Tint(Tint {
                mask: None,
                alpha: opacity as f32,
                color: color.map(|channel| channel as f32),
                slot: None,
                enabled: true,
                blend_mode: mode,
            })];
            let scene = single_image_scene(size[0], size[1], pixels.clone(), effects);
            let mut renderer = SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
                .expect("prepare native Tint");
            let actual = renderer
                .capture(&gpu, size, Duration::ZERO, 0)
                .expect("Tint readback");
            let expected =
                base.map(|pixel| rgba8(reference(mode, normalize(pixel), color, opacity)));
            assert_pixels(
                &actual,
                &expected,
                &format!("Tint mode {mode}, color {color:?}"),
            );
        }
    }
}

#[test]
#[ignore = "requires Vulkan; native Tint HSL with out-of-range RGB"]
fn native_tint_hsl_saturates_out_of_range_rgb() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
    let base = [[96, 96, 96], [81, 128, 205]];
    let opacity = 0.37;
    for mode in 26..=29 {
        for color in [[1.5_f64, 0.5, 0.5], [2., -1., 0.5], [2., 0.25, 0.5]] {
            let tint = ImageEffect::Tint(Tint {
                mask: None,
                alpha: opacity as f32,
                color: color.map(|channel| channel as f32),
                slot: None,
                enabled: true,
                blend_mode: mode,
            });
            let pixels = base.into_iter().flat_map(|[r, g, b]| [r, g, b, 255]);
            let scene = single_image_scene(2, 1, pixels.collect(), vec![tint]);
            let mut renderer = SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
                .expect("prepare native HSL Tint");
            let actual = renderer
                .capture(&gpu, [2, 1], Duration::ZERO, 0)
                .expect("HSL Tint readback");
            let saturated = color.map(|channel| channel.clamp(0., 1.));
            // Partial opacity over interior base colors gives interior RGB in
            // every case, distinguishing the reference from NaN/Inf saturation.
            let expected =
                base.map(|pixel| rgba8(reference(mode, normalize(pixel), saturated, opacity)));
            assert_pixels(
                &actual,
                &expected,
                &format!("Tint mode {mode}, color {color:?}"),
            );
        }
    }
}

#[test]
#[ignore = "requires Vulkan; exercises scene prefix, indexed composite, and live placement"]
fn layer_color_blend_uses_the_pixel_under_each_fragment() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
    let size = [5, 2];
    let base = [
        [28, 50, 68],
        [90, 127, 128],
        [160, 205, 230],
        [9, 55, 209],
        [155, 24, 87],
        [56, 250, 28],
        [228, 63, 75],
        [99, 119, 179],
        [38, 25, 218],
        [114, 221, 148],
    ];
    let background: Vec<_> = base
        .into_iter()
        .flat_map(|[r, g, b]| [r, g, b, 255])
        .collect();
    for (mode, opacity, color) in [
        (0, 0.3, [1.; 3]),
        (11, 0.3, [1.; 3]),
        (29, 0.6, [0.25, 0.625, 0.5]),
        (11, 2.0_f64, [1.; 3]),
        (11, 0.6, [1.5, -0.5, 0.5]),
    ] {
        let mut scene = single_image_scene(size[0], size[1], background.clone(), Vec::new());
        let mut solid = single_image_scene(1, 1, vec![255; 4], Vec::new())
            .images
            .remove(0);
        solid.size = [3., 1.];
        solid.origin = [1.5, 1.5, 0.];
        let [r, g, b] = color.map(|channel| channel as f32);
        solid.color = [r, g, b, opacity as f32];
        solid.blend_mode = BlendMode::Translucent;
        solid.color_blend_mode = (mode != 0).then_some(mode);
        if mode == 29 {
            solid.mesh = Some(ImageMesh {
                local: vec![[-0.5, 0.5], [0.5, 0.5], [-0.5, -0.5], [0.5, -0.5]],
                uv: vec![[0., 0.], [1., 0.], [0., 1.], [1., 1.]],
                indices: vec![0, 1, 2, 2, 1, 3],
            });
        }
        scene.images.push(solid);
        scene.draw_order = Some(vec![SceneDraw::Image(0), SceneDraw::Image(1)]);
        let mut renderer = SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
            .expect("prepare partial layer");
        let pixels = renderer
            .capture(&gpu, size, Duration::ZERO, 0)
            .expect("scene readback");
        let saturated_color = color.map(|channel: f64| channel.clamp(0., 1.));
        let expected: [_; 10] = std::array::from_fn(|i| {
            let a = normalize(base[i]);
            rgba8(if i < 3 {
                reference(mode, a, saturated_color, opacity.min(1.))
            } else {
                a
            })
        });
        assert_pixels(
            &pixels,
            &expected,
            &format!("layer mode {mode}, opacity {opacity}"),
        );
        assert_eq!(
            renderer.production_statistics().unwrap().history_copies,
            u64::from(mode != 0)
        );

        if mode == 11 && opacity == 0.3 {
            let replacement = [64, 128, 192, 255];
            renderer
                .replace_image_texture(
                    &gpu,
                    1,
                    &DecodedImage {
                        width: 1,
                        height: 1,
                        rgba: replacement.to_vec(),
                    },
                )
                .expect("rebind the layer while keeping the prefix texture");
            renderer
                .set_image_layer(
                    &gpu,
                    1,
                    &ImageLayerState {
                        pivot: [0.; 2],
                        origin: [3.5, 0.5, 0.],
                        size: [3., 1.],
                        scale: [1.; 3],
                        angles: [0.; 3],
                        color: [0.5, 1., 0.5, 0.3],
                        visible: true,
                    },
                )
                .expect("move and recolor the blended layer");
            let actual = renderer
                .capture(&gpu, size, Duration::ZERO, 0)
                .expect("moved scene");
            let expected: [_; 10] = std::array::from_fn(|i| {
                let a = normalize(base[i]);
                rgba8(if i >= 7 {
                    reference(11, a, normalize([32, 128, 96]), opacity)
                } else {
                    a
                })
            });
            assert_pixels(&actual, &expected, "moved and replaced Overlay");
        }
    }
}

struct SceneFixture(PathBuf);

impl SceneFixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "wlr-render-blend-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).unwrap();
        let fixture = Self(root);
        for dir in ["models", "materials", "shaders"] {
            std::fs::create_dir(fixture.0.join(dir)).unwrap();
        }
        fixture.write("project.json", br#"{"type":"scene","file":"scene.json"}"#);
        fixture
    }

    fn write(&self, path: &str, bytes: &[u8]) {
        std::fs::write(self.0.join(path), bytes).unwrap();
    }

    fn write_scene(&self, object: serde_json::Value) {
        let scene = serde_json::json!({
            "general": {
                "orthogonalprojection": {"width": 2, "height": 2},
                "clearcolor": [0.25, 0.25, 0.25],
            },
            "objects": [object],
        });
        self.write("scene.json", &serde_json::to_vec(&scene).unwrap());
    }
}

impl Drop for SceneFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn image_layer_state(image: &SceneImage) -> ImageLayerState {
    ImageLayerState {
        pivot: image.pivot,
        origin: image.origin,
        size: image.size,
        scale: image.scale,
        angles: image.angles,
        color: image.color,
        visible: true,
    }
}

fn fullscreen_snapshot_scene(mode: u32) -> Scene {
    let fixture = SceneFixture::new();
    fixture.write_scene(serde_json::json!({
        "image": "models/fullscreen.json",
        "alignment": "bottom",
        "color": [1.0, 0.0, 0.5],
        "alpha": 0.25,
        "colorBlendMode": mode,
    }));
    fixture.write(
        "models/fullscreen.json",
        br#"{"material":"materials/fullscreen.json","fullscreen":true,"passthrough":true}"#,
    );
    fixture.write(
        "materials/fullscreen.json",
        br#"{"passes":[{"shader":"fullscreen","blending":"normal","textures":["_rt_FullFrameBuffer"]}]}"#,
    );
    fixture.write(
        "shaders/fullscreen.vert",
        b"attribute vec3 a_Position; attribute vec2 a_TexCoord; varying vec2 uv;
void main() { gl_Position = vec4(a_Position, 1.0); uv = a_TexCoord; }",
    );
    fixture.write(
        "shaders/fullscreen.frag",
        b"uniform sampler2D g_Texture0; varying vec2 uv;
uniform float g_UserAlpha; uniform vec3 g_Color;
void main() {
    vec4 prefix = texSample2D(g_Texture0, uv);
    gl_FragColor = vec4(g_UserAlpha < 0.5 ? g_Color : prefix.rgb, prefix.a);
}",
    );
    let worker = PathBuf::from(
        std::env::var_os("WLR_SHADER_WORKER").expect("WLR_SHADER_WORKER must name the worker"),
    );
    let metadata = wlr_content::load_project(&fixture.0).unwrap();
    let options = SceneLoadOptions {
        shader_host: &wlr_shader_worker::ShaderWorkerLauncher::new(&worker),
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
    };
    wlr_content::load_scene_with_options(&fixture.0, None, &metadata, &options)
        .expect("load the synthetic authored fullscreen scene")
}

#[test]
#[ignore = "requires Vulkan; WLR_SHADER_WORKER and an authored fullscreen scene snapshot"]
fn fixed_placement_snapshot_can_hide_and_show_again() {
    let scene = fullscreen_snapshot_scene(0);
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
    let mut renderer = SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
        .expect("prepare fullscreen snapshot");
    let mut state = image_layer_state(&scene.images[0]);

    renderer
        .set_image_layer(&gpu, 0, &state)
        .expect("show snapshot");
    let first = renderer.capture(&gpu, [2, 2], Duration::ZERO, 0).unwrap();
    assert_pixels(&first, &[[255, 0, 128, 255]; 4], "visible");

    state.visible = false;
    renderer
        .set_image_layer(&gpu, 0, &state)
        .expect("hide snapshot");
    let hidden = renderer.capture(&gpu, [2, 2], Duration::ZERO, 0).unwrap();
    assert_pixels(&hidden, &[[64, 64, 64, 255]; 4], "hidden");

    state.visible = true;
    renderer
        .set_image_layer(&gpu, 0, &state)
        .expect("show snapshot again");
    let visible_again = renderer.capture(&gpu, [2, 2], Duration::ZERO, 0).unwrap();
    assert_eq!(visible_again, first);
}

#[test]
#[ignore = "requires Vulkan; WLR_SHADER_WORKER and the live builtins of a blended authored base"]
fn blended_authored_base_uses_live_object_builtins() {
    let scene = fullscreen_snapshot_scene(11);
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
    let mut renderer = SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
        .expect("prepare blended fullscreen snapshot");
    let initial = renderer.capture(&gpu, [2, 2], Duration::ZERO, 0).unwrap();
    assert_pixels(
        &initial,
        &[[128, 0, 64, 255]; 4],
        "authored color and alpha",
    );

    let mut state = image_layer_state(&scene.images[0]);
    state.color = [0., 1., 0.5, 0.25];
    renderer
        .set_image_layer(&gpu, 0, &state)
        .expect("change base color");
    let recolored = renderer.capture(&gpu, [2, 2], Duration::ZERO, 0).unwrap();
    assert_pixels(&recolored, &[[0, 128, 64, 255]; 4], "live color");

    state.color[3] = 0.75;
    renderer
        .set_image_layer(&gpu, 0, &state)
        .expect("change base alpha");
    let alpha_changed = renderer.capture(&gpu, [2, 2], Duration::ZERO, 0).unwrap();
    assert_pixels(
        &alpha_changed,
        &[[32, 32, 32, 255]; 4],
        "live alpha selects prefix",
    );
}

#[test]
#[ignore = "requires Vulkan; JSON and live Overlay opacity agree"]
fn overlay_matches_json_alpha_two_and_normalized_live_update() {
    let fixture = SceneFixture::new();
    fixture.write_scene(serde_json::json!({
        "image": "models/white.json",
        "size": [2, 2],
        "alpha": 2,
        "colorBlendMode": 11,
    }));
    fixture.write(
        "models/white.json",
        br#"{"material":"materials/white.json"}"#,
    );
    fixture.write(
        "materials/white.json",
        br#"{"passes":[{"shader":"genericimage2","blending":"translucent","textures":["white"]}]}"#,
    );
    fixture.write(
        "shaders/genericimage2.vert",
        include_bytes!("../../../wlr-content/src/shader/reference/genericimage2.vert"),
    );
    fixture.write(
        "shaders/genericimage2.frag",
        include_bytes!("../../../wlr-content/src/shader/reference/genericimage2.frag"),
    );
    let mut tex = b"TEXV0005\0TEXI0001\0".to_vec();
    for n in [0_u32, 2, 1, 1, 1, 1, 0] {
        tex.extend_from_slice(&n.to_le_bytes());
    }
    tex.extend_from_slice(b"TEXB0001\0");
    for n in [1_u32, 1, 1, 1, 4] {
        tex.extend_from_slice(&n.to_le_bytes());
    }
    tex.extend_from_slice(&[255; 4]);
    fixture.write("materials/white.tex", &tex);

    let scene = wlr_content::load_scene(&fixture.0, None).expect("load JSON Overlay");
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
    let mut renderer = SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
        .expect("prepare JSON Overlay");
    let json = renderer.capture(&gpu, [2, 2], Duration::ZERO, 0).unwrap();

    let mut state = image_layer_state(&scene.images[0]);
    // SceneScript normalizes a live alpha of 2 before sending the layer state.
    state.color[3] = 1.;
    renderer
        .set_image_layer(&gpu, 0, &state)
        .expect("apply live opacity");
    let live = renderer.capture(&gpu, [2, 2], Duration::ZERO, 0).unwrap();
    assert_pixels(&live, &[[128, 128, 128, 255]; 4], "opaque white Overlay");
    assert_eq!(json, live);
}
