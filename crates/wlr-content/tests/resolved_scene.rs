//! Resolved metadata and import authority reach Scene admission together.
#[path = "support/shader_host.rs"]
mod shader_host;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
use wlr_content::{
    ContentError, SceneLoadOptions, load_scene_from_resolved,
    load_scene_from_resolved_with_options, resolve_project,
};
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture {
    root: PathBuf,
    base: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-resolved-scene-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).unwrap();
        let base = root.join("base");
        std::fs::create_dir(&base).unwrap();
        let fixture = Self { root, base };
        fixture.write("project.json",&serde_json::to_vec(&json!({"type":"scene","file":"scene.json","general":{"properties":{
            "opacity":{"type":"slider","value":1},"picture":{"type":"scenetexture","value":null}
        }}})).unwrap());
        fixture.write(
            "scene.json",
            &serde_json::to_vec(
                &json!({"general":{"orthogonalprojection":{"width":32,"height":16}},
            "objects":[{"image":"models/image.json","size":[2,2],"alpha":{"user":"opacity"}}]}),
            )
            .unwrap(),
        );
        fixture.write(
            "models/image.json",
            br#"{"material":"materials/image.json"}"#,
        );
        fixture.write("materials/image.json",br#"{"passes":[{"shader":"genericimage2","blending":"translucent","textures":["image"]}]}"#);
        fixture.write(
            "shaders/genericimage2.vert",
            include_bytes!("../src/shader/reference/genericimage2.vert"),
        );
        fixture.write(
            "shaders/genericimage2.frag",
            include_bytes!("../src/shader/reference/genericimage2.frag"),
        );
        let mut tex = b"TEXV0005\0TEXI0001\0".to_vec();
        for n in [0u32, 2, 2, 2, 2, 2, 0] {
            tex.extend_from_slice(&n.to_le_bytes());
        }
        tex.extend_from_slice(b"TEXB0001\0");
        for n in [1u32, 1, 2, 2, 16] {
            tex.extend_from_slice(&n.to_le_bytes());
        }
        tex.extend_from_slice(&[11, 22, 33, 255].repeat(4));
        fixture.write("materials/image.tex", &tex);
        fixture
    }
    fn write(&self, name: &str, bytes: &[u8]) {
        let p = self.base.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, bytes).unwrap();
    }
    fn preset(&self, name: &str, dependency: &str, values: Value) -> PathBuf {
        let p = self.root.join(name);
        std::fs::create_dir(&p).unwrap();
        std::fs::write(
            p.join("project.json"),
            serde_json::to_vec(&json!({"dependency":dependency,"preset":values})).unwrap(),
        )
        .unwrap();
        p
    }
    fn selected(&self, values: Value) -> wlr_content::ResolvedProject {
        let p = self.preset("selected", "base", values);
        resolve_project(&p, &BTreeMap::from([("base".into(), self.base.clone())])).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn scalar_presets_keep_the_effective_snapshot_in_both_scene_entrypoints() {
    let f = Fixture::new();
    let resolved = f.selected(json!({"opacity":0.25,"external":"files/not-a-schema-import"}));
    f.write("project.json", br#"{"type":"web","file":"missing.html"}"#);
    let scene = load_scene_from_resolved(&resolved, None).unwrap();
    assert_eq!(scene.images[0].color[3], 0.25);
    let options = SceneLoadOptions {
        shader_host: &shader_host::NoCompile,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &(|| false),
    };
    let with_options = load_scene_from_resolved_with_options(&resolved, None, &options).unwrap();
    assert_eq!(with_options.images[0].color, scene.images[0].color);
    assert_eq!(
        with_options.images[0].source.as_texture(),
        scene.images[0].source.as_texture()
    );
}

#[test]
fn unused_nonempty_import_has_no_import_io_or_base_namespace_fallback() {
    let f = Fixture::new();
    let resolved = f.selected(json!({"picture":"files/missing.gif"}));
    assert!(resolved.value_import_origin("picture").is_some());
    // No usertextures slot references picture. Missing imported data stays unused.
    for with_options in [false, true] {
        let options = SceneLoadOptions {
            shader_host: &shader_host::NoCompile,
            deadline: Instant::now() + Duration::from_secs(30),
            cancel: &(|| false),
        };
        let scene = if with_options {
            load_scene_from_resolved_with_options(&resolved, None, &options)
        } else {
            load_scene_from_resolved(&resolved, None)
        }
        .unwrap();
        assert_eq!(
            scene.images[0].source.as_texture().unwrap().rgba,
            [11, 22, 33, 255].repeat(4)
        );
    }
}

#[test]
fn null_and_empty_overrides_are_preserved_without_inventing_import_or_clear_behavior() {
    for value in [Value::Null, json!("")] {
        let f = Fixture::new();
        let inner = f.preset("inner", "base", json!({"picture":"files/inner.gif"}));
        let outer = f.preset("outer", "inner", json!({"picture":value}));
        let resolved = resolve_project(
            &outer,
            &BTreeMap::from([("base".into(), f.base.clone()), ("inner".into(), inner)]),
        )
        .unwrap();
        assert_eq!(
            resolved.properties().definitions()["picture"].value(),
            Some(&value)
        );
        assert!(resolved.value_import_origin("picture").is_some());
        let scene = load_scene_from_resolved(&resolved, None).unwrap();
        assert_eq!(
            scene.images[0].source.as_texture().unwrap().rgba,
            [11, 22, 33, 255].repeat(4)
        );
    }
    let f = Fixture::new();
    let resolved = f.selected(json!({"picture":17}));
    // The malformed value has no texture binding, so it is not interpreted.
    assert!(load_scene_from_resolved(&resolved, None).is_ok());
}

#[test]
fn shader_options_cancel_and_deadline_refuse_before_any_asset_or_worker_request() {
    let f = Fixture::new();
    let resolved = f.selected(json!({"opacity":0.25}));
    f.write("scene.pkg", b"poisoned container");
    for (cancel, deadline) in [
        (true, Instant::now() + Duration::from_secs(30)),
        (false, Instant::now() - Duration::from_secs(1)),
    ] {
        let options = SceneLoadOptions {
            shader_host: &shader_host::NoCompile,
            deadline,
            cancel: &(|| cancel),
        };
        assert!(
            matches!(load_scene_from_resolved_with_options(&resolved,None,&options),Err(ContentError::Invalid{asset,reason}) if asset=="project.json" && (reason.contains("cancelled") || reason.contains("deadline")))
        );
    }
}

fn png(color: [u8; 4]) -> Vec<u8> {
    use image::ImageEncoder;
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(&color.repeat(6), 3, 2, image::ExtendedColorType::Rgba8)
        .unwrap();
    bytes
}
fn bind_picture(f: &Fixture) {
    f.write("materials/image.json",br#"{"passes":[{"shader":"genericimage2","blending":"translucent","textures":["image"],"usertextures":["picture"]}]}"#);
}
fn imported(scene: &wlr_content::Scene) -> &wlr_content::RawImageSource {
    match &scene.images[0].source {
        wlr_content::ImageSource::Raw(image) => image,
        _ => panic!("expected retained imported resource"),
    }
}

#[test]
fn active_import_uses_winning_anchored_origin_and_preserves_quad_not_canvas() {
    let f = Fixture::new();
    bind_picture(&f);
    f.write(
        "models/image.json",
        br#"{"material":"materials/image.json","width":13,"height":7}"#,
    );
    f.write("scene.json",br#"{"general":{"orthogonalprojection":{"width":32,"height":16}},"objects":[{"image":"models/image.json"}]}"#);
    let inner = f.preset("inner", "base", json!({"picture":"files/same.png"}));
    let outer = f.preset("outer", "inner", json!({"picture":"files/same.png"}));
    for (root, color) in [(&inner, [1, 2, 3, 255]), (&outer, [91, 82, 73, 128])] {
        std::fs::create_dir(root.join("files")).unwrap();
        std::fs::write(root.join("files/same.png"), png(color)).unwrap();
    }
    f.write("files/same.png", &png([11, 22, 33, 255]));
    let resolved = resolve_project(
        &outer,
        &BTreeMap::from([("base".into(), f.base.clone()), ("inner".into(), inner)]),
    )
    .unwrap();
    // The retained import descriptor remains authoritative after directory rename.
    std::fs::rename(&outer, f.root.join("moved-outer")).unwrap();
    std::fs::remove_file(f.base.join("materials/image.tex")).unwrap();
    let scene = load_scene_from_resolved(&resolved, None).unwrap();
    let raw = imported(&scene);
    assert_eq!(raw.extent(), [3, 2]);
    assert_eq!(raw.retained_bytes(), 24);
    assert_eq!(
        raw.frame_at(Duration::ZERO).rgba,
        [91, 82, 73, 128].repeat(6)
    );
    assert_eq!(raw.sampling().address, wlr_content::TextureAddress::Repeat);
    assert_eq!(scene.images[0].size, [13., 7.]);
}

#[test]
fn missing_winning_import_never_falls_back_to_inner_base_or_original_tex() {
    let f = Fixture::new();
    bind_picture(&f);
    let inner = f.preset("inner", "base", json!({"picture":"files/same.png"}));
    std::fs::create_dir(inner.join("files")).unwrap();
    std::fs::write(inner.join("files/same.png"), png([1, 2, 3, 255])).unwrap();
    let outer = f.preset("outer", "inner", json!({"picture":"files/same.png"}));
    f.write("files/same.png", &png([4, 5, 6, 255]));
    let resolved = resolve_project(
        &outer,
        &BTreeMap::from([("base".into(), f.base.clone()), ("inner".into(), inner)]),
    )
    .unwrap();
    assert!(
        matches!(load_scene_from_resolved(&resolved,None),Err(ContentError::Invalid{asset,reason}) if asset=="files/same.png" && reason=="preset import not found")
    );
}

#[test]
fn active_empty_keeps_exact_original_but_null_traversal_and_symlink_refuse() {
    let f = Fixture::new();
    bind_picture(&f);
    let resolved = f.selected(json!({"picture":""}));
    assert_eq!(
        load_scene_from_resolved(&resolved, None).unwrap().images[0]
            .source
            .as_texture()
            .unwrap()
            .rgba,
        [11, 22, 33, 255].repeat(4)
    );
    let null = f.preset("null", "base", json!({"picture":Value::Null}));
    let resolved =
        resolve_project(&null, &BTreeMap::from([("base".into(), f.base.clone())])).unwrap();
    assert!(
        matches!(load_scene_from_resolved(&resolved, None), Err(ContentError::Unsupported {asset,feature}) if asset=="materials/image.json" && feature=="input: scene_texture_null: null replacement semantics are not supported")
    );

    // These bytes successfully decode through the permitted import path below.
    // Both forbidden paths target this exact valid PNG, with a color distinct
    // from the original TEX; following either cannot hide behind decode failure.
    let outside_color = [199, 23, 71, 255];
    let outside_png = png(outside_color);
    let positive = f.preset("positive", "base", json!({"picture":"files/valid.png"}));
    std::fs::create_dir(positive.join("files")).unwrap();
    std::fs::write(positive.join("files/valid.png"), &outside_png).unwrap();
    let resolved = resolve_project(
        &positive,
        &BTreeMap::from([("base".into(), f.base.clone())]),
    )
    .unwrap();
    let scene = load_scene_from_resolved(&resolved, None).unwrap();
    // The square layer shows the square middle of the 3x2 picture.
    assert_eq!(
        imported(&scene).frame_at(Duration::ZERO).rgba,
        outside_color.repeat(4)
    );

    let traversal = f.preset(
        "traversal",
        "base",
        json!({"picture":"files/../outside.png"}),
    );
    std::fs::create_dir(traversal.join("files")).unwrap();
    std::fs::write(traversal.join("outside.png"), &outside_png).unwrap();
    let resolved = resolve_project(
        &traversal,
        &BTreeMap::from([("base".into(), f.base.clone())]),
    )
    .unwrap();
    assert!(
        matches!(load_scene_from_resolved(&resolved, None), Err(ContentError::Invalid {asset,reason}) if asset=="materials/image.json" && reason=="input: asset_namespace: expected bounded relative asset path")
    );

    let root = f.preset("link", "base", json!({"picture":"files/link.png"}));
    std::fs::create_dir(root.join("files")).unwrap();
    std::fs::write(root.join("outside.png"), &outside_png).unwrap();
    std::os::unix::fs::symlink(root.join("outside.png"), root.join("files/link.png")).unwrap();
    let resolved =
        resolve_project(&root, &BTreeMap::from([("base".into(), f.base.clone())])).unwrap();
    assert!(
        matches!(load_scene_from_resolved(&resolved, None), Err(ContentError::Invalid {asset,reason}) if asset=="files/link.png" && reason=="symlink or traversal leaves permitted asset namespace")
    );
}

/// Four 64x32 bars, left to right.
const BARS: [[u8; 4]; 4] = [
    [255, 0, 0, 255],
    [0, 255, 0, 255],
    [0, 0, 255, 255],
    [255, 255, 0, 255],
];

fn strip(bars: [[u8; 4]; 4]) -> image::RgbaImage {
    image::RgbaImage::from_fn(256, 32, |x, _| image::Rgba(bars[x as usize / 64]))
}

/// One row repeated: the left half of a 64x32 picture in one colour, the right in another.
fn halves(left: [u8; 4], right: [u8; 4]) -> Vec<u8> {
    [left.repeat(32), right.repeat(32)].concat().repeat(32)
}

/// Layers of the given sizes that all show the picture of the person.
fn picture_layers(f: &Fixture, sizes: &[[u32; 2]]) {
    bind_picture(f);
    let objects: Vec<_> = sizes
        .iter()
        .map(|size| json!({"image":"models/image.json","size":size}))
        .collect();
    let scene =
        json!({"general":{"orthogonalprojection":{"width":64,"height":32}},"objects":objects});
    f.write("scene.json", &serde_json::to_vec(&scene).unwrap());
}

fn show(f: &Fixture, name: &str, bytes: &[u8]) -> wlr_content::Scene {
    let root = f.preset(name, "base", json!({"picture":format!("files/{name}")}));
    std::fs::create_dir(root.join("files")).unwrap();
    std::fs::write(root.join("files").join(name), bytes).unwrap();
    let resolved =
        resolve_project(&root, &BTreeMap::from([("base".into(), f.base.clone())])).unwrap();
    load_scene_from_resolved(&resolved, None).unwrap()
}

fn encoded(picture: &image::RgbaImage) -> Vec<u8> {
    let mut bytes = std::io::Cursor::new(Vec::new());
    picture
        .write_to(&mut bytes, image::ImageFormat::Png)
        .unwrap();
    bytes.into_inner()
}

fn layer_picture(scene: &wlr_content::Scene, index: usize) -> &wlr_content::RawImageSource {
    match &scene.images[index].source {
        wlr_content::ImageSource::Raw(image) => image,
        _ => panic!("expected the picture of the person"),
    }
}

/// Wallpaper Engine crops the picture a person picks to the shape of the layer.
#[test]
fn a_picked_picture_fills_the_layer_by_its_middle_instead_of_being_squeezed() {
    let f = Fixture::new();
    picture_layers(&f, &[[64, 32]]);
    let scene = show(&f, "strip.png", &encoded(&strip(BARS)));
    let picture = layer_picture(&scene, 0);
    assert_eq!(picture.extent(), [64, 32]);
    assert_eq!(
        picture.frame_at(Duration::ZERO).rgba,
        halves(BARS[1], BARS[2])
    );
    assert_eq!(scene.images[0].size, [64., 32.]);
}

#[test]
fn every_frame_of_a_picked_gif_is_cropped_like_a_still_picture() {
    let f = Fixture::new();
    picture_layers(&f, &[[64, 32]]);
    let mut bytes = Vec::new();
    {
        let mut encoder = image::codecs::gif::GifEncoder::new(&mut bytes);
        let [a, b, c, d] = BARS;
        for bars in [[a, b, c, d], [c, a, d, b]] {
            let delay = image::Delay::from_numer_denom_ms(100, 1);
            encoder
                .encode_frame(image::Frame::from_parts(strip(bars), 0, 0, delay))
                .unwrap();
        }
    }
    let scene = show(&f, "strip.gif", &bytes);
    let picture = layer_picture(&scene, 0);
    assert_eq!(picture.extent(), [64, 32]);
    for (time, left, right) in [(0, BARS[1], BARS[2]), (100, BARS[0], BARS[3])] {
        let shown = picture.frame_at(Duration::from_millis(time));
        assert_eq!(shown.rgba, halves(left, right), "at {time} ms");
    }
}

#[test]
fn layers_of_one_shape_share_a_picture_and_another_shape_gets_its_own_part() {
    let f = Fixture::new();
    picture_layers(&f, &[[64, 32], [128, 64], [32, 32], [256, 32]]);
    let source = strip(BARS);
    let scene = show(&f, "strip.png", &encoded(&source));
    let extents = [0, 1, 2, 3].map(|index| layer_picture(&scene, index).extent());
    assert_eq!(extents, [[64, 32], [64, 32], [32, 32], [256, 32]]);
    assert!(std::ptr::eq(
        layer_picture(&scene, 0).image(),
        layer_picture(&scene, 1).image()
    ));
    let whole = layer_picture(&scene, 3).frame_at(Duration::ZERO);
    assert_eq!(
        whole.rgba,
        source.into_raw(),
        "a picture of the layer's shape is whole"
    );
}

#[test]
fn active_gif_retains_all_frames_and_each_output_can_sample_its_active_time() {
    let f = Fixture::new();
    bind_picture(&f);
    let root = f.preset("gif", "base", json!({"picture":"files/image.gif"}));
    std::fs::create_dir(root.join("files")).unwrap();
    let mut bytes = Vec::new();
    {
        let mut encoder = image::codecs::gif::GifEncoder::new(&mut bytes);
        encoder
            .set_repeat(image::codecs::gif::Repeat::Infinite)
            .unwrap();
        for color in [[31, 47, 59, 255], [101, 113, 127, 255]] {
            encoder
                .encode_frame(image::Frame::from_parts(
                    image::RgbaImage::from_pixel(3, 2, image::Rgba(color)),
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(20, 1),
                ))
                .unwrap();
        }
    }
    std::fs::write(root.join("files/image.gif"), bytes).unwrap();
    let resolved =
        resolve_project(&root, &BTreeMap::from([("base".into(), f.base.clone())])).unwrap();
    let scene = load_scene_from_resolved(&resolved, None).unwrap();
    let raw = imported(&scene);
    assert_eq!(raw.frame_count(), 2);
    assert_eq!(
        raw.frame_at(Duration::ZERO).rgba,
        [31, 47, 59, 255].repeat(4),
        "the square layer shows the square middle of the 3x2 picture"
    );
    assert_eq!(
        raw.frame_at(Duration::from_millis(20)).rgba,
        [101, 113, 127, 255].repeat(4)
    );
    assert_eq!(raw.frame_index(Duration::from_millis(40)), 0);
}

#[test]
fn import_without_quad_metadata_refuses_instead_of_loading_hidden_original_texture() {
    let f = Fixture::new();
    bind_picture(&f);
    f.write("scene.json",br#"{"general":{"orthogonalprojection":{"width":32,"height":16}},"objects":[{"image":"models/image.json"}]}"#);
    let root = f.preset("sizing", "base", json!({"picture":"files/image.png"}));
    std::fs::create_dir(root.join("files")).unwrap();
    std::fs::write(root.join("files/image.png"), png([1, 2, 3, 255])).unwrap();
    std::fs::remove_file(f.base.join("materials/image.tex")).unwrap();
    let resolved =
        resolve_project(&root, &BTreeMap::from([("base".into(), f.base.clone())])).unwrap();
    assert!(
        matches!(load_scene_from_resolved(&resolved,None),Err(ContentError::Unsupported{asset,feature}) if asset=="scene.json" && feature=="imported image needs explicit object size or model dimensions")
    );
}

#[test]
fn active_base_and_named_effect_imports_prepare_through_owned_worker_once_per_pass() {
    let f = Fixture::new();
    f.write("materials/image.json",br#"{"passes":[{"shader":"imported_base","textures":["original"],"usertextures":["picture"]}]}"#);
    f.write("shaders/imported_base.vert",b"attribute vec3 a_Position; attribute vec2 a_TexCoord; uniform mat4 g_ModelViewProjectionMatrix; varying vec2 uv; void main(){uv=a_TexCoord;gl_Position=g_ModelViewProjectionMatrix*vec4(a_Position,1.0);}");
    f.write("shaders/imported_base.frag",b"uniform sampler2D g_Texture0; varying vec2 uv; void main(){gl_FragColor=texSample2D(g_Texture0,uv);}");
    f.write(
        "effect.json",
        br#"{"passes":[{"material":"materials/effect.json"}]}"#,
    );
    f.write("materials/effect.json",br#"{"passes":[{"shader":"imported_effect","textures":[null,"ordinary-mask"],"usertextures":[null,"picture"]}]}"#);
    f.write("shaders/imported_effect.vert",b"attribute vec3 a_Position; attribute vec2 a_TexCoord; varying vec2 uv;void main(){uv=a_TexCoord;gl_Position=vec4(a_Position,1.0);}");
    f.write("shaders/imported_effect.frag",b"uniform sampler2D g_Texture0;uniform sampler2D g_Texture1;varying vec2 uv;void main(){gl_FragColor=texSample2D(g_Texture0,uv)*texSample2D(g_Texture1,uv);}");
    f.write("scene.json",br#"{"general":{"orthogonalprojection":{"width":32,"height":16}},"objects":[{"image":"models/image.json","size":[11,7],"effects":[{"file":"effect.json","passes":[{}]}]}]}"#);
    let root = f.preset("worker", "base", json!({"picture":"files/image.png"}));
    std::fs::create_dir(root.join("files")).unwrap();
    std::fs::write(root.join("files/image.png"), png([17, 29, 43, 255])).unwrap();
    let resolved =
        resolve_project(&root, &BTreeMap::from([("base".into(), f.base.clone())])).unwrap();
    let options = SceneLoadOptions {
        shader_host: &shader_host::InProcess,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &(|| false),
    };
    let scene = load_scene_from_resolved_with_options(&resolved, None, &options).unwrap();
    let wlr_content::ImageSource::AuthoredBase(base) = &scene.images[0].source else {
        panic!("expected authored base")
    };
    assert_eq!(base.output_extent, [11, 7]);
    let wlr_content::PassTexture::Raw(base_image) = &base.textures[&0] else {
        panic!("expected owned import")
    };
    assert_eq!(base_image.extent(), [3, 2]);
    let wlr_content::ImageEffect::AuthoredPass(effect) = &scene.images[0].effects[0] else {
        panic!("expected authored effect")
    };
    assert!(matches!(
        effect.textures[&0],
        wlr_content::PassTexture::CurrentImage(_)
    ));
    let wlr_content::PassTexture::Raw(mask) = &effect.textures[&1] else {
        panic!("expected named import")
    };
    assert!(std::ptr::eq(base_image.image(), mask.image()));
}

#[test]
fn resolved_budget_keeps_import_authority_threshold_snapshot_and_cancel_boundary() {
    use image::ImageEncoder;
    use wlr_content::{SceneCpuBudget, load_scene_from_resolved_with_budget};
    let f = Fixture::new();
    bind_picture(&f);
    let selected = f.preset(
        "budget",
        "base",
        json!({"picture":"files/image.png","opacity":0.25}),
    );
    std::fs::create_dir(selected.join("files")).unwrap();
    let pixels = [31, 47, 59, 255].repeat(300 * 300);
    let mut encoded = Vec::new();
    image::codecs::png::PngEncoder::new(&mut encoded)
        .write_image(&pixels, 300, 300, image::ExtendedColorType::Rgba8)
        .unwrap();
    std::fs::write(selected.join("files/image.png"), encoded).unwrap();
    // Same relative path in the base is deliberately invalid: only the selected
    // preset's retained import authority can produce these pixels.
    f.write("files/image.png", b"not an image");
    let resolved = resolve_project(
        &selected,
        &BTreeMap::from([("base".into(), f.base.clone())]),
    )
    .unwrap();
    f.write("project.json", br#"{"type":"web","file":"missing.html"}"#);
    let error = load_scene_from_resolved_with_budget(
        &resolved,
        None,
        SceneCpuBudget::from_mib(1).unwrap(),
        None,
    )
    .unwrap_err();
    assert!(
        matches!(error,ContentError::Invalid{reason,..} if reason=="raw image retained and scratch buffers exceed decoded budget"),
        "one MiB must refuse 360,000 retained + 1,080,000 scratch bytes"
    );
    let options = SceneLoadOptions {
        shader_host: &shader_host::NoCompile,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &(|| false),
    };
    let scene = load_scene_from_resolved_with_budget(
        &resolved,
        None,
        SceneCpuBudget::from_mib(2).unwrap(),
        Some(&options),
    )
    .unwrap();
    assert_eq!(scene.images[0].color[3], 0.25);
    let raw = imported(&scene);
    assert_eq!(raw.retained_bytes(), 360_000);
    assert_eq!(raw.frame_at(Duration::ZERO).rgba, pixels);
    let default = load_scene_from_resolved(&resolved, None).unwrap();
    assert_eq!(imported(&default).frame_at(Duration::ZERO).rgba, pixels);
    f.write("scene.json", b"not JSON");
    let cancelled = SceneLoadOptions {
        cancel: &(|| true),
        ..options
    };
    assert!(matches!(load_scene_from_resolved_with_budget(
        &resolved,None,SceneCpuBudget::from_mib(512).unwrap(),Some(&cancelled)),
        Err(ContentError::Invalid{asset,reason}) if asset=="project.json" && reason=="scene preparation cancelled"));
}
