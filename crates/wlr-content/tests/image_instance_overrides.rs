#[path = "support/shader_host.rs"]
mod shader_host;

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use wlr_content::{
    AuthoredPass, ContentError, ImageSource, MediaThumbnailKind, PassTexture, Scene,
    SceneLoadOptions, SceneScriptPlan, ScriptOwner, shader::with_scene_shader_prefetch_threads,
};
use wlr_script_protocol::ScriptValue;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-image-instance-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let fixture = Self(root);
        for directory in ["models", "materials/util", "shaders"] {
            std::fs::create_dir_all(fixture.0.join(directory)).unwrap();
        }
        fixture.write("project.json", br#"{"type":"scene","file":"scene.json"}"#);
        fixture.write("models/solid.json", br#"{"instanced":true,"material":"materials/util/solidlayer_instance.json","solidlayer":true}"#);
        fixture.write("materials/util/solidlayer_instance.json", br#"{"passes":[{
            "shader":"genericimage2","blending":"translucent","combos":{"version":2},
            "cullmode":"nocull","depthtest":"disabled","depthwrite":"disabled","textures":["util/white"]
        }]}"#);
        fixture.write(
            "shaders/genericimage2.vert",
            include_bytes!("../src/shader/reference/genericimage2.vert"),
        );
        fixture.write(
            "shaders/genericimage2.frag",
            include_bytes!("../src/shader/reference/genericimage2.frag"),
        );
        fixture.write_tex("materials/util/white.tex", [255, 255, 255, 255]);
        fixture.write_tex("materials/util/black.tex", [0, 0, 0, 255]);
        fixture
    }

    fn write(&self, path: &str, bytes: &[u8]) {
        std::fs::write(self.0.join(path), bytes).unwrap();
    }

    fn write_tex(&self, path: &str, pixel: [u8; 4]) {
        let mut tex = b"TEXV0005\0TEXI0001\0".to_vec();
        for value in [0u32, 2, 1, 1, 1, 1, 0] {
            tex.extend_from_slice(&value.to_le_bytes());
        }
        tex.extend_from_slice(b"TEXB0001\0");
        for value in [1u32, 1, 1, 1, 4] {
            tex.extend_from_slice(&value.to_le_bytes());
        }
        tex.extend_from_slice(&pixel);
        self.write(path, &tex);
    }

    fn scene(&self, instance: Option<Value>) {
        let mut object = json!({
            "id": 102, "name": "Cover", "image": "models/solid.json",
            "size": "100.00000 100.00000", "color": "0.99608 0.09804 1.00000"
        });
        if let Some(instance) = instance {
            object["instance"] = instance;
        }
        self.scene_objects(&[object]);
    }

    fn scene_objects(&self, objects: &[Value]) {
        self.write(
            "scene.json",
            &serde_json::to_vec(&json!({
                "general": {"orthogonalprojection": {"width": 100, "height": 100}},
                "objects": objects
            }))
            .unwrap(),
        );
    }

    fn gain_material(&self, shader: &str) {
        self.write(
            "materials/util/solidlayer_instance.json",
            &serde_json::to_vec(&json!({"passes": [{
                "shader": shader, "textures": ["util/white"], "constantshadervalues": {"gain": 0.25}
            }]}))
            .unwrap(),
        );
        self.write(
            &format!("shaders/{shader}.vert"),
            include_bytes!("../src/shader/reference/genericimage2.vert"),
        );
        self.write(
            &format!("shaders/{shader}.frag"),
            br#"
uniform sampler2D g_Texture0;
uniform float u_Gain; // {"material":"gain","default":0.125}
varying vec2 v_TexCoord;
void main() {
    gl_FragColor = texSample2D(g_Texture0, v_TexCoord) * u_Gain;
}
"#,
        );
    }

    fn load(&self) -> Result<Scene, ContentError> {
        let metadata = wlr_content::load_project(&self.0).unwrap();
        let options = SceneLoadOptions {
            shader_host: &shader_host::InProcess,
            deadline: Instant::now() + Duration::from_secs(30),
            cancel: &|| false,
        };
        wlr_content::load_scene_with_options(&self.0, None, &metadata, &options)
    }

    fn load_with_cover_import(&self, pixel: [u8; 4]) -> Scene {
        use image::ImageEncoder;

        self.write(
            "project.json",
            br#"{"type":"scene","file":"scene.json","general":{"properties":{
                "cover":{"type":"scenetexture","value":""},
                "picture":{"type":"scenetexture","value":""}
            }}}"#,
        );
        let preset = self.0.join("preset");
        std::fs::create_dir_all(preset.join("files")).unwrap();
        self.write(
            "preset/project.json",
            br#"{"dependency":"base","preset":{"cover":"files/cover.png"}}"#,
        );
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(&pixel, 1, 1, image::ExtendedColorType::Rgba8)
            .unwrap();
        self.write("preset/files/cover.png", &png);
        let resolved =
            wlr_content::resolve_project_with_preset(&self.0, &preset, &Default::default())
                .unwrap();
        let options = SceneLoadOptions {
            shader_host: &shader_host::InProcess,
            deadline: Instant::now() + Duration::from_secs(30),
            cancel: &|| false,
        };
        wlr_content::load_scene_from_resolved_with_options(&resolved, None, &options).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn pixels_style_instance_media_thumbnail_marks_the_cover_slot() {
    let fixture = Fixture::new();
    for (name, kind) in [
        ("$mediaThumbnail", MediaThumbnailKind::Current),
        ("$mediaPreviousThumbnail", MediaThumbnailKind::Previous),
    ] {
        let textures = if kind == MediaThumbnailKind::Current {
            json!(["util/white"])
        } else {
            json!([null])
        };
        fixture.scene(Some(json!({
            "id": 102, "combos": {"version": 2}, "textures": textures,
            "usertextures": [{"name": name, "type": "system"}]
        })));
        let (scene, warnings) = wlr_content::collect_warnings(|| fixture.load().unwrap());
        assert!(scene.uses_media_thumbnail(kind));
        let ImageSource::AuthoredBase(pass) = &scene.images[0].source else {
            panic!("media cover requires an authored base");
        };
        assert_eq!(pass.media_thumbnails.get(&0), Some(&kind));
        assert_eq!(
            pass.pipeline
                .samplers
                .iter()
                .find(|sampler| sampler.slot == 0)
                .and_then(|sampler| sampler.asset.as_deref()),
            Some("util/white")
        );
        let fallback = pass
            .textures
            .get(&0)
            .and_then(PassTexture::asset_texture)
            .unwrap();
        assert_eq!(fallback.mips[0].bytes.as_slice(), [255, 255, 255, 255]);
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    }
}

