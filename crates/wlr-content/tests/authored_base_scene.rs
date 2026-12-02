//! Real CPU loader/worker boundary; no GPU or authored proprietary assets.
#[path = "support/shader_host.rs"]
mod shader_host;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::json;
use wlr_content::{
    AuthoredPass, BlendMode, ImageEffect, ImageSource, PassContext, PassTexture, SceneLoadOptions,
};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-authored-base-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        for name in ["models", "materials", "shaders"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
        }
        let fixture = Self(root);
        fixture.write("project.json", br#"{"type":"scene","file":"scene.json"}"#);
        fixture.write(
            "models/base.json",
            br#"{"material":"materials/base.json","width":4,"height":2}"#,
        );
        fixture.write("materials/base.json",br#"{"passes":[{"shader":"original-procedural","textures":[],"blending":"translucent"}]}"#);
        fixture.write("shaders/original-procedural.vert",b"attribute vec3 a_Position; uniform mat4 g_ModelViewProjectionMatrix; void main(){gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);}");
        fixture.write("shaders/original-procedural.frag",b"uniform vec3 g_Color;\nuniform float g_Alpha; // {\"default\":0.8}\nvoid main(){gl_FragColor=vec4(0.5*g_Color+vec3(0.25),g_Alpha);}");
        fixture.scene(false);
        fixture
    }

    fn write(&self, name: &str, bytes: &[u8]) {
        std::fs::write(self.0.join(name), bytes).unwrap();
    }

    fn scene(&self, effect: bool) {
        let effects = if effect {
            json!([{"file":"effect.json","passes":[{}]}])
        } else {
            json!([])
        };
        self.write("scene.json",&serde_json::to_vec(&json!({
            "general":{"orthogonalprojection":{"width":100,"height":80}},
            "objects":[{"image":"models/base.json","origin":[50,40,0],"size":[4,2],"color":[0.4,0.2,0.6],"alpha":0.25,"effects":effects}]
        })).unwrap());
    }

    fn load(&self) -> wlr_content::Scene {
        self.load_result().unwrap()
    }

    fn load_result(&self) -> Result<wlr_content::Scene, wlr_content::ContentError> {
        let metadata = wlr_content::load_project(&self.0).unwrap();
        let options = SceneLoadOptions {
            shader_host: &shader_host::InProcess,
            deadline: Instant::now() + Duration::from_secs(30),
            cancel: &(|| false),
        };
        wlr_content::load_scene_with_options(&self.0, None, &metadata, &options)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scalar_values(pass: &AuthoredPass, name: &str, components: usize) -> Vec<f32> {
    let (block, field) = pass
        .pipeline
        .uniform_blocks
        .iter()
        .find_map(|block| {
            block
                .fields
                .iter()
                .find(|field| field.name == name)
                .map(|field| (block, field))
        })
        .expect("declared builtin");
    let uniform = pass
        .uniforms
        .iter()
        .find(|uniform| uniform.binding == block.binding)
        .unwrap();
    (0..components)
        .map(|component| {
            let start = field.offset as usize + component * 4;
            f32::from_le_bytes(uniform.bytes[start..start + 4].try_into().unwrap())
        })
        .collect()
}

#[test]
fn authored_shader_without_worker_names_shader() {
    let fixture = Fixture::new();
    fixture.write(
        "materials/base.json",
        br#"{"passes":[{"shader":"genericimage4","textures":[],"blending":"translucent"}]}"#,
    );
    let Err(wlr_content::ContentError::Unsupported { feature, .. }) =
        wlr_content::load_scene(&fixture.0, None)
    else {
        panic!("genericimage4 should require authored material preparation");
    };
    assert!(feature.contains("genericimage4"), "{feature}");
    assert!(
        feature.contains("authored material preparation"),
        "{feature}"
    );
}

#[test]
fn lit_genericimage2_without_worker_names_lighting() {
    let fixture = Fixture::new();
    fixture.write(
        "materials/base.json",
        br#"{"passes":[{"shader":"genericimage2","textures":[],"blending":"translucent","combos":{"LIGHTING":1}}]}"#,
    );
    let Err(wlr_content::ContentError::Unsupported { feature, .. }) =
        wlr_content::load_scene(&fixture.0, None)
    else {
        panic!("lit genericimage2 should require authored material preparation");
    };
    assert!(feature.contains("lit image material"), "{feature}");
    assert!(feature.contains("LIGHTING"), "{feature}");
    assert!(
        feature.contains("authored material preparation"),
        "{feature}"
    );
    assert!(!feature.contains("other than"), "{feature}");
    assert!(!feature.contains("image shader"), "{feature}");
}

#[test]
fn procedural_base_is_owned_without_a_texture_and_packs_actual_host_builtins() {
    let fixture = Fixture::new();
    assert!(matches!(
        wlr_content::load_scene(&fixture.0, None),
        Err(wlr_content::ContentError::Unsupported { .. })
    ));
    let scene = fixture.load();
    let image = &scene.images[0];
    assert!(image.source.as_texture().is_none());
    assert_eq!(image.source.extent(), [4, 2]);
    assert_eq!(image.blend_mode, BlendMode::Translucent);
    assert_eq!(image.color, [0.4, 0.2, 0.6, 0.25]);
    assert_eq!(image.origin, [50., 40., 0.]);
    let ImageSource::AuthoredBase(base) = &image.source else {
        panic!("owned base program")
    };
    assert_eq!(base.context, PassContext::Base);
    assert!(base.textures.is_empty());
    assert!(base.pipeline.samplers.is_empty());
    assert!(base.source_copy.is_none());
    assert_eq!(scalar_values(base, "g_Color", 3), [0.4, 0.2, 0.6]);
    assert_eq!(scalar_values(base, "g_Alpha", 1), [0.25]);
    // Provenance retains the shader metadata; actual upload has host priority.
    assert!(
        base.pipeline
            .uniform_blocks
            .iter()
            .flat_map(|block| &block.fields)
            .any(|field| field.name == "g_Alpha"
                && field.value == Some(wlr_content::shader::model::ConstantValue::Float(0.8)))
    );
    // This nonlinear shader distinguishes actual builtin evaluation (.45) from
    // identity builtin followed by object multiplication (.3).
    let actual = 0.5 * scalar_values(base, "g_Color", 3)[0] + 0.25;
    assert!((actual - 0.45).abs() < 1e-6);
    assert!((actual - 0.3).abs() > 0.1);
}

#[test]
fn color_blended_authored_base_keeps_object_builtins_and_requires_opaque_clear() {
    let fixture = Fixture::new();
    fixture.write(
        "shaders/original-procedural.frag",
        br#"
uniform vec3 g_Color;
uniform vec4 g_Color4;
uniform float g_Alpha;
uniform float g_UserAlpha; // {"material":"Alpha","default":0.8}
void main() {
    vec3 color = g_UserAlpha < 0.5 ? g_Color : g_Color4.rgb;
    gl_FragColor = vec4(color, g_Alpha * g_Color4.a);
}
"#,
    );
    fixture.write(
        "scene.json",
        br#"{
        "general":{"orthogonalprojection":{"width":100,"height":80}},
        "objects":[{"image":"models/base.json","color":[0.4,0.2,0.6,0.7],"alpha":0.25,"colorBlendMode":11}]
    }"#,
    );
    let mut scene = fixture.load();
    let image = &scene.images[0];
    assert_eq!(image.color_blend_mode, Some(11));
    assert_eq!(image.color, [0.4, 0.2, 0.6, 0.25]);
    let ImageSource::AuthoredBase(base) = &image.source else {
        panic!("owned base program")
    };
    assert_eq!(scalar_values(base, "g_Color", 3), [0.4, 0.2, 0.6]);
    assert_eq!(scalar_values(base, "g_Color4", 4), [0.4, 0.2, 0.6, 0.7]);
    assert_eq!(scalar_values(base, "g_Alpha", 1), [0.25]);
    assert_eq!(scalar_values(base, "g_UserAlpha", 1), [0.25]);

    scene.clear_color[3] = 0.5;
    assert!(matches!(
        scene.validated_draw_order(),
        Err(wlr_content::ContentError::Unsupported { feature, .. })
            if feature.contains("colorBlendMode") && feature.contains("opaque clear")
    ));
}

#[test]
fn color_blended_layer_output_producer_requires_a_scene_draw() {
    let fixture = Fixture::new();
    fixture.write(
        "scene.json",
        br#"{
            "general":{"orthogonalprojection":{"width":100,"height":80}},
            "objects":[{"image":"models/base.json","colorBlendMode":11},{"image":"models/base.json"}]
        }"#,
    );
    let mut scene = fixture.load();
    let ImageSource::AuthoredBase(consumer) = &mut scene.images[1].source else {
        panic!("authored consumer")
    };
    consumer.textures.insert(
        1,
        PassTexture::LayerOutput(wlr_content::LayerOutputRead {
            image: 0,
            extent: [4, 2],
            sampling: wlr_content::SceneSnapshotRead::sampling_policy(),
        }),
    );
    assert_eq!(scene.layer_output_producers(), vec![true, false]);
    assert!(scene.validated_draw_order().is_ok());

    scene.draw_order = Some(vec![wlr_content::SceneDraw::Image(1)]);
    assert!(matches!(
        scene.validated_draw_order(),
        Err(wlr_content::ContentError::Unsupported { feature, .. }) if feature == "layer has no scene draw"
    ));
    scene.images[0].color_blend_mode = None;
    assert!(scene.validated_draw_order().is_ok());
}

