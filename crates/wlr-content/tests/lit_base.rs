//! Lit base materials (LIGHTING/REFLECTION): engine light combos, packed light
//! uniforms, layer transforms and the reflection prefix read. Synthetic,
//! first-party shaders through the real CPU worker; no GPU, no Steam assets.
#[path = "support/shader_host.rs"]
mod shader_host;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use wlr_content::{HostUniformKind, ImageSource, LightField, PassTexture, SceneLoadOptions};

const VERTEX: &str = "attribute vec3 a_Position; attribute vec2 a_TexCoord;
uniform mat4 g_ModelViewProjectionMatrix;
varying vec2 v_TexCoord;
#if LIGHTING
uniform mat4 g_ModelMatrix;
uniform mat4 g_ViewProjectionMatrix;
uniform mat3 g_NormalModelMatrix;
varying vec3 v_WorldPos;
varying vec3 v_Normal;
varying vec3 v_ScreenPos;
#endif
void main(){
#if LIGHTING
vec4 world=mul(vec4(a_Position,1.0),g_ModelMatrix);
v_WorldPos=world.xyz;
v_Normal=mul(vec3(0,0,1),g_NormalModelMatrix);
gl_Position=mul(world,g_ViewProjectionMatrix);
v_ScreenPos=gl_Position.xyw;
#else
gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);
#endif
v_TexCoord=a_TexCoord;}";

const FRAGMENT: &str = "// [COMBO] {\"combo\":\"LIGHTING\",\"default\":0}
uniform sampler2D g_Texture0;
varying vec2 v_TexCoord;
#if LIGHTING
uniform vec3 g_LightAmbientColor;
uniform sampler2D g_Texture3; // {\"hidden\":true,\"default\":\"_rt_MipMappedFrameBuffer\"}
uniform float g_Texture3MipMapInfo;
varying vec3 v_WorldPos;
varying vec3 v_Normal;
varying vec3 v_ScreenPos;
#endif
#if LIGHTS_SPOT
uniform vec4 g_LSpot_Color[LIGHTS_SPOT];
uniform vec4 g_LSpot_Origin[LIGHTS_SPOT];
uniform vec4 g_LSpot_Direction[LIGHTS_SPOT];
#endif
void main(){
vec4 color=texSample2D(g_Texture0,v_TexCoord);
#if LIGHTING
vec3 light=g_LightAmbientColor*color.rgb;
#if LIGHTS_SPOT
vec3 delta=g_LSpot_Origin[0].xyz-v_WorldPos;
float cookie=smoothstep(g_LSpot_Direction[0].w,g_LSpot_Origin[0].w,-dot(normalize(delta),g_LSpot_Direction[0].xyz));
light+=g_LSpot_Color[0].rgb*cookie*max(dot(normalize(delta),normalize(v_Normal)),0.0);
#endif
vec2 screen=(v_ScreenPos.xy/v_ScreenPos.z)*0.5+0.5;
light+=texSample2DLod(g_Texture3,screen,g_Texture3MipMapInfo).rgb*0.01;
color.rgb=light;
#endif
gl_FragColor=color;}";

struct Fixture(PathBuf);

impl Fixture {
    fn new(combos: Value, lights: Value) -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-lit-base-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        for name in ["models", "materials", "shaders"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
        }
        let f = Self(root);
        f.write("project.json", br#"{"type":"scene","file":"scene.json"}"#);
        f.write(
            "models/lit.json",
            br#"{"material":"materials/lit.json","width":8,"height":4}"#,
        );
        f.write(
            "materials/lit.json",
            &serde_json::to_vec(&json!({"passes":[{"shader":"lit","blending":"translucent",
                "textures":["white"],"combos":combos}]}))
            .unwrap(),
        );
        f.write("materials/white.tex", &white_tex());
        f.write("shaders/lit.vert", VERTEX.as_bytes());
        f.write("shaders/lit.frag", FRAGMENT.as_bytes());
        let mut objects = vec![json!({"image":"models/lit.json","origin":"50 40 0",
            "size":"8 4","scale":"2 2 1"})];
        objects.extend(lights.as_array().unwrap().iter().cloned());
        f.write(
            "scene.json",
            &serde_json::to_vec(&json!({
                "general":{"orthogonalprojection":{"width":100,"height":80},
                    "clearcolor":"0 0 0","ambientcolor":"0.25 0.25 0.25",
                    "lightconfig":{"spot":1}},
                "objects":objects
            }))
            .unwrap(),
        );
        f
    }