#[test]
fn unsupported_instance_media_binding_warns_about_the_inherited_fallback() {
    let fixture = Fixture::new();
    fixture.scene(Some(json!({
        "usertextures": [{"name": "$mediaInstanceTestUnsupported", "type": "system"}]
    })));
    let (scene, warnings) = wlr_content::collect_warnings(|| fixture.load().unwrap());
    assert!(!scene.uses_media_thumbnail(MediaThumbnailKind::Current));
    let texture = scene.images[0].source.as_texture().unwrap();
    assert_eq!(texture.rgba.as_slice(), [255, 255, 255, 255]);
    assert!(warnings.iter().any(|warning| {
        warning.asset == "$mediaInstanceTestUnsupported"
            && warning.message.contains("util/white in slot 0")
    }));
}

#[test]
fn instance_combos_override_material_for_shader_and_audio_scan() {
    let fixture = Fixture::new();
    fixture.write(
        "materials/util/solidlayer_instance.json",
        br#"{"passes":[{
        "shader":"cover","textures":["util/white"],"combos":{"AUDIOPROCESSING":1}
    }]}"#,
    );
    fixture.write(
        "shaders/cover.vert",
        include_bytes!("../src/shader/reference/genericimage2.vert"),
    );
    fixture.write(
        "shaders/cover.frag",
        br#"
// [COMBO] {"combo":"AUDIOPROCESSING","default":0}
uniform sampler2D g_Texture0;
varying vec2 v_TexCoord;
#if AUDIOPROCESSING
uniform float g_AudioSpectrum16Left[16];
#endif
void main() {
    gl_FragColor = texSample2D(g_Texture0, v_TexCoord);
#if AUDIOPROCESSING
    gl_FragColor.rgb *= g_AudioSpectrum16Left[0];
#endif
}
"#,
    );
    for (instance, reactive) in [
        (None, true),
        (Some(json!({"combos": {"audioprocessing": 0}})), false),
    ] {
        fixture.scene(instance);
        let resolved = wlr_content::resolve_project(&fixture.0, &Default::default()).unwrap();
        assert_eq!(
            wlr_content::audio_reactivity(&resolved, None)
                .unwrap()
                .is_reactive(),
            reactive
        );
        assert_eq!(fixture.load().unwrap().reads_audio_spectrum(), reactive);
    }
}

