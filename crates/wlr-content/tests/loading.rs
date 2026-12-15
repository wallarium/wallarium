use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use wlr_content::{ContentError, load_scene};

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-content-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(root.join("models")).unwrap();
        std::fs::create_dir_all(root.join("materials")).unwrap();
        std::fs::create_dir_all(root.join("shaders")).unwrap();
        let f = Self(root);
        for (name, source) in SHADERS {
            f.write(name, source);
        }
        f.write(
            "project.json",
            br#"{"type":"scene","title":"Synthetic corners","file":"scene.json"}"#,
        );
        f.write("scene.json", br#"{"general":{"orthogonalprojection":{"width":2,"height":2},"clearcolor":"0.1 0.2 0.3"},"objects":[{"image":"models/corners.json","origin":"1 1 0","size":"2 2","angles":"0 0 0"}]}"#);
        f.write(
            "models/corners.json",
            br#"{"material":"materials/corners.json"}"#,
        );
        f.write("materials/corners.json",br#"{"passes":[{"shader":"genericimage2","blending":"translucent","textures":["corners"]}]}"#);
        f.write("materials/corners.tex", &rgba_tex());
        f
    }
    fn particle() -> Self {
        let f = Self::new();
        std::fs::create_dir_all(f.path().join("particles")).unwrap();
        f.write("scene.json",br#"{"general":{"orthogonalprojection":{"width":2,"height":2}},"objects":[{"particle":"particles/test.json"}]}"#);
        f.write("particles/test.json",br#"{"flags":4,"maxcount":1,"material":"materials/particle.json","emitter":[{"name":"sphererandom"}],"renderer":[{"name":"sprite"}],"initializer":[],"operator":[]}"#);
        f.write("materials/particle.json",br#"{"passes":[{"shader":"genericparticle","blending":"additive","textures":["corners"]}]}"#);
        f
    }
    fn write(&self, name: &str, data: &[u8]) {
        std::fs::write(self.0.join(name), data).unwrap();
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
const SHADERS: [(&str, &[u8]); 4] = [
    (
        "shaders/genericimage2.vert",
        include_bytes!("../src/shader/reference/genericimage2.vert"),
    ),
    (
        "shaders/genericimage2.frag",
        include_bytes!("../src/shader/reference/genericimage2.frag"),
    ),
    (
        "shaders/genericparticle.vert",
        include_bytes!("../src/shader/reference/genericparticle.vert"),
    ),
    (
        "shaders/genericparticle.frag",
        include_bytes!("../src/shader/reference/genericparticle.frag"),
    ),
];

fn package(name: &str, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&8u32.to_le_bytes());
    out.extend_from_slice(b"PKGV0003");
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&(name.len() as u32).to_le_bytes());
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn rgba_tex() -> Vec<u8> {
    let mut out = b"TEXV0005\0TEXI0001\0".to_vec();
    for n in [0u32, 2, 2, 2, 2, 2, 0] {
        out.extend_from_slice(&n.to_le_bytes());
    }
    out.extend_from_slice(b"TEXB0001\0");
    for n in [1u32, 1, 2, 2, 16] {
        out.extend_from_slice(&n.to_le_bytes());
    }
    out.extend_from_slice(&[
        255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 128,
    ]);
    out
}

#[test]
fn loads_asymmetric_scene_without_gpu_and_preserves_rgba_order() {
    let fixture = Fixture::new();
    let scene = load_scene(fixture.path(), None).unwrap();
    assert_eq!((scene.width, scene.height), (2, 2));
    assert_eq!(scene.clear_color, [0.1, 0.2, 0.3, 1.0]);
    assert_eq!(scene.images.len(), 1);
    assert_eq!(scene.images[0].origin, [1.0, 1.0, 0.0]);
    assert_eq!(
        scene.images[0].source.as_texture().unwrap().rgba,
        [
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 128
        ]
    );
}

#[test]
fn decimal_package_family_loads_scene_payload_without_version_allowlist() {
    let fixture = Fixture::new();
    let loose = load_scene(fixture.path(), None).unwrap();
    let scene_path = fixture.path().join("scene.json");
    let payload = std::fs::read(&scene_path).unwrap();
    std::fs::remove_file(scene_path).unwrap();
    let mut bytes = package("scene.json", &payload);
    bytes[4..12].copy_from_slice(b"PKGV0024");
    fixture.write("scene.pkg", &bytes);
    let loaded = load_scene(fixture.path(), None).unwrap();
    assert_eq!((loaded.width, loaded.height), (2, 2));
    assert_eq!(loaded.clear_color, [0.1, 0.2, 0.3, 1.0]);
    assert_eq!(loaded.images.len(), 1);
    assert_eq!(
        loaded.images[0].source.as_texture().unwrap().rgba,
        loose.images[0].source.as_texture().unwrap().rgba
    );
}

#[test]
fn unknown_object_shader_and_script_are_capability_errors() {
    let fixture = Fixture::new();
    fixture.write(
        "materials/corners.json",
        br#"{"passes":[{"shader":"unknown","textures":["corners"]}]}"#,
    );
    assert!(matches!(
        load_scene(fixture.path(), None),
        Err(ContentError::Unsupported { .. })
    ));
    fixture.write("scene.json",br#"{"general":{"orthogonalprojection":{"width":2,"height":2}},"objects":[{"text":"Hello"}]}"#);
    assert!(matches!(
        load_scene(fixture.path(), None),
        Err(ContentError::Unsupported { .. })
    ));
}

const TEXT_RASTER_FONT: &[u8] =
    include_bytes!("../../../fixtures/fonts/dejavu-sans/DejaVuSans.ttf");

#[test]
fn typographic_spaces_rasterize_in_line_and_paragraph() {
    use wlr_content::{Limits, TextLayout, rasterize_text, rasterize_text_layout};

    let limits = Limits::default();
    // DejaVu Sans has 2048 units per em, A/B advances of 1401/1405, and
    // empty outlines for all three spaces. A's ink ends before pixel 22.
    for (space, advance) in [('\u{2009}', 409.0), ('\u{202f}', 409.0), ('\u{200b}', 0.0)] {
        let input = format!("A{space}B");
        let line = rasterize_text(&input, TEXT_RASTER_FONT, 32.0, limits).unwrap();
        let paragraph = rasterize_text_layout(
            &input,
            TEXT_RASTER_FONT,
            32.0,
            TextLayout::default(),
            limits,
        )
        .unwrap();
        let expected = (1401.0 + advance + 1405.0) / 64.0;
        assert_eq!(line.advance[0], expected, "{input:?}");
        assert_eq!(paragraph.logical_size[0], expected, "{input:?}");
        assert_eq!(paragraph.lines.len(), 1, "{input:?}");
        assert_eq!(paragraph.lines[0].advance, expected, "{input:?}");

        for (image, origin) in [
            (&line.image, line.ink_origin[0]),
            (&paragraph.image, paragraph.image_origin[0]),
        ] {
            let mut ink = [false; 2];
            for (index, pixel) in image.rgba.as_chunks::<4>().0.iter().enumerate() {
                let x = (index % image.width as usize) as i32 + origin;
                ink[usize::from(x >= 22)] |= pixel[3] != 0;
            }
            assert_eq!(ink, [true, true], "both letters draw in {input:?}");
        }
    }
}

#[test]
fn ordinal_letters_do_not_hide_mixed_direction() {
    use wlr_content::{Limits, TextLayout, rasterize_text, rasterize_text_layout};

    let line = |input| rasterize_text(input, TEXT_RASTER_FONT, 32.0, Limits::default());
    let paragraph = |input| {
        rasterize_text_layout(
            input,
            TEXT_RASTER_FONT,
            32.0,
            TextLayout::default(),
            Limits::default(),
        )
    };
    for input in ["سªس", "سºس"] {
        assert!(line(input).is_err(), "single line accepted {input:?}");
        assert!(paragraph(input).is_err(), "paragraph accepted {input:?}");
    }
    assert!(line("«سلام»").is_ok());
    assert!(paragraph("«سلام»").is_ok());
}

#[test]
fn traversal_and_symlink_escape_are_rejected_before_reading() {
    let fixture = Fixture::new();
    fixture.write(
        "project.json",
        br#"{"type":"scene","file":"../scene.json"}"#,
    );
    assert!(matches!(
        load_scene(fixture.path(), None),
        Err(ContentError::Invalid { .. })
    ));
    fixture.write("project.json", br#"{"type":"scene","file":"outside.json"}"#);
    std::os::unix::fs::symlink("/etc/passwd", fixture.path().join("outside.json")).unwrap();
    let error = load_scene(fixture.path(), None).unwrap_err();
    assert!(error.to_string().contains("namespace"), "{error}");
}

#[test]
fn malformed_deep_json_and_infinite_vectors_fail_cleanly() {
    let fixture = Fixture::new();
    fixture.write(
        "scene.json",
        format!("{}0{}", "[".repeat(200), "]".repeat(200)).as_bytes(),
    );
    assert!(matches!(
        load_scene(fixture.path(), None),
        Err(ContentError::Invalid { .. })
    ));
    fixture.write("scene.json",br#"{"general":{"orthogonalprojection":{"width":2,"height":2},"clearcolor":"NaN 0 0"},"objects":[]}"#);
    assert!(matches!(
        load_scene(fixture.path(), None),
        Err(ContentError::Invalid { .. })
    ));
}

#[test]
fn fifo_assets_fail_without_waiting_for_a_writer() {
    let fixture = Fixture::new();
    std::fs::remove_file(fixture.path().join("materials/corners.tex")).unwrap();
    rustix::fs::mkfifoat(
        rustix::fs::CWD,
        fixture.path().join("materials/corners.tex"),
        rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
    )
    .unwrap();
    let started = std::time::Instant::now();
    let error = load_scene(fixture.path(), None).unwrap_err();
    assert!(error.to_string().contains("regular file"), "{error}");
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
}

#[test]
fn modified_shader_and_non_tint_scripts_are_rejected() {
    let fixture = Fixture::new();
    let mut scene: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture.path().join("scene.json")).unwrap()).unwrap();
    scene["objects"][0]["effects"] =
        serde_json::json!([{"file":"effects/godrays/effect.json","passes":[]}]);
    std::fs::create_dir_all(fixture.path().join("shaders/effects")).unwrap();
    fixture.write(
        "shaders/effects/godrays_cast.vert",
        b"void main(){gl_Position=vec4(0.0);}",
    );
    fixture.write("scene.json", &serde_json::to_vec(&scene).unwrap());
    let error = load_scene(fixture.path(), None).unwrap_err();
    assert!(matches!(error, ContentError::Unsupported { .. }));
    assert!(error.to_string().contains("modified shader"), "{error}");
    scene["objects"][0]
        .as_object_mut()
        .unwrap()
        .remove("effects");
    scene["objects"][0]["visible"] =
        serde_json::json!({"value":true,"script":"throw 'unsupported'"});
    fixture.write("scene.json", &serde_json::to_vec(&scene).unwrap());
    assert!(matches!(
        load_scene(fixture.path(), None),
        Err(ContentError::Unsupported { .. })
    ));
}

#[test]
fn generic_shader_identity_follows_project_package_shared_precedence_for_both_stages() {
    for (shader_name, canonical) in SHADERS {
        let project = if shader_name.contains("genericparticle") {
            Fixture::particle()
        } else {
            Fixture::new()
        };
        let shared = Fixture::new();
        std::fs::remove_dir_all(project.path().join("shaders")).unwrap();
        // Canonical shared source is a positive control; missing sources never imply native support.
        load_scene(project.path(), Some(shared.path())).unwrap();
        assert!(
            load_scene(project.path(), None).is_err(),
            "{shader_name}: missing source must fail"
        );
        project.write(
            "scene.pkg",
            &package(shader_name, b"modified package shader"),
        );
        let error = load_scene(project.path(), Some(shared.path())).unwrap_err();
        assert!(
            matches!(error, ContentError::Unsupported { .. }),
            "{shader_name}: {error}"
        );
        std::fs::create_dir_all(project.path().join("shaders")).unwrap();
        project.write(shader_name, canonical);
        load_scene(project.path(), Some(shared.path())).unwrap();
        project.write(shader_name, b"modified loose shader");
        let error = load_scene(project.path(), Some(shared.path())).unwrap_err();
        assert!(
            matches!(error, ContentError::Unsupported { .. }),
            "{shader_name}: {error}"
        );
        std::fs::remove_file(project.path().join(shader_name)).unwrap();
        project.write("scene.pkg", &package(shader_name, canonical));
        shared.write(shader_name, b"modified shared shader");
        load_scene(project.path(), Some(shared.path())).unwrap();
        std::fs::remove_file(project.path().join("scene.pkg")).unwrap();
        let error = load_scene(project.path(), Some(shared.path())).unwrap_err();
        assert!(
            matches!(error, ContentError::Unsupported { .. }),
            "{shader_name}: {error}"
        );
    }
}

#[test]
fn color_blended_layer_refuses_overridden_pass_resources() {
    let project = Fixture::new();
    let shared = Fixture::new();
    let set_mode = |mode| {
        project.write(
            "scene.json",
            &serde_json::to_vec(&serde_json::json!({
                "general": {"orthogonalprojection": {"width": 2, "height": 2}},
                "objects": [{"image": "models/corners.json", "colorBlendMode": mode}]
            }))
            .unwrap(),
        );
    };
    let assert_refused = |name: &str| {
        let error = load_scene(project.path(), Some(shared.path())).unwrap_err();
        assert!(
            matches!(
                &error,
                ContentError::Unsupported { asset, feature }
                    if asset == name && feature.contains("colorBlendMode") && feature.contains(name)
            ),
            "{name}: {error}"
        );
    };
    set_mode(11);
    assert_eq!(
        load_scene(project.path(), None).unwrap().images[0].color_blend_mode,
        Some(11)
    );

    let passthrough = "materials/util/effectpassthrough.json";
    let stages = ["shaders/genericimage3.vert", "shaders/genericimage3.frag"];
    std::fs::create_dir_all(shared.path().join("materials/util")).unwrap();
    shared.write(passthrough, br#"{"passes":[{"shader":"genericimage3"}]}"#);
    for stage in stages {
        shared.write(stage, b"// synthetic shared stage");
    }
    load_scene(project.path(), Some(shared.path())).unwrap();

    for name in [passthrough, stages[0], stages[1]] {
        project.write("scene.pkg", &package(name, b"synthetic override"));
        assert_refused(name);
    }
    std::fs::remove_file(project.path().join("scene.pkg")).unwrap();

    let library = "shaders/common_blending.h";
    project.write(library, b"// synthetic project library");
    assert_refused(library);
    std::fs::remove_file(project.path().join(library)).unwrap();
    shared.write(
        library,
        b"// synthetic shared library with a different digest",
    );
    assert_refused(library);

    set_mode(0);
    load_scene(project.path(), Some(shared.path())).unwrap();
}

#[test]
fn layered_fixture_resolves_anchors_properties_and_authored_order() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/scenes/layered-anchors");
    let scene = load_scene(&root, None).expect("first-party layered scene");
    assert_eq!([scene.width, scene.height], [8, 8]);
    assert_eq!(
        scene.images.len(),
        5,
        "property-hidden missing image must be skipped"
    );
    assert_eq!(
        scene.images[1].origin,
        [4., 3., 0.],
        "bottom-left scaled anchor"
    );
    assert_eq!(scene.images[1].color[3], 0.5);
    assert_eq!(
        scene.images[1].source.as_texture().unwrap().rgba,
        [255, 0, 0, 128]
    );
    assert_eq!(
        scene.images[2].source.as_texture().unwrap().rgba,
        [0, 255, 255, 255],
        "authored order, not numeric id"
    );
    assert_eq!(
        scene.images[4].origin,
        [7., 7., 0.],
        "horizontalalign overrides alignment"
    );
}

#[test]
fn image_anchor_validation_and_signed_scale_are_explicit() {
    let f = Fixture::new();
    for (alignment, expected) in [
        ("center", [1., 1., 0.]),
        ("left", [-1., 1., 0.]),
        ("topright", [3., -2., 0.]),
        ("bottom left", [-1., 4., 0.]),
    ] {
        let scene = serde_json::json!({"general":{"orthogonalprojection":{"width":2,"height":2}},"objects":[{"image":"models/corners.json","origin":"1 1 0","size":"2 2","scale":"-2 3 1","alignment":alignment,"angles":"0 0 1.5"}]});
        f.write("scene.json", scene.to_string().as_bytes());
        let loaded = load_scene(f.path(), None).expect("supported anchor");
        assert_eq!(loaded.images[0].origin, expected, "anchor {alignment}");
    }
    for invalid in [serde_json::json!("top-left-unknown"), serde_json::json!(42)] {
        let scene = serde_json::json!({"general":{"orthogonalprojection":{"width":2,"height":2}},"objects":[{"image":"models/corners.json","alignment":invalid}]});
        f.write("scene.json", scene.to_string().as_bytes());
        assert!(
            load_scene(f.path(), None).is_err(),
            "invalid anchor {invalid}"
        );
    }
}

#[test]
fn retained_project_snapshot_prevents_dispatch_properties_and_entry_rereads() {
    let fixture = Fixture::new();
    fixture.write("project.json",br#"{"type":"Scene","file":"scene.json","general":{"properties":{"hue":{"value":"1 0 0"}}}}"#);
    fixture.write("scene.json",br#"{"general":{"orthogonalprojection":{"width":2,"height":2}},"objects":[{"image":"models/corners.json","color":{"user":"hue"}}]}"#);
    let metadata = wlr_content::load_project(fixture.path()).unwrap();
    fixture.write("project.json",br#"{"type":"application","file":"must-not-be-opened.exe","general":{"properties":{"hue":{"value":"0 1 0","script":"untrusted"}}}}"#);
    let scene = wlr_content::load_scene_from_project(fixture.path(), None, &metadata)
        .expect("retained scene metadata");
    assert_eq!(
        scene.images[0].color,
        [1., 0., 0., 1.],
        "original property snapshot remains authoritative"
    );
    assert_eq!(metadata.kind(), wlr_content::ProjectKind::Scene);
    assert_eq!(metadata.file(), "scene.json");
    assert!(
        matches!(
            wlr_content::load_scene(fixture.path(), None),
            Err(ContentError::Unsupported { .. })
        ),
        "a fresh load still refuses application"
    );
}

#[test]
fn authored_sound_objects_resolve_packaged_sources_gain_modes_and_start_policy() {
    let fixture = Fixture::new();
    fixture.write(
        "scene.pkg",
        &package("sounds/author.mp3", b"first-party encoded placeholder"),
    );
    let mut scene: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture.path().join("scene.json")).unwrap()).unwrap();
    let objects = scene["objects"].as_array_mut().unwrap();
    objects.push(serde_json::json!({"sound":["sounds/author.mp3"],"playbackmode":"loop","volume":0.25,"mintime":1.,"maxtime":5.,"startsilent":false}));
    fixture.write("scene.json", &serde_json::to_vec(&scene).unwrap());
    let loaded = load_scene(fixture.path(), None).unwrap();
    assert_eq!(loaded.sounds.len(), 1);
    let sound = &loaded.sounds[0];
    assert_eq!(sound.assets[0].name, "sounds/author.mp3");
    let source = &sound.assets[0].source;
    let mut encoded = [0; b"first-party encoded placeholder".len()];
    source.verify_unchanged().unwrap();
    assert_eq!(source.len(), encoded.len() as u64);
    let mut offset = 0;
    while offset < encoded.len() {
        let read = source
            .read_at(offset as u64, &mut encoded[offset..])
            .unwrap();
        assert!(read > 0);
        offset += read;
    }
    assert_eq!(&encoded, b"first-party encoded placeholder");
    assert_eq!(source.read_at(source.len(), &mut [0]).unwrap(), 0);
    source.verify_unchanged().unwrap();
    assert_eq!(sound.volume, 0.25);
    assert_eq!(sound.playback_mode, wlr_content::SoundPlaybackMode::Loop);
    assert!(!sound.start_silent);
    assert_eq!((sound.min_time, sound.max_time), (1., 5.));
    scene["objects"][1]["playbackmode"] = "single".into();
    scene["objects"][1]["startsilent"] = true.into();
    fixture.write("scene.json", &serde_json::to_vec(&scene).unwrap());
    let loaded = load_scene(fixture.path(), None).unwrap();
    assert!(loaded.sounds[0].start_silent);
    assert_eq!(
        loaded.sounds[0].playback_mode,
        wlr_content::SoundPlaybackMode::Single
    );
    for bad in [
        serde_json::json!({"sound":["../bad"]}),
        serde_json::json!({"sound":[],"playbackmode":"shuffle"}),
        serde_json::json!({"sound":[],"volume":-1}),
        serde_json::json!({"sound":[],"volume":{"script":"export function update(){while(true){}}","value":1}}),
        serde_json::json!({"sound":vec!["sounds/author.mp3";9]}),
    ] {
        scene["objects"][1] = bad;
        fixture.write("scene.json", &serde_json::to_vec(&scene).unwrap());
        assert!(load_scene(fixture.path(), None).is_err());
    }
}

#[test]
fn scene_with_missing_sound_asset_still_loads() {
    let fixture = Fixture::new();
    fixture.write("scene.json", br#"{"general":{"orthogonalprojection":{"width":2,"height":2}},"objects":[{"image":"models/corners.json"},{"sound":["sounds/absent.mp3"]}]}"#);
    let (scene, warnings) = wlr_content::collect_warnings(|| load_scene(fixture.path(), None));
    let scene = scene.expect("missing sound must not fail the scene");
    assert_eq!(scene.images.len(), 1);
    assert!(scene.sounds.is_empty());
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0].asset, "sounds/absent.mp3");
}

#[test]
fn undefined_user_property_falls_back_to_scene_value_with_warning() {
    let fixture = Fixture::new();
    fixture.write(
        "project.json",
        br#"{"type":"scene","file":"scene.json","general":{"properties":{"shown":{"type":"bool","value":true}}}}"#,
    );
    fixture.write("scene.json", br#"{"general":{"orthogonalprojection":{"width":2,"height":2}},"objects":[{"image":"models/corners.json","alpha":{"user":"newproperty4","value":0.5},"visible":{"user":"shown","value":false}},{"image":"models/corners.json","visible":{"user":"newproperty5","value":false}},{"image":"models/corners.json","visible":null}]}"#);
    let (scene, warnings) = wlr_content::collect_warnings(|| load_scene(fixture.path(), None));
    let scene = scene.expect("undefined user property is not fatal");
    assert_eq!(
        scene.images.len(),
        2,
        "authored false hides the second image; null visible keeps the default"
    );
    assert_eq!(
        scene.images[0].color[3], 0.5,
        "authored scene value is used"
    );
    let messages: Vec<_> = warnings.iter().map(|w| w.message.as_str()).collect();
    assert!(
        messages.iter().any(|m| m.contains("newproperty4")),
        "{messages:?}"
    );
    assert!(
        messages.iter().any(|m| m.contains("newproperty5")),
        "{messages:?}"
    );
}

#[test]
fn malformed_particle_flags_are_not_treated_as_missing_orthographic_flags() {
    let fixture = Fixture::particle();
    let path = fixture.path().join("particles/test.json");
    let mut data: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for value in [
        serde_json::json!("0"),
        serde_json::json!(false),
        serde_json::json!([]),
        serde_json::json!({}),
        serde_json::json!(-1),
        serde_json::json!(-1.0),
        serde_json::json!(0.5),
        serde_json::json!(4.5),
        serde_json::json!(4_294_967_296u64),
        serde_json::json!(4_294_967_296.0),
        serde_json::json!(9_007_199_254_740_993u64),
        serde_json::json!(u64::MAX),
    ] {
        data["flags"] = value;
        fixture.write("particles/test.json", &serde_json::to_vec(&data).unwrap());
        assert!(matches!(
            load_scene(fixture.path(), None),
            Err(ContentError::Invalid { .. })
        ));
    }
}

#[test]
fn null_and_missing_particle_flags_default_to_orthographic_and_exact_numbers_agree() {
    let fixture = Fixture::particle();
    let mut data: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture.path().join("particles/test.json")).unwrap())
            .unwrap();
    data.as_object_mut().unwrap().remove("flags");
    fixture.write("particles/test.json", &serde_json::to_vec(&data).unwrap());
    let missing = load_scene(fixture.path(), None).unwrap();
    assert_eq!(missing.particles.len(), 1);
    assert!(!missing.particles[0].perspective);
    for (value, perspective) in [
        (serde_json::json!(null), false),
        (serde_json::json!(0), false),
        (serde_json::json!(0.0), false),
        (serde_json::json!(-0.0), false),
        (serde_json::json!(4), true),
        (serde_json::json!(4.0), true),
        (serde_json::from_str("4e0").unwrap(), true),
    ] {
        data["flags"] = value;
        fixture.write("particles/test.json", &serde_json::to_vec(&data).unwrap());
        let loaded = load_scene(fixture.path(), None).unwrap();
        assert_eq!(loaded.particles.len(), 1);
        assert_eq!(loaded.particles[0].perspective, perspective);
        assert_eq!(loaded.particles[0].max_count, 1);
    }
    // Null defaults the flags alone: a following unsupported capability must not disappear.
    data["flags"] = serde_json::Value::Null;
    data["children"] = serde_json::json!([{"name":"particles/test.json","type":"eventcustom"}]);
    fixture.write("particles/test.json", &serde_json::to_vec(&data).unwrap());
    assert!(
        matches!(load_scene(fixture.path(), None), Err(ContentError::Unsupported { feature, .. }) if feature == "particle child type eventcustom")
    );
    // A malformed child is a format error, independently of the null flag default.
    data["children"] = serde_json::json!([{}]);
    fixture.write("particles/test.json", &serde_json::to_vec(&data).unwrap());
    assert!(
        matches!(load_scene(fixture.path(), None), Err(ContentError::Invalid { reason, .. }) if reason == "missing particle child reference")
    );
}

#[test]
fn exact_particle_flags_retain_unknown_bits_as_capability_errors() {
    let fixture = Fixture::particle();
    let mut data: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture.path().join("particles/test.json")).unwrap())
            .unwrap();
    for value in [
        serde_json::json!(8),
        serde_json::json!(15.0),
        serde_json::json!(u32::MAX),
        serde_json::json!(f64::from(u32::MAX)),
    ] {
        data["flags"] = value;
        fixture.write("particles/test.json", &serde_json::to_vec(&data).unwrap());
        assert!(
            matches!(load_scene(fixture.path(), None), Err(ContentError::Unsupported { feature, .. }) if feature == "particle flags other than worldspace/no frame blending/perspective")
        );
    }
}

#[test]
fn base_material_admission_rejects_state_and_graph_before_shader_or_texture_io() {
    use serde_json::json;
    for shader in ["genericimage2", "missing-authored"] {
        for (field, value, malformed) in [
            ("depthtest", json!("enabled"), false),
            ("depthwrite", json!("enabled"), false),
            ("cullmode", json!("back"), false),
            ("blending", json!("unknown"), false),
            ("depthtest", json!(true), true),
            ("depthwrite", json!(null), true),
            ("cullmode", json!(7), true),
            ("blending", json!(17), true),
            ("target", json!("output"), false),
            ("source", json!("input"), false),
            ("command", json!("copy"), false),
            ("bind", json!([]), false),
            ("fbos", json!([{"name":"output"}]), false),
            ("fbos", json!({}), true),
        ] {
            let f = Fixture::new();
            let mut material = json!({"passes":[{"shader":shader,"textures":["missing"]}]});
            if field == "fbos" {
                material[field] = value;
            } else {
                material["passes"][0][field] = value;
            }
            f.write(
                "materials/corners.json",
                &serde_json::to_vec(&material).unwrap(),
            );
            // Neither shader identity verification nor texture I/O may hide admission errors.
            std::fs::remove_file(f.path().join("shaders/genericimage2.vert")).unwrap();
            let error = load_scene(f.path(), None).unwrap_err();
            let detail = match error {
                ContentError::Invalid { asset, reason } if malformed => {
                    assert_eq!(asset, "materials/corners.json");
                    reason
                }
                ContentError::Unsupported { asset, feature } if !malformed => {
                    assert_eq!(asset, "materials/corners.json");
                    feature
                }
                other => panic!("{shader} {field}: {other:?}"),
            };
            assert!(detail.contains(field), "{detail}");
        }
    }
}

#[test]
fn base_material_admission_preserves_defaults_and_blends() {
    use serde_json::json;
    for (blend, expected) in [
        (None, wlr_content::BlendMode::Opaque),
        (Some("normal"), wlr_content::BlendMode::Opaque),
        (Some("translucent"), wlr_content::BlendMode::Translucent),
        (Some("additive"), wlr_content::BlendMode::Additive),
    ] {
        let f = Fixture::new();
        let mut material = json!({"fbos":[],"passes":[{"shader":"genericimage2","textures":["corners"],"depthtest":"disabled","depthwrite":"disabled","cullmode":"nocull"}]});
        if let Some(blend) = blend {
            material["passes"][0]["blending"] = json!(blend);
        } else {
            for key in ["depthtest", "depthwrite", "cullmode"] {
                material["passes"][0].as_object_mut().unwrap().remove(key);
            }
        }
        f.write(
            "materials/corners.json",
            &serde_json::to_vec(&material).unwrap(),
        );
        let scene = load_scene(f.path(), None).unwrap();
        assert_eq!(scene.images[0].blend_mode, expected);
    }
}

#[test]
fn property_animation_image_alpha_loads_and_script_takes_precedence() {
    use serde_json::json;
    use wlr_content::{
        ImageProperty, SceneCpuBudget, SceneDraw, SceneScriptPlan, collect_warnings,
    };

    let fixture = Fixture::new();
    let mut data = json!({
        "general": {"orthogonalprojection": {"width": 2, "height": 2}},
        "objects": [{
            "name": "Animated corners", "image": "models/corners.json",
            "alpha": {
                "value": 0.0,
                "animation": {
                    "c0": [{"frame": 0, "value": 0}, {"frame": 1, "value": 1}],
                    "options": {"fps": 1, "length": 1, "mode": "single"}
                }
            }
        }]
    });
    fixture.write("scene.json", &serde_json::to_vec(&data).unwrap());
    let (mut scene, warnings) = collect_warnings(|| load_scene(fixture.path(), None).unwrap());
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(scene.images[0].color[3], 0.0);
    assert_eq!(scene.property_animation_count(), 1);
    assert_eq!(
        scene.draw_order.as_deref(),
        Some(&[SceneDraw::Image(0)][..])
    );
    let [binding] = scene.property_animations.as_slice() else {
        panic!("expected one image animation binding");
    };
    assert_eq!(binding.image, 0);
    assert_eq!(
        binding.animations.properties[0].property(),
        ImageProperty::Alpha
    );
    scene.draw_order = None;
    assert_eq!(scene.property_animation_count(), 1);

    data["objects"][0]["alpha"]["script"] = json!("export function update(value){return value;}");
    fixture.write("scene.json", &serde_json::to_vec(&data).unwrap());
    let resolved = wlr_content::resolve_project(fixture.path(), &Default::default()).unwrap();
    let plan = SceneScriptPlan::read(&resolved, None).unwrap().unwrap();
    let (scene, warnings) = collect_warnings(|| {
        let outcome = plan.authored_outcome();
        plan.load_with_options(&resolved, None, &outcome, SceneCpuBudget::default(), None)
            .unwrap()
    });
    assert!(scene.property_animations.is_empty());
    assert_eq!(scene.images[0].color[3], 0.0);
    let [warning] = warnings.as_slice() else {
        panic!("{warnings:?}")
    };
    assert_eq!(warning.asset, "Animated corners");
    assert!(
        warning
            .message
            .contains("alpha: script owns property; keyframe animation ignored")
    );

    let (scene, warnings) = collect_warnings(|| load_scene(fixture.path(), None).unwrap());
    assert!(scene.property_animations.is_empty());
    assert_eq!(warnings.len(), 1);
}

#[test]
fn property_animations_follow_image_indices_after_script_init() {
    use serde_json::json;
    use wlr_content::{SceneCpuBudget, SceneScriptPlan};
    use wlr_script_protocol::{CreatedLayer, LayerOutcome};

    let fixture = Fixture::new();
    let alpha = |base| {
        json!({
            "value": base,
            "animation": {
                "c0": [{"frame": 0, "value": 0}, {"frame": 1, "value": 1}],
                "options": {"fps": 1, "length": 1, "mode": "single"}
            }
        })
    };
    let data = json!({
        "general": {"orthogonalprojection": {"width": 2, "height": 2}},
        "objects": [
            {"id": 1, "name": "First", "image": "models/corners.json", "alpha": alpha(0.25)},
            {"id": 2, "image": "models/corners.json", "visible": {
                "value": false, "script": "export function update(value){return value;}"
            }},
            {"id": 3, "name": "Last", "image": "models/corners.json", "alpha": alpha(0.75)}
        ]
    });
    fixture.write("scene.json", &serde_json::to_vec(&data).unwrap());
    let resolved = wlr_content::resolve_project(fixture.path(), &Default::default()).unwrap();
    let plan = SceneScriptPlan::read(&resolved, None).unwrap().unwrap();
    let mut outcome = plan.authored_outcome();
    let created = |destroyed| LayerOutcome {
        created: Some(CreatedLayer {
            asset: "models/corners.json".into(),
            workshop: None,
            template: None,
        }),
        destroyed,
        changes: Default::default(),
    };
    outcome.layers.extend([created(false), created(true)]);
    outcome.order = vec![3, 2, 1, 0];

    let scene = plan
        .load_with_options(&resolved, None, &outcome, SceneCpuBudget::default(), None)
        .unwrap();
    // The scene has a script, so the layer hidden at load is prepared too, in a
    // second pass after the visible images; their indices stay as before.
    assert_eq!(scene.images.len(), 4);
    assert!(!scene.images[3].initially_visible);
    let [last, first] = scene.property_animations.as_slice() else {
        panic!("expected two image animation bindings");
    };
    assert_eq!((last.image, last.animations.asset.as_str()), (1, "Last"));
    assert_eq!((first.image, first.animations.asset.as_str()), (2, "First"));
    assert_eq!(scene.images[last.image].color[3], 0.75);
    assert_eq!(scene.images[first.image].color[3], 0.25);
}

#[test]
fn property_animation_unsupported_scene_paths_warn_once_and_use_value() {
    let fixture = Fixture::new();
    fixture.write(
        "scene.json",
        br#"{
            "general": {"orthogonalprojection": {"width": 2, "height": 2}},
            "objects": [
                {"id": 1, "name": "Parent", "image": "models/corners.json",
                 "origin": {"value": "1 1 0", "animation": {}},
                 "visible": {"value": true, "animation": {}},
                 "effects": [{"file": "unused.json", "visible": false,
                     "passes": [{"constantshadervalues": {"strength": {"value": 1, "animation": {}}}}]}]},
                {"id": 2, "parent": 1, "image": "models/corners.json"}
            ]
        }"#,
    );
    let (scene, warnings) =
        wlr_content::collect_warnings(|| load_scene(fixture.path(), None).unwrap());
    assert_eq!(scene.images.len(), 2);
    assert_eq!(scene.images[0].origin, [1.0, 1.0, 0.0]);
    assert!(scene.property_animations.is_empty());
    assert_eq!(warnings.len(), 3, "{warnings:?}");
    for expected in [
        "keyframe animation not supported for origin",
        "keyframe animation not supported for visible",
        "effects[0].passes[0].constantshadervalues.strength: effect is disabled",
    ] {
        assert_eq!(
            warnings
                .iter()
                .filter(|warning| warning.asset == "Parent" && warning.message.starts_with(expected))
                .count(),
            1,
            "{expected}: {warnings:?}"
        );
    }
}
