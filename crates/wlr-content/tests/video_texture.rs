//! A video TEX (MP4 in slot 0 of an image material) loads into a shared scene
//! video without decoding; every other use is refused.
#[path = "support/shader_host.rs"]
mod shader_host;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use wlr_content::{
    ContentError, ImageEffect, ImageSource, PassContext, PassTexture, SceneCpuBudget,
    SceneLoadOptions, SceneScriptPlan, TextureAddress, TextureFilter, VideoTextureId,
    collect_warnings, load_scene, resolve_project,
};

static NEXT: AtomicUsize = AtomicUsize::new(0);
const SLOT_ZERO_ONLY: &str = "video texture is supported only as an image material's slot 0";
const SCRIPT: &str = "export function update(v) { return v; }";

/// Bytes that open with an MP4 `ftyp` box; `tag` makes distinct streams.
fn mp4(tag: u8) -> Vec<u8> {
    let mut bytes = 16u32.to_be_bytes().to_vec();
    bytes.extend_from_slice(b"ftypisom");
    bytes.extend_from_slice(&[0, 0, 2, 0]);
    bytes.extend_from_slice(b"\0\0\0\x0dmdat");
    bytes.extend_from_slice(&[tag; 5]);
    bytes
}

/// Corpus layout (3122339805): TEXB0003, one raw mip of the storage extent
/// holding the MP4 stream; flags clamp + nearest + video.
fn video_tex(payload: &[u8]) -> Vec<u8> {
    let mut tex = b"TEXV0005\0TEXI0001\0".to_vec();
    let words = |tex: &mut Vec<u8>, words: &[u32]| {
        for word in words {
            tex.extend_from_slice(&word.to_le_bytes());
        }
    };
    words(&mut tex, &[0, 0x23, 64, 32, 60, 30, 0]);
    tex.extend_from_slice(b"TEXB0003\0");
    words(
        &mut tex,
        &[1, u32::MAX, 1, 64, 32, 0, 0, payload.len() as u32],
    );
    tex.extend_from_slice(payload);
    tex
}

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new(objects: Value) -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-video-texture-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let base = root.join("base");
        for dir in ["models", "materials", "shaders"] {
            std::fs::create_dir_all(base.join(dir)).unwrap();
        }
        let fixture = Self { root };
        fixture.write(
            "project.json",
            &serde_json::to_vec(
                &json!({"type":"scene","file":"scene.json","general":{"properties":{
                    "picture":{"type":"scenetexture","value":""}
                }}}),
            )
            .unwrap(),
        );
        fixture.objects(objects);
        fixture.write(
            "shaders/genericimage2.vert",
            include_bytes!("../src/shader/reference/genericimage2.vert"),
        );
        fixture.write(
            "shaders/genericimage2.frag",
            include_bytes!("../src/shader/reference/genericimage2.frag"),
        );
        fixture.write("shaders/genericimage3.vert", b"attribute vec3 a_Position;attribute vec2 a_TexCoord;uniform mat4 g_ModelViewProjectionMatrix;varying vec2 uv;void main(){gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);uv=a_TexCoord;}");
        fixture.write("shaders/genericimage3.frag", b"uniform sampler2D g_Texture0;varying vec2 uv;void main(){gl_FragColor=texSample2D(g_Texture0,uv);}");
        fixture.write("shaders/masked.frag", b"uniform sampler2D g_Texture0;uniform sampler2D g_Texture1;varying vec2 uv;void main(){gl_FragColor=texSample2D(g_Texture0,uv)*texSample2D(g_Texture1,uv).r;}");
        fixture.write("shaders/masked.vert", b"attribute vec3 a_Position;attribute vec2 a_TexCoord;uniform mat4 g_ModelViewProjectionMatrix;varying vec2 uv;void main(){gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);uv=a_TexCoord;}");
        fixture.write(
            "effect.json",
            br#"{"passes":[{"material":"materials/effect.json"}]}"#,
        );
        fixture.write(
            "materials/effect.json",
            br#"{"passes":[{"shader":"genericimage3"}]}"#,
        );
        fixture.material("native", "genericimage2", "clip");
        fixture.material("authored", "genericimage3", "clip");
        fixture.write("materials/clip.tex", &video_tex(&mp4(1)));
        fixture
    }

    fn base(&self) -> PathBuf {
        self.root.join("base")
    }

    fn write(&self, name: &str, bytes: &[u8]) {
        let path = self.base().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    fn objects(&self, objects: Value) {
        self.write(
            "scene.json",
            &serde_json::to_vec(&json!({
                "general": {"orthogonalprojection": {"width": 100, "height": 50}},
                "objects": objects,
            }))
            .unwrap(),
        );
    }

    /// `models/<name>.json` over `materials/<name>.json` binding `texture` in slot 0.
    fn material(&self, name: &str, shader: &str, texture: &str) {
        self.write(
            &format!("models/{name}.json"),
            format!(r#"{{"material":"materials/{name}.json"}}"#).as_bytes(),
        );
        self.write(
            &format!("materials/{name}.json"),
            &serde_json::to_vec(&json!({"passes":[{
                "shader": shader, "blending": "translucent", "textures": [texture],
                "usertextures": ["picture"]
            }]}))
            .unwrap(),
        );
    }

    fn load(&self) -> Result<wlr_content::Scene, ContentError> {
        let metadata = wlr_content::load_project(&self.base()).unwrap();
        let options = SceneLoadOptions {
            shader_host: &shader_host::InProcess,
            deadline: Instant::now() + Duration::from_secs(30),
            cancel: &(|| false),
        };
        wlr_content::load_scene_with_options(&self.base(), None, &metadata, &options)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn read_all(source: &wlr_content::OwnedMediaRange) -> Vec<u8> {
    let mut bytes = vec![0; source.len() as usize];
    let mut at = 0;
    while at < bytes.len() {
        at += source.read_at(at as u64, &mut bytes[at..]).unwrap();
    }
    bytes
}

fn assert_slot_zero_refusal(result: Result<wlr_content::Scene, ContentError>) {
    let error = result.unwrap_err();
    assert!(error.to_string().contains(SLOT_ZERO_ONLY), "{error}");
}

#[test]
fn native_and_authored_layers_share_one_registered_video() {
    let fixture = Fixture::new(json!([
        {"image": "models/native.json"},
        {"image": "models/authored.json", "effects": [{"file": "effect.json", "passes": [{}]}]},
    ]));
    let scene = fixture.load().unwrap();

    let ImageSource::Video(native) = &scene.images[0].source else {
        panic!("native genericimage2 layer binds the video as its source")
    };
    assert_eq!(native.extent(), [60, 30]);
    assert_eq!(
        scene.images[0].size,
        [60., 30.],
        "quad takes the logical size"
    );
    assert_eq!(native.sampling.address, TextureAddress::ClampToEdge);
    assert_eq!(native.sampling.mag, TextureFilter::Nearest);

    let ImageSource::AuthoredBase(base) = &scene.images[1].source else {
        panic!("genericimage3 layer is an authored base")
    };
    let Some(PassTexture::Video(authored)) = base.textures.get(&0) else {
        panic!("authored base binds the video in slot 0")
    };
    assert_eq!(
        base.output_extent,
        [60, 30],
        "autosize from the logical size"
    );
    let [ImageEffect::AuthoredPass(effect)] = scene.images[1].effects.as_slice() else {
        panic!("one effect over the video base")
    };
    assert_eq!(effect.context, PassContext::Effect);

    let videos = scene.video_textures();
    assert_eq!(videos.len(), 1, "one TEX registers one video");
    assert!(std::sync::Arc::ptr_eq(&videos[0], &native.texture));
    assert!(std::sync::Arc::ptr_eq(&videos[0], &authored.texture));
    assert_eq!(videos[0].id, VideoTextureId(0));
    assert_eq!(videos[0].name, "materials/clip.tex");
    assert_eq!(videos[0].extent, [60, 30]);
    assert_eq!(videos[0].storage, [64, 32]);
    assert_eq!(read_all(&videos[0].source), mp4(1));
}

#[test]
fn native_video_loads_without_a_shader_host() {
    let fixture = Fixture::new(json!([{"image": "models/native.json"}]));
    let scene = load_scene(&fixture.base(), None).unwrap();
    assert!(matches!(scene.images[0].source, ImageSource::Video(_)));
    assert_eq!(scene.video_textures().len(), 1);
}

#[test]
fn video_as_a_mask_or_effect_texture_is_refused() {
    let fixture = Fixture::new(json!([{"image": "models/masked.json"}]));
    fixture.write(
        "models/masked.json",
        br#"{"material":"materials/masked.json"}"#,
    );
    fixture.write(
        "materials/masked.json",
        br#"{"passes":[{"shader":"masked","textures":["clip","clip"]}]}"#,
    );
    assert_slot_zero_refusal(fixture.load());

    // Effect texture: slot 1 of an effect pass over an ordinary layer.
    let effect = Fixture::new(json!([{"image": "models/native.json",
        "effects": [{"file": "effect.json", "passes": [{"textures": [null, "clip"]}]}]}]));
    effect.write(
        "materials/effect.json",
        br#"{"passes":[{"shader":"masked"}]}"#,
    );
    assert_slot_zero_refusal(effect.load());
}

#[test]
fn local_targets_over_a_video_take_the_binding_sampling() {
    let fixture = Fixture::new(json!([
        {"image": "models/native.json",
            "effects": [{"file": "local.json", "passes": [{}]}]},
        {"image": "models/authored.json",
            "effects": [{"file": "local.json", "passes": [{}]}]},
    ]));
    fixture.write(
        "local.json",
        br#"{"fbos":[{"name":"P","scale":1,"format":"rgba8888"}],"passes":[
            {"material":"materials/effect.json","target":"P","bind":[{"name":"previous","index":0}]},
            {"material":"materials/effect.json","bind":[{"name":"P","index":0}]}]}"#,
    );
    let scene = fixture.load().unwrap();
    for (layer, image) in ["native", "authored"].into_iter().zip(&scene.images) {
        // The second draw reads `P`, a target the first draw wrote.
        let Some(ImageEffect::AuthoredPass(second)) = image.effects.last() else {
            panic!("{layer}: the local effect ends in an authored draw")
        };
        let Some(PassTexture::LocalTarget { id, sampling, .. }) = second.textures.get(&0) else {
            panic!("{layer}: the second draw reads the local target")
        };
        assert_eq!(id.version, 1, "{layer}: the first draw's output");
        let local = *sampling;
        // The fixture TEX clamps and disables interpolation.
        assert_eq!(local.address, TextureAddress::ClampToEdge, "{layer}");
        assert_eq!(
            [local.mag, local.min, local.mip],
            [TextureFilter::Nearest; 3],
            "{layer}"
        );
    }
}

#[test]
fn a_fifth_distinct_video_is_refused() {
    let objects: Vec<Value> = (0..5)
        .map(|n| json!({"image": format!("models/clip{n}.json")}))
        .collect();
    let fixture = Fixture::new(Value::Array(objects));
    for n in 0..5u8 {
        fixture.material(&format!("clip{n}"), "genericimage2", &format!("clip{n}"));
        fixture.write(&format!("materials/clip{n}.tex"), &video_tex(&mp4(n)));
    }
    let error = load_scene(&fixture.base(), None).unwrap_err();
    assert!(
        matches!(&error, ContentError::Unsupported { asset, feature }
            if asset == "materials/clip4.tex" && feature.contains("more than 4 video textures")),
        "{error}"
    );
    // Four distinct videos fit; one TEX bound twice counts once.
    fixture.material("clip4", "genericimage2", "clip0");
    let scene = load_scene(&fixture.base(), None).unwrap();
    let ids: Vec<_> = scene.video_textures().iter().map(|v| v.id).collect();
    assert_eq!(ids, (0..4).map(VideoTextureId).collect::<Vec<_>>());
}

#[test]
fn a_user_texture_replaces_the_video_and_registers_none() {
    let fixture = Fixture::new(json!([{"image": "models/native.json", "size": [8, 8]}]));
    let preset = fixture.root.join("selected");
    std::fs::create_dir_all(preset.join("files")).unwrap();
    std::fs::write(
        preset.join("project.json"),
        serde_json::to_vec(&json!({"dependency":"base","preset":{"picture":"files/pic.png"}}))
            .unwrap(),
    )
    .unwrap();
    let mut png = Vec::new();
    image::ImageEncoder::write_image(
        image::codecs::png::PngEncoder::new(&mut png),
        &[1, 2, 3, 255].repeat(4),
        2,
        2,
        image::ExtendedColorType::Rgba8,
    )
    .unwrap();
    std::fs::write(preset.join("files/pic.png"), png).unwrap();
    let resolved =
        resolve_project(&preset, &BTreeMap::from([("base".into(), fixture.base())])).unwrap();
    let scene = wlr_content::load_scene_from_resolved(&resolved, None).unwrap();
    assert!(matches!(scene.images[0].source, ImageSource::Raw(_)));
    assert!(scene.video_textures().is_empty());
}

#[test]
fn a_failed_hidden_layer_rolls_back_its_video() {
    let fixture = Fixture::new(json!([
        {"id": 1, "image": "models/native.json", "alpha": {"value": 1.0, "script": SCRIPT}},
        {"id": 2, "name": "Broken", "image": "models/broken.json", "visible": false,
         "angles": "1 0 0"},
        {"id": 3, "name": "Fits", "image": "models/fits.json", "visible": false},
    ]));
    fixture.material("broken", "genericimage2", "broken");
    fixture.write("materials/broken.tex", &video_tex(&mp4(2)));
    fixture.material("fits", "genericimage2", "fits");
    fixture.write("materials/fits.tex", &video_tex(&mp4(3)));
    let root: &Path = &fixture.base();
    let resolved = resolve_project(root, &Default::default()).unwrap();
    let plan = SceneScriptPlan::read(&resolved, None).unwrap().unwrap();
    let (live, warnings) = collect_warnings(|| {
        plan.load_live(
            &resolved,
            None,
            &plan.authored_outcome(),
            SceneCpuBudget::default(),
            None,
        )
        .unwrap()
    });
    assert!(
        live.layers.image(1).is_none(),
        "the broken layer is skipped"
    );
    assert!(live.layers.image(2).is_some());
    assert!(
        warnings
            .iter()
            .any(|warning| warning.message.contains("layer Broken")),
        "{warnings:?}"
    );
    let videos = live.scene.video_textures();
    let names: Vec<_> = videos.iter().map(|v| (v.id, v.name.as_str())).collect();
    assert_eq!(
        names,
        [
            (VideoTextureId(0), "materials/clip.tex"),
            (VideoTextureId(1), "materials/fits.tex"),
        ],
        "the rolled-back video leaves neither an entry nor an id"
    );
}