#[test]
fn instance_textures_override_the_material_slot() {
    let fixture = Fixture::new();
    for (instance, expected) in [
        (Some(json!({"textures": ["util/black"]})), [0, 0, 0, 255]),
        (Some(json!({"textures": [null]})), [255, 255, 255, 255]),
        (Some(Value::Null), [255, 255, 255, 255]),
        (None, [255, 255, 255, 255]),
    ] {
        fixture.scene(instance);
        let scene = fixture.load().unwrap();
        let texture = scene.images[0].source.as_texture().unwrap();
        assert_eq!(texture.rgba.as_slice(), expected);
    }
}

#[test]
fn invalid_image_instance_types_are_refused() {
    let fixture = Fixture::new();
    for (instance, field) in [
        (json!({"textures": 5}), "instance.textures"),
        (json!({"usertextures": 5}), "instance.usertextures"),
        (json!({"combos": []}), "instance.combos"),
        (
            json!({"constantshadervalues": 5}),
            "instance.constantshadervalues",
        ),
        (json!(5), "instance"),
    ] {
        fixture.scene(Some(instance));
        assert!(
            matches!(fixture.load(), Err(ContentError::Invalid { asset, reason })
            if asset.contains("Cover") && reason.contains(field))
        );
    }
}

fn authored_base(scene: &Scene) -> &AuthoredPass {
    let ImageSource::AuthoredBase(pass) = &scene.images[0].source else {
        panic!("expected an authored base pass");
    };
    pass
}

fn uniform_gain(pass: &AuthoredPass) -> f32 {
    let (binding, offset) = pass
        .pipeline
        .uniform_blocks
        .iter()
        .find_map(|block| {
            block
                .fields
                .iter()
                .find(|field| field.name == "u_Gain")
                .map(|field| (block.binding, field.offset as usize))
        })
        .expect("gain uniform");
    let uniform = pass
        .uniforms
        .iter()
        .find(|uniform| uniform.binding == binding)
        .unwrap();
    f32::from_le_bytes(uniform.bytes[offset..offset + 4].try_into().unwrap())
}

#[test]
fn instance_constants_override_the_material_constant() {
    let fixture = Fixture::new();
    fixture.gain_material("cover");
    fixture.scene(None);
    assert_eq!(uniform_gain(authored_base(&fixture.load().unwrap())), 0.25);

    for shader in ["cover", "genericimage2"] {
        fixture.gain_material(shader);
        fixture.scene(Some(json!({"constantshadervalues": {"gain": 0.75}})));
        assert_eq!(
            uniform_gain(authored_base(&fixture.load().unwrap())),
            0.75,
            "{shader}"
        );
    }
}

#[test]
fn nested_shader_constant_matches_with_and_without_prefetch() {
    let fixture = Fixture::new();
    fixture.gain_material("cover");
    fixture.write(
        "project.json",
        br#"{"type":"scene","file":"scene.json","general":{"properties":{
        "speed":{"type":"slider","value":3,"min":0,"max":10}
    }}}"#,
    );
    let nested = json!({"user": "missing", "value": {"user": "speed", "value": 1}});
    for (material, instance) in [
        (&nested, None),
        (
            &json!(0.25),
            Some(json!({"constantshadervalues": {"gain": nested}})),
        ),
    ] {
        fixture.write("materials/util/solidlayer_instance.json", &serde_json::to_vec(&json!({"passes": [{
            "shader": "cover", "textures": ["util/white"], "constantshadervalues": {"gain": material},
        }]})).unwrap());
        fixture.scene(instance);
        for threads in [0, 2] {
            let scene = with_scene_shader_prefetch_threads(threads, || fixture.load()).unwrap();
            assert_eq!(
                uniform_gain(authored_base(&scene)),
                3.0,
                "prefetch threads: {threads}"
            );
        }
    }
}

