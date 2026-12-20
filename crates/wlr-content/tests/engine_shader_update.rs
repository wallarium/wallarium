//! An engine update may rewrite the built-in shaders of every scene at once.
//! A rewrite that computes the same picture changes nothing; one that computes
//! another picture is never drawn by the old native math.

#[path = "support/particle.rs"]
mod particle;
#[path = "support/shader_host.rs"]
mod shader_host;

use std::time::{Duration, Instant};

use particle::{Fixture, node};
use serde_json::json;
use wlr_content::shader::worker::ShaderCompileHost;
use wlr_content::{ContentError, ImageSource, Scene, SceneLoadOptions};

const LIBRARY: &str = "
#define FORMAT_RG88 8
vec4 Project(vec3 position, out float depth)
{
    vec4 projected = mul(vec4(position, 1.0), g_ModelViewProjectionMatrix);
#if DEPTHOFFSET
    projected.z -= 1.0;
#endif
    depth = projected.w;
    return projected;
}
";
const IMAGE_VERTEX: &str = "
uniform mat4 g_ModelViewProjectionMatrix;
attribute vec2 a_TexCoord;
attribute vec3 a_Position;
varying vec4 v_TexCoord;
#include \"engine_update.h\"
void main() {
    float depth;
    gl_Position = Project(a_Position, depth);
    v_TexCoord = a_TexCoord.xyxy;
}
";
const IMAGE_FRAGMENT: &str = "
// [COMBO] {\"material\":\"soft\",\"combo\":\"SOFTBLENDING\",\"default\":0}
uniform sampler2D g_Texture0; // {\"label\":\"albedo\"}
uniform float g_UserAlpha; // {\"material\":\"Alpha\",\"default\":1,\"range\":[0,1]}
uniform float g_Brightness; // {\"material\":\"Brightness\",\"default\":1}
varying vec4 v_TexCoord;
void main() {
    vec4 color = texSample2D(g_Texture0, v_TexCoord.zw);
    color.a *= g_UserAlpha;
    color.rgb *= g_Brightness;
#if SOFTBLENDING
    color.a *= 0.5;
#endif
    gl_FragColor = color;
}
";

/// The particle stages after the same kind of rewrite.
fn particle_stages() -> [String; 2] {
    let replace = |source: &str, from: &str, to: &str| {
        assert!(source.contains(from), "{from}");
        source.replace(from, to)
    };
    let vertex = include_str!("../src/shader/reference/genericparticle.vert");
    let vertex = replace(
        vertex,
        "void main() {",
        "#include \"engine_update.h\"\nvoid main() {",
    );
    let vertex = replace(
        &vertex,
        "gl_Position = mul(vec4(world, 1.0), g_ModelViewProjectionMatrix);",
        "float depth; gl_Position = Project(world, depth);",
    );
    let fragment = include_str!("../src/shader/reference/genericparticle.frag");
    let fragment = replace(
        fragment,
        "gl_FragColor = vec4(color.rgb * g_Overbright, color.a);",
        "color.rgb *= g_Overbright;\n#if SOFTBLENDING\ncolor.a *= 0.5;\n#endif\ngl_FragColor = color;",
    );
    [vertex, fragment]
}

fn updated_engine() -> Fixture {
    let fixture = Fixture::new();
    let [vertex, fragment] = particle_stages();
    for (name, source) in [
        ("engine_update.h", LIBRARY),
        ("genericimage2.vert", IMAGE_VERTEX),
        ("genericimage2.frag", IMAGE_FRAGMENT),
        ("genericparticle.vert", &vertex),
        ("genericparticle.frag", &fragment),
    ] {
        fixture.write(&format!("shaders/{name}"), source.as_bytes());
    }
    fixture.scene(json!([
        {"image": "models/base.json", "origin": "100 100 0", "size": "10 10"},
        {"particle": "particles/root.json", "origin": "100 100 0"},
    ]));
    fixture
}

fn load(fixture: &Fixture) -> Result<Scene, ContentError> {
    load_with(fixture, &shader_host::InProcess)
}

fn load_with(
    fixture: &Fixture,
    host: &(dyn ShaderCompileHost + Sync),
) -> Result<Scene, ContentError> {
    let metadata = wlr_content::load_project(&fixture.0).unwrap();
    let options = SceneLoadOptions {
        shader_host: host,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
    };
    wlr_content::load_scene_with_options(&fixture.0, None, &metadata, &options)
}