#[test]
fn composition_group_rejects_a_color_blended_member() {
    let fixture = Fixture::new();
    fixture.write(
        "models/group.json",
        br#"{"material":"materials/group.json","passthrough":true}"#,
    );
    fixture.write("materials/group.json", br#"{"passes":[{"shader":"group","blending":"translucent","textures":["_rt_FullFrameBuffer"]}]}"#);
    fixture.write("shaders/group.vert", b"attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 uv;void main(){gl_Position=vec4(a_Position,1.0);uv=a_TexCoord;}");
    fixture.write("shaders/group.frag", b"uniform sampler2D g_Texture0;varying vec2 uv;void main(){gl_FragColor=texSample2D(g_Texture0,uv);}");
    let mut scene = json!({
        "general":{"orthogonalprojection":{"width":100,"height":80}},
        "objects":[
            {"id":1,"image":"models/group.json","size":"20 20","origin":"50 40 0"},
            {"id":2,"parent":1,"image":"models/base.json","size":"4 2","origin":"0 0 0"}
        ]
    });
    fixture.write("scene.json", &serde_json::to_vec(&scene).unwrap());
    assert!(matches!(
        fixture.load().draw_order.unwrap().as_slice(),
        [
            wlr_content::SceneDraw::GroupMember { .. },
            wlr_content::SceneDraw::Image(_)
        ]
    ));

    scene["objects"][1]["colorBlendMode"] = json!(11);
    fixture.write("scene.json", &serde_json::to_vec(&scene).unwrap());
    assert!(matches!(
        fixture.load_result(),
        Err(wlr_content::ContentError::Unsupported { feature, .. })
            if feature.contains("colorBlendMode") && feature.contains("composition group member")
    ));
}

#[test]
fn base_asset_slot_zero_and_model_dimensions_feed_the_following_effect() {
    let fixture = Fixture::new();
    fixture.write(
        "materials/base.json",
        br#"{"passes":[{"shader":"original-woven","textures":["source"]}]}"#,
    );
    fixture.write("shaders/original-woven.vert",b"attribute vec3 a_Position;attribute vec2 a_TexCoord;uniform mat4 g_ModelViewProjectionMatrix;uniform float g_Time;varying vec2 uv;void main(){gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);uv=a_TexCoord+vec2(sin(g_Time)*0.01,0.0);}");
    fixture.write("shaders/original-woven.frag",b"uniform sampler2D g_Texture0;varying vec2 uv;void main(){gl_FragColor=texSample2D(g_Texture0,uv);}");
    let mut tex = b"TEXV0005\0TEXI0001\0".to_vec();
    for value in [0u32, 2, 2, 2, 2, 2, 0] {
        tex.extend_from_slice(&value.to_le_bytes());
    }
    tex.extend_from_slice(b"TEXB0001\0");
    for value in [1u32, 1, 2, 2, 16] {
        tex.extend_from_slice(&value.to_le_bytes());
    }
    tex.extend_from_slice(&[
        255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 128,
    ]);
    fixture.write("materials/source.tex", &tex);
    fixture.write(
        "effect.json",
        br#"{"passes":[{"material":"materials/effect.json"}]}"#,
    );
    fixture.write(
        "materials/effect.json",
        br#"{"passes":[{"shader":"original-finish"}]}"#,
    );
    fixture.write("shaders/original-finish.vert",b"attribute vec3 a_Position;attribute vec2 a_TexCoord;uniform mat4 g_ModelViewProjectionMatrix;varying vec2 uv;void main(){gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);uv=a_TexCoord;}");
    fixture.write("shaders/original-finish.frag",b"uniform sampler2D g_Texture0;uniform vec4 g_Texture0Resolution;varying vec2 uv;void main(){gl_FragColor=texSample2D(g_Texture0,uv)*vec4(g_Texture0Resolution.z/4.0,1.0,1.0,1.0);}");
    fixture.scene(true);
    let mut scene_json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture.0.join("scene.json")).unwrap()).unwrap();
    scene_json["objects"][0]
        .as_object_mut()
        .unwrap()
        .remove("size");
    fixture.write("scene.json", &serde_json::to_vec(&scene_json).unwrap());
    let scene = fixture.load();
    let image = &scene.images[0];
    assert_eq!(
        image.size,
        [4., 2.],
        "model dimensions, not the 2x2 asset, supply local extent"
    );
    assert_eq!(image.blend_mode, BlendMode::Opaque);
    let ImageSource::AuthoredBase(base) = &image.source else {
        panic!("owned textured base")
    };
    let texture = base
        .textures
        .get(&0)
        .and_then(PassTexture::asset_texture)
        .expect("real TEX Asset0");
    assert_eq!(texture.mips[0].bytes[0..4], [255, 0, 0, 255]);
    assert_eq!(base.output_extent, [4, 2]);
    assert!(
        base.uniforms
            .iter()
            .any(|uniform| !uniform.time_offsets.is_empty())
    );
    let [ImageEffect::AuthoredPass(effect)] = image.effects.as_slice() else {
        panic!("one effect after base")
    };
    assert_eq!(effect.context, PassContext::Effect);
    assert!(matches!(
        effect.textures.get(&0),
        Some(PassTexture::CurrentImage(_))
    ));
    assert!(
        effect.source_copy.is_none(),
        "never reset to an original/fake texture"
    );
    assert_eq!(
        scalar_values(effect, "g_Texture0Resolution", 4),
        [4., 2., 4., 2.]
    );
}