#[test]
fn nested_constant_script_is_refused_not_frozen() {
    let fixture = Fixture::new();
    fixture.gain_material("cover");
    fixture.write(
        "project.json",
        br#"{"type":"scene","file":"scene.json","general":{"properties":{
        "speed":{"type":"slider","value":3,"min":0,"max":10}
    }}}"#,
    );
    let script = "export function update(v){return v+1;}";
    for nested in [
        json!({"user": "also_missing", "script": script, "value": 1}),
        json!({"script": script, "value": 1}),
    ] {
        fixture.scene(Some(json!({"constantshadervalues": {"gain": {
            "user": "missing", "value": nested
        }}})));
        let error = fixture.load().unwrap_err();
        assert!(
            matches!(&error, ContentError::Unsupported { feature, .. }
                if feature == "frontend: constant_nested_script: gain"),
            "{nested}: {error}"
        );

        fixture.scene(Some(json!({"constantshadervalues": {"gain": {
            "user": "speed", "value": nested
        }}})));
        assert_eq!(uniform_gain(authored_base(&fixture.load().unwrap())), 3.0);
    }

    // A nested wrapper exempt from the script check is still not a plain value.
    fixture.scene(Some(json!({"constantshadervalues": {"gain": {
        "user": "missing", "value": {"script": "", "animation": {}, "value": 1}
    }}})));
    assert!(fixture.load().is_err());
}

#[test]
fn image_instance_constant_animation_reaches_the_base_uniform() {
    let fixture = Fixture::new();
    fixture.gain_material("cover");
    fixture.scene(Some(json!({"constantshadervalues": {"gain": {
        "value": 0.75, "script": "", "animation": {
            "c0": [{"frame": 0, "value": 0.5}, {"frame": 30, "value": 1}],
            "options": {"fps": 30, "length": 30, "mode": "single", "wraploop": null}
        }
    }}})));
    let resolved = wlr_content::resolve_project(&fixture.0, &Default::default()).unwrap();
    assert!(SceneScriptPlan::read(&resolved, None).unwrap().is_none());
    let (scene, warnings) = wlr_content::collect_warnings(|| fixture.load().unwrap());
    let uniform = authored_base(&scene)
        .uniforms
        .iter()
        .flat_map(|block| &block.animated)
        .find(|field| field.key == "gain")
        .expect("gain animation reaches the base uniform");
    assert_eq!(uniform.animation.sample(0.0)[0], 0.5);
    assert_eq!(uniform.animation.sample(2.0)[0], 1.0);
    assert!(warnings.is_empty(), "{warnings:?}");
}

#[test]
fn image_instance_constant_script_drives_its_own_base_uniform() {
    let fixture = Fixture::new();
    fixture.gain_material("cover");
    fixture.scene(Some(json!({"constantshadervalues": {"gain": {
        "value": 0.5, "script": "export function update(value) { return value; }"
    }}})));
    let resolved = wlr_content::resolve_project(&fixture.0, &Default::default()).unwrap();
    let plan = SceneScriptPlan::read(&resolved, None).unwrap().unwrap();
    let mut outcome = plan.authored_outcome();
    outcome.programs[0].value = Some(ScriptValue::Number(0.75));
    let options = SceneLoadOptions {
        shader_host: &shader_host::InProcess,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
    };
    let live = plan
        .load_live(
            &resolved,
            None,
            &outcome,
            Default::default(),
            Some(&options),
        )
        .unwrap();
    assert_eq!(uniform_gain(authored_base(&live.scene)), 0.75);
    let [binding] = live.constants.as_slice() else {
        panic!("expected one base constant binding");
    };
    assert_eq!(binding.program, 0);
    assert_eq!(binding.image, 0);
    assert_eq!(binding.owner, ScriptOwner::Base);
    assert_eq!(binding.key, "gain");
}

#[test]
fn unknown_instance_key_warns_once_and_loads() {
    let fixture = Fixture::new();
    fixture.scene(Some(json!({
        "futureAnimation": {"value": 1, "animation": {}},
        "futureScript": {"script": 5, "note": "registerAudioBuffers"}
    })));
    let ((scene, plan), warnings) = wlr_content::collect_warnings(|| {
        let resolved = wlr_content::resolve_project(&fixture.0, &Default::default()).unwrap();
        assert!(
            !wlr_content::audio_reactivity(&resolved, None)
                .unwrap()
                .is_reactive()
        );
        (
            with_scene_shader_prefetch_threads(1, || fixture.load().unwrap()),
            SceneScriptPlan::read(&resolved, None).unwrap(),
        )
    });
    assert_eq!(scene.images.len(), 1);
    assert!(plan.is_none());
    let [warning] = warnings.as_slice() else {
        panic!("expected one instance warning, got {warnings:?}");
    };
    assert!(warning.asset.contains("Cover"));
    assert!(warning.message.contains("futureAnimation"));
    assert!(warning.message.contains("futureScript"));
}