#[test]
fn rewritten_shaders_with_the_same_math_keep_the_native_paths() {
    let fixture = updated_engine();
    // A trail requires the spelled-out material state.
    fixture.write(
        "materials/original.json",
        br#"{"passes":[{"shader":"genericparticle","blending":"additive","textures":["original"],"cullmode":"nocull","depthtest":"disabled","depthwrite":"disabled"}]}"#,
    );
    let mut trail = node();
    trail["renderer"] = json!([{"name": "spritetrail"}]);
    for system in [node(), trail] {
        fixture.node("root", &system);
        let scene = load(&fixture).unwrap();
        assert!(matches!(scene.images[0].source, ImageSource::Texture(_)));
        assert_eq!(scene.particles.len(), 1);
    }
}

#[test]
fn image_shader_with_other_math_is_drawn_by_its_own_source() {
    let fixture = updated_engine();
    let changed = IMAGE_FRAGMENT.replace("color.a *= g_UserAlpha", "color.a *= 0.5 * g_UserAlpha");
    assert_ne!(changed, IMAGE_FRAGMENT);
    fixture.write("shaders/genericimage2.frag", changed.as_bytes());
    let scene = load(&fixture).unwrap();
    assert!(matches!(
        scene.images[0].source,
        ImageSource::AuthoredBase(_)
    ));
}

#[test]
fn particle_shader_with_other_math_is_refused_with_the_difference() {
    let fixture = updated_engine();
    fixture.write(
        "shaders/engine_update.h",
        LIBRARY
            .replace("position, 1.0", "position * 2.0, 1.0")
            .as_bytes(),
    );
    // Only the particle reaches the changed helper in this scene.
    fixture.scene(json!([{"particle": "particles/root.json", "origin": "100 100 0"}]));
    let error = load(&fixture).unwrap_err();
    assert!(matches!(error, ContentError::Unsupported { .. }));
    assert!(error.to_string().contains("position.x"), "{error}");
}

#[test]
fn native_comparisons_run_ahead_on_the_prefetch_pool() {
    let fixture = updated_engine();
    // A constant zero-alpha solid compares its flat shader after compiling it;
    // that Compile holds the loader until the pool has run every comparison.
    let reference = |stage| match stage {
        "vert" => include_str!("../src/shader/reference/flat.vert"),
        _ => include_str!("../src/shader/reference/flat.frag"),
    };
    for stage in ["vert", "frag"] {
        let rewritten = format!("// engine update\n{}", reference(stage));
        fixture.write(&format!("shaders/flat.{stage}"), rewritten.as_bytes());
    }
    fixture.write(
        "models/solid.json",
        br#"{"material":"materials/solid.json","solidlayer":true}"#,
    );
    fixture.write(
        "materials/solid.json",
        br#"{"passes":[{"shader":"flat","blending":"translucent"}]}"#,
    );
    // Other image math keeps the image comparison from settling on the sources.
    let changed = IMAGE_FRAGMENT.replace("color.a *= g_UserAlpha", "color.a *= 0.5 * g_UserAlpha");
    fixture.write("shaders/genericimage2.frag", changed.as_bytes());
    // A trail requires the spelled-out material state.
    fixture.write(
        "materials/original.json",
        br#"{"passes":[{"shader":"genericparticle","blending":"additive","textures":["original"],"cullmode":"nocull","depthtest":"disabled","depthwrite":"disabled"}]}"#,
    );
    let mut root = node();
    root["children"] = json!([{"particle": "particles/trail.json"}]);
    let mut trail = node();
    trail["renderer"] = json!([{"name": "spritetrail"}]);
    fixture.node("root", &root);
    fixture.node("trail", &trail);
    fixture.scene(json!([
        {"image": "models/solid.json", "origin": "50 50 0", "size": "10 10", "alpha": 0},
        {"image": "models/base.json", "origin": "100 100 0", "size": "10 10"},
        {"particle": "particles/root.json", "origin": "100 100 0"},
    ]));
    shader_host::assert_compares_prefetched(
        |host| load_with(&fixture, host),
        &[
            "shaders/flat ",
            "shaders/genericimage2 ",
            "shaders/genericparticle TEX0FORMAT",
            "shaders/genericparticle TEX0FORMAT,THICKFORMAT,TRAILRENDERER",
        ],
    );
}