    fn write(&self, name: &str, bytes: &[u8]) {
        std::fs::write(self.0.join(name), bytes).unwrap();
    }

    fn load(&self) -> Result<wlr_content::Scene, wlr_content::ContentError> {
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

fn white_tex() -> Vec<u8> {
    let mut out = b"TEXV0005\0TEXI0001\0".to_vec();
    for n in [0u32, 2, 2, 2, 2, 2, 0] {
        out.extend_from_slice(&n.to_le_bytes());
    }
    out.extend_from_slice(b"TEXB0001\0");
    for n in [1u32, 1, 2, 2, 16] {
        out.extend_from_slice(&n.to_le_bytes());
    }
    out.extend_from_slice(&[255; 16]);
    out
}

fn spot() -> Value {
    json!({"light":"lspot","origin":"60 40 20","angles":"0 0 3.14159265","color":"1 0.5 0",
        "intensity":2.0,"radius":30.0,"innercone":30.0,"outercone":60.0})
}

fn floats(pass: &wlr_content::AuthoredPass, name: &str, count: usize) -> Vec<f32> {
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
        .unwrap_or_else(|| panic!("declared {name}"));
    let bytes = &pass
        .uniforms
        .iter()
        .find(|uniform| uniform.binding == block.binding)
        .unwrap()
        .bytes;
    (0..count)
        .map(|i| {
            let at = field.offset as usize + i * 4;
            f32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
        })
        .collect()
}

fn host_kinds(pass: &wlr_content::AuthoredPass) -> Vec<HostUniformKind> {
    pass.uniforms
        .iter()
        .flat_map(|uniform| uniform.host_values.iter().map(|host| host.kind))
        .collect()
}

#[test]
fn lit_base_prefetch_uses_the_same_engine_combos_as_the_loader() {
    let fixture = Fixture::new(json!({"LIGHTING": 1}), json!([spot()]));
    let material = std::fs::read(fixture.0.join("materials/lit.json")).unwrap();
    fixture.write("materials/lit-second.json", &material);
    fixture.write(
        "models/lit-second.json",
        br#"{"material":"materials/lit-second.json","width":8,"height":4}"#,
    );
    let mut data: Value =
        serde_json::from_slice(&std::fs::read(fixture.0.join("scene.json")).unwrap()).unwrap();
    let mut second = data["objects"][0].clone();
    second["image"] = json!("models/lit-second.json");
    data["objects"].as_array_mut().unwrap().push(second);
    fixture.write("scene.json", &serde_json::to_vec(&data).unwrap());
    let metadata = wlr_content::load_project(&fixture.0).unwrap();
    shader_host::assert_prefetch_parity(
        |shader_host| {
            let options = SceneLoadOptions {
                shader_host,
                deadline: Instant::now() + Duration::from_secs(30),
                cancel: &|| false,
            };
            wlr_content::load_scene_with_options(&fixture.0, None, &metadata, &options)
        },
        Some("materials/lit-second.json"),
    );
}

#[test]
fn lit_base_packs_spot_light_layer_transforms_and_reads_the_reflection_prefix() {
    let fixture = Fixture::new(json!({"LIGHTING": 1}), json!([spot()]));
    let scene = fixture.load().unwrap();
    let ImageSource::AuthoredBase(base) = &scene.images[0].source else {
        panic!("lit base is authored");
    };
    // LIGHTS_SPOT from lightconfig declared the arrays with one slot.
    assert_eq!(
        floats(base, "g_LSpot_Color", 4),
        [2.0, 1.0, 0.0, 30.0],
        "colour · intensity, radius in w"
    );
    let origin = floats(base, "g_LSpot_Origin", 4);
    assert_eq!(&origin[..3], &[60.0, 40.0, 20.0]);
    assert!((origin[3] - 30f32.to_radians().cos()).abs() < 1e-5);
    let direction = floats(base, "g_LSpot_Direction", 4);
    assert!((direction[0] + 1.0).abs() < 1e-5 && direction[1].abs() < 1e-5);
    assert!((direction[3] - 60f32.to_radians().cos()).abs() < 1e-5);
    assert_eq!(floats(base, "g_LightAmbientColor", 3), [0.25, 0.25, 0.25]);
    // Local (0,0) of the 8×4 base is the quad corner (50,40) − 2·(4,2).
    let model = floats(base, "g_ModelMatrix", 16);
    assert_eq!(&model[12..15], &[42.0, 36.0, 0.0]);
    assert_eq!(model[0], 2.0);
    let kinds = host_kinds(base);
    for kind in [
        HostUniformKind::ModelMatrix,
        HostUniformKind::ViewProjectionMatrix,
        HostUniformKind::NormalModelMatrix,
    ] {
        assert!(kinds.contains(&kind), "{kind:?} is renderer-owned");
    }
    assert!(kinds.iter().any(|kind| matches!(
        kind,
        HostUniformKind::Light(light) if light.field == LightField::SpotColor && light.len == 1
    )));
    // The reflection read is the prefix at this layer's own draw.
    let Some(PassTexture::SceneSnapshot(read)) = base.textures.get(&3) else {
        panic!("reflection slot reads the scene prefix");
    };
    assert!(read.layer_reflection && !read.layer_quad);
    assert_eq!(read.before_draw, 0);
    assert_eq!(read.extent, [100, 80]);
    assert_eq!(floats(base, "g_Texture3MipMapInfo", 1), [0.0]);
    scene.validated_draw_order().unwrap();
}

#[test]
fn unlit_material_gets_no_engine_light_combos_and_hidden_lights_pack_black() {
    let fixture = Fixture::new(json!({"LIGHTING": 0}), json!([spot()]));
    let scene = fixture.load().unwrap();
    let ImageSource::AuthoredBase(base) = &scene.images[0].source else {
        panic!("authored base");
    };
    assert!(host_kinds(base).is_empty());
    assert!(!base.textures.contains_key(&3));
    assert!(
        !base
            .pipeline
            .uniform_blocks
            .iter()
            .flat_map(|block| &block.fields)
            .any(|field| field.name.starts_with("g_LSpot"))
    );

    let mut hidden = spot();
    hidden["visible"] = json!(false);
    let fixture = Fixture::new(json!({"LIGHTING": 1}), json!([hidden]));
    let scene = fixture.load().unwrap();
    let ImageSource::AuthoredBase(base) = &scene.images[0].source else {
        panic!("authored base");
    };
    assert_eq!(floats(base, "g_LSpot_Color", 4), [0.0, 0.0, 0.0, 30.0]);
}

#[test]
fn light_objects_are_not_drawn_and_unsupported_lights_refuse_by_name() {
    let fixture = Fixture::new(json!({"LIGHTING": 1}), json!([{"light":"ltube"}]));
    let error = fixture.load().unwrap_err().to_string();
    assert!(error.contains("light type ltube"), "{error}");
    let fixture = Fixture::new(json!({"LIGHTING": 0}), json!([{"light":"point"}]));
    let scene = fixture.load().unwrap();
    assert_eq!(scene.images.len(), 1);
    assert_eq!(scene.draw_order.as_ref().map(Vec::len), Some(1));
}

#[test]
fn engine_spot_combo_wins_over_lowercase_instance() {
    let fixture = Fixture::new(json!({"LIGHTING": 1}), json!([spot()]));
    let mut scene: Value =
        serde_json::from_slice(&std::fs::read(fixture.0.join("scene.json")).unwrap()).unwrap();
    scene["objects"][0]["instance"] = json!({"combos": {"lights_spot": 0}});
    fixture.write("scene.json", &serde_json::to_vec(&scene).unwrap());

    for threads in [0, 2] {
        let scene = wlr_content::shader::with_scene_shader_prefetch_threads(threads, || {
            fixture.load().unwrap()
        });
        let ImageSource::AuthoredBase(base) = &scene.images[0].source else {
            panic!("lit base is authored");
        };
        assert_eq!(
            base.pipeline.combos.get("LIGHTS_SPOT"),
            Some(&1),
            "{threads} prefetch threads"
        );
        assert_eq!(floats(base, "g_LSpot_Color", 4), [2.0, 1.0, 0.0, 30.0]);
    }
}