#[test]
fn hidden_or_zero_size_holder_ignores_a_bad_instance() {
    let fixture = Fixture::new();
    fixture.scene_objects(&[
        json!({"id": 1, "image": "models/solid.json", "size": "100 100", "visible": false,
            "instance": {"textures": 5, "futureKey": {"value": 1, "animation": {}, "script": 5}}}),
        json!({"id": 2, "image": "models/solid.json", "size": "0 0",
            "instance": {"textures": 5, "futureKey": true}}),
        json!({"parent": 2, "visible": false}),
        json!({"parent": 1, "image": "models/solid.json", "size": "100 100", "visible": true}),
        json!({"image": "models/solid.json", "size": "100 100"}),
    ]);
    let resolved = wlr_content::resolve_project(&fixture.0, &Default::default()).unwrap();
    let (scene, warnings) = wlr_content::collect_warnings(|| {
        assert!(
            !wlr_content::audio_reactivity(&resolved, None)
                .unwrap()
                .is_reactive()
        );
        assert!(SceneScriptPlan::read(&resolved, None).unwrap().is_none());
        with_scene_shader_prefetch_threads(1, || fixture.load().unwrap())
    });
    assert_eq!(scene.images.len(), 1);
    assert!(warnings.is_empty(), "{warnings:?}");
}

#[test]
fn empty_instance_texture_property_clears_media_binding() {
    let fixture = Fixture::new();
    fixture.write(
        "project.json",
        br#"{"type":"scene","file":"scene.json","general":{"properties":{
            "picture":{"type":"scenetexture","value":""}
        }}}"#,
    );
    fixture.write(
        "materials/util/solidlayer_instance.json",
        br#"{"passes":[{"shader":"genericimage2","textures":["util/white"],
            "usertextures":[{"name":"$mediaThumbnail","type":"system"}]}]}"#,
    );
    fixture.scene(Some(json!({"usertextures": [null]})));
    let inherited = fixture.load().unwrap();
    assert!(inherited.uses_media_thumbnail(MediaThumbnailKind::Current));
    assert_eq!(
        authored_base(&inherited).media_thumbnails.get(&0),
        Some(&MediaThumbnailKind::Current)
    );

    fixture.scene(Some(json!({"usertextures": ["picture"]})));
    let cleared = fixture.load().unwrap();
    assert!(!cleared.uses_media_thumbnail(MediaThumbnailKind::Current));
    let fallback = cleared.images[0].source.as_texture().unwrap();
    assert_eq!(fallback.rgba.as_slice(), [255, 255, 255, 255]);
}

#[test]
fn empty_instance_property_clears_material_property_texture() {
    let fixture = Fixture::new();
    fixture.write(
        "materials/util/solidlayer_instance.json",
        br#"{"passes":[{"shader":"genericimage2","textures":["util/white"],
            "usertextures":["cover"]}]}"#,
    );
    fixture.scene_objects(&[
        json!({"image": "models/solid.json", "size": [100, 100], "instance": {"usertextures": [null]}}),
        json!({"image": "models/solid.json", "size": [100, 100], "instance": {"usertextures": ["picture"]}}),
    ]);

    let pixel = [41, 53, 67, 255];
    let scene = fixture.load_with_cover_import(pixel);
    let [inherited, cleared] = scene.images.as_slice() else {
        panic!("expected the inherited and cleared layers");
    };
    let ImageSource::Raw(import) = &inherited.source else {
        panic!("null override must keep the material import");
    };
    assert_eq!(import.frame_at(Duration::ZERO).rgba.as_slice(), pixel);
    let fallback = cleared
        .source
        .as_texture()
        .expect("expected the authored TEX");
    assert_eq!(fallback.rgba.as_slice(), [255, 255, 255, 255]);
}