/// Decision `audio/reactivity-static-file-check`: a base material that reads the spectrum makes the scene
/// audio-reactive (the predicate looked at effects only), and the static
/// analysis the manager uses agrees.
#[test]
fn spectrum_in_the_base_material_makes_the_scene_audio_reactive() {
    let fixture = Fixture::new();
    let resolved = || wlr_content::resolve_project(&fixture.0, &Default::default()).unwrap();
    assert!(!fixture.load().reads_audio_spectrum());
    assert!(
        !wlr_content::audio_reactivity(&resolved(), None)
            .unwrap()
            .is_reactive()
    );
    fixture.write(
        "shaders/original-procedural.frag",
        b"uniform vec3 g_Color;\nuniform float g_AudioSpectrum16Left[16];\nvoid main(){gl_FragColor=vec4(0.5*g_Color+vec3(g_AudioSpectrum16Left[0]),1.0);}",
    );
    let scene = fixture.load();
    let ImageSource::AuthoredBase(base) = &scene.images[0].source else {
        panic!("owned base program")
    };
    assert!(base.uniforms.iter().any(|u| !u.audio_spectrum.is_empty()));
    assert!(scene.images[0].effects.is_empty(), "no effect reads it");
    assert!(scene.reads_audio_spectrum());
    assert_eq!(
        wlr_content::audio_reactivity(&resolved(), None).unwrap(),
        wlr_content::AudioReactivity::Reactive(wlr_content::AudioReader::Shader {
            asset: "shaders/original-procedural.frag".into()
        })
    );
}