#[test]
fn empty_effect_pass_property_clears_material_property_texture() {
    let fixture = Fixture::new();
    fixture.write(
        "effect.json",
        br#"{"passes":[{"material":"materials/effect.json"}]}"#,
    );
    fixture.write(
        "materials/effect.json",
        br#"{"passes":[{"shader":"cover_effect","textures":[null,"util/white"],
            "usertextures":[null,"cover"]}]}"#,
    );
    fixture.write(
        "shaders/cover_effect.vert",
        b"attribute vec3 a_Position; attribute vec2 a_TexCoord; varying vec2 uv;
          void main(){uv=a_TexCoord;gl_Position=vec4(a_Position,1.0);}",
    );
    fixture.write(
        "shaders/cover_effect.frag",
        b"uniform sampler2D g_Texture0; uniform sampler2D g_Texture1; varying vec2 uv;
          void main(){gl_FragColor=texSample2D(g_Texture0,uv)*texSample2D(g_Texture1,uv);}",
    );
    fixture.scene_objects(&[json!({
        "image": "models/solid.json", "size": [1, 1],
        "effects": [{"file": "effect.json", "passes": [{"usertextures": [null, "picture"]}]}]
    })]);

    let scene = fixture.load_with_cover_import([41, 53, 67, 255]);
    let [wlr_content::ImageEffect::AuthoredPass(effect)] = scene.images[0].effects.as_slice()
    else {
        panic!("expected one authored effect pass");
    };
    let fallback = effect.textures[&1]
        .asset_texture()
        .expect("expected the authored TEX");
    assert_eq!(fallback.mips[0].bytes.as_slice(), [255, 255, 255, 255]);
}

#[test]
fn effective_slot_zero_controls_snapshot_and_animation() {
    use image::ImageEncoder;

    let fixture = Fixture::new();
    fixture.write(
        "project.json",
        br#"{"type":"scene","file":"scene.json","general":{"properties":{
            "picture":{"type":"scenetexture","value":""}
        }}}"#,
    );
    fixture.write(
        "models/solid.json",
        br#"{"material":"materials/util/solidlayer_instance.json",
            "passthrough":true,"fullscreen":true}"#,
    );
    fixture.gain_material("cover");
    let preset = fixture.0.join("preset");
    std::fs::create_dir_all(preset.join("files")).unwrap();
    fixture.write(
        "preset/project.json",
        br#"{"dependency":"base","preset":{"picture":"files/replacement.png"}}"#,
    );
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(&[41, 53, 67, 255], 1, 1, image::ExtendedColorType::Rgba8)
        .unwrap();
    fixture.write("preset/files/replacement.png", &png);
    let plain = wlr_content::resolve_project(&fixture.0, &Default::default()).unwrap();
    let imported =
        wlr_content::resolve_project_with_preset(&fixture.0, &preset, &Default::default()).unwrap();

    let mut material = json!({"passes": [{"shader":"cover","textures":["_rt_FullFrameBuffer"]}]});
    fixture.write(
        "materials/util/solidlayer_instance.json",
        &serde_json::to_vec(&material).unwrap(),
    );
    let mut object = json!({
        "image": "models/solid.json",
        "instance": {"usertextures": ["picture"]}
    });
    fixture.scene_objects(std::slice::from_ref(&object));
    let options = SceneLoadOptions {
        shader_host: &shader_host::InProcess,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
    };
    let load = |project| {
        wlr_content::load_scene_from_resolved_with_options(project, None, &options).unwrap()
    };
    let snapshot = load(&plain);
    assert!(matches!(
        authored_base(&snapshot).textures.get(&0),
        Some(PassTexture::SceneSnapshot(_))
    ));
    assert_eq!(authored_base(&snapshot).output_extent, [100, 100]);
    let replacement = load(&imported);
    assert!(matches!(
        authored_base(&replacement).textures.get(&0),
        Some(PassTexture::Raw(image)) if image.extent() == [1, 1]
    ));
    assert_eq!(authored_base(&replacement).output_extent, [1, 1]);
    assert_eq!(replacement.images[0].size, [1.0, 1.0]);

    // Two frames of a first-party 2×1 RGBA sheet, each showing one pixel.
    let mut sheet = b"TEXV0005\0TEXI0001\0".to_vec();
    for value in [0u32, 6, 1, 1, 1, 1, 0] {
        sheet.extend_from_slice(&value.to_le_bytes());
    }
    sheet.extend_from_slice(b"TEXB0002\0");
    for value in [1u32, 1, 2, 1, 0, 0, 8] {
        sheet.extend_from_slice(&value.to_le_bytes());
    }
    sheet.extend_from_slice(&[41, 53, 67, 255, 71, 83, 97, 255]);
    sheet.extend_from_slice(b"TEXS0002\0");
    sheet.extend_from_slice(&2u32.to_le_bytes());
    for (x, seconds) in [(0.0f32, 0.25f32), (1.0, 0.5)] {
        sheet.extend_from_slice(&0u32.to_le_bytes());
        for value in [seconds, x, 0.0, 1.0, 0.0, 0.0, 1.0] {
            sheet.extend_from_slice(&value.to_le_bytes());
        }
    }
    fixture.write("materials/sheet.tex", &sheet);
    material["passes"][0]["textures"] = json!(["sheet"]);
    fixture.write(
        "materials/util/solidlayer_instance.json",
        &serde_json::to_vec(&material).unwrap(),
    );
    object["alpha"] = json!({
        "value": 1.0, "script": "export function update(v) { thisLayer.getTextureAnimation(); return v; }"
    });
    fixture.scene_objects(&[object]);
    let plain_plan = SceneScriptPlan::read(&plain, None).unwrap().unwrap();
    assert_eq!(
        plain_plan.setup(0).layers[0].texture_animation.as_deref(),
        Some([0.25, 0.5].as_slice())
    );
    let imported_plan = SceneScriptPlan::read(&imported, None).unwrap().unwrap();
    assert!(imported_plan.setup(0).layers[0].texture_animation.is_none());
}

#[test]
fn audio_scan_is_independent_of_empty_instance() {
    let fixture = Fixture::new();
    fixture.write(
        "shaders/cover.frag",
        br#"// [COMBO] {"combo":"AUDIOPROCESSING","default":0}
#if AUDIOPROCESSING
uniform float g_AudioSpectrum16Left[16];
#endif
"#,
    );
    let active = json!({"shader":"cover","combos":{"audioprocessing":1}});
    let muted = json!({"shader":"cover","combos":{"AUDIOPROCESSING":0}});
    for passes in [json!([active]), json!([muted, active])] {
        fixture.write(
            "materials/util/solidlayer_instance.json",
            &serde_json::to_vec(&json!({"passes": passes})).unwrap(),
        );
        for instance in [None, Some(json!({}))] {
            fixture.scene(instance);
            let resolved = wlr_content::resolve_project(&fixture.0, &Default::default()).unwrap();
            assert_eq!(
                wlr_content::audio_reactivity(&resolved, None).unwrap(),
                wlr_content::AudioReactivity::Reactive(wlr_content::AudioReader::Shader {
                    asset: "shaders/cover.frag".into()
                })
            );
        }
    }
}

#[test]
fn nested_user_alpha_is_not_constant_zero() {
    const VERTEX: &[u8] = b"attribute vec3 a_Position; uniform mat4 g_ModelViewProjectionMatrix;
void main() { gl_Position = mul(vec4(a_Position, 1.0), g_ModelViewProjectionMatrix); }";
    const FRAGMENT: &[u8] =
        b"uniform float g_Alpha; uniform vec3 g_Color; void main() { gl_FragColor = vec4(g_Color, g_Alpha); }";

    let fixture = Fixture::new();
    fixture.write(
        "project.json",
        br#"{"type":"scene","file":"scene.json","general":{"properties":{
            "opacity":{"type":"slider","value":0,"min":0,"max":1}
        }}}"#,
    );
    fixture.write(
        "materials/util/solidlayer_instance.json",
        br#"{"passes":[{"shader":"flat","blending":"translucent"}]}"#,
    );
    let shared = fixture.0.join("shared");
    std::fs::create_dir_all(shared.join("shaders")).unwrap();
    fixture.write("shared/shaders/flat.vert", VERTEX);
    fixture.write("shared/shaders/flat.frag", FRAGMENT);
    let metadata = wlr_content::load_project(&fixture.0).unwrap();
    let options = SceneLoadOptions {
        shader_host: &shader_host::InProcess,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
    };
    fixture.scene_objects(&[
        json!({"image": "models/solid.json", "size": [20, 10], "alpha": 0.0}),
        json!({"image": "models/solid.json", "size": [20, 10],
            "alpha": {"value": {"user": "opacity", "value": 1.0}}}),
    ]);
    let scene =
        wlr_content::load_scene_with_options(&fixture.0, Some(&shared), &metadata, &options)
            .unwrap();
    let ImageSource::AuthoredBase(bound) = &scene.images[1].source else {
        panic!("expected authored flat with bound opacity");
    };
    assert!(authored_base(&scene).constant_zero_alpha);
    assert_eq!(scene.images[1].color[3], 0.0);
    assert!(!bound.constant_zero_alpha);
}
