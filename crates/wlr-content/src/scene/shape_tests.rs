use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::json;

use super::{NO_DIRECT_DRAW, POINT_KEYS, Value, direct_draw_quad};
use crate::shader::model::{CompileRequest, CompileResponse, ConstantValue};
use crate::shader::worker::{ShaderCompileHost, ShaderHostError, serve};
use crate::{BlendMode, ContentError, ImageEffect, PassContext, SceneDraw, SceneLoadOptions};

const WARRIOR_POINTS: [[f32; 2]; 4] = [
    [0.05137, 0.17668],
    [0.70932, 0.17668],
    [1.53073, 0.94022],
    [0.24300, 1.07460],
];

fn near(actual: [f32; 2], expected: [f32; 2], tolerance: f32) {
    for (actual, expected) in actual.into_iter().zip(expected) {
        assert!(
            (actual - expected).abs() < tolerance,
            "{actual} vs {expected}"
        );
    }
}

#[test]
fn warrior_quad_expands_around_the_original_center() {
    let quad = direct_draw_quad(WARRIOR_POINTS, 1440).unwrap();
    near(
        quad.size.map(|size| size / (2.0 * 1440.0)),
        [1.03073, 0.57460],
        1e-6,
    );
    near(quad.size, [2968.5024, 1654.848], 0.001);
    let expected = [
        [0.2823727, 0.2186565],
        [0.6015397, 0.2186565],
        [1.0, 0.8830665],
        [0.3753311, 1.0],
    ];
    assert_eq!(quad.mesh.uv.len(), 4);
    assert_eq!(quad.mesh.local.len(), 4);
    for ((&uv, &local), [x, y]) in quad.mesh.uv.iter().zip(&quad.mesh.local).zip(expected) {
        near(uv, [x, y], 1e-6);
        near(local, [x - 0.5, 0.5 - y], 1e-6);
    }
    assert_eq!(quad.mesh.indices, [0, 2, 1, 0, 3, 2]);
}

#[test]
fn an_in_bounds_quad_keeps_its_authored_coordinates() {
    let points = [[0.1, 0.2], [0.8, 0.3], [0.9, 0.7], [0.3, 0.9]];
    let quad = direct_draw_quad(points, 1440).unwrap();
    assert_eq!(quad.size.map(|size| size / 2880.0), [0.5; 2]);
    assert_eq!(quad.mesh.uv, points);
    assert_eq!(quad.mesh.local, points.map(|[x, y]| [x - 0.5, 0.5 - y]));
    assert_eq!(quad.mesh.indices, [0, 2, 1, 0, 3, 2]);
}

/// Column-major squareToQuad from common_perspective.h, normalized at m[2][2].
fn square_to_quad(points: [[f32; 2]; 4]) -> [[f64; 3]; 3] {
    let [[x0, y0], [x1, y1], [x3, y3], [x2, y2]] = points.map(|point| point.map(f64::from));
    let (dx1, dy1) = (x1 - x3, y1 - y3);
    let (dx2, dy2) = (x2 - x3, y2 - y3);
    let det = dx1 * dy2 - dx2 * dy1;
    let (sumx, sumy) = (x0 - x1 + x3 - x2, y0 - y1 + y3 - y2);
    let columns = if det == 0.0 || (sumx == 0.0 && sumy == 0.0) {
        [[x1 - x0, y1 - y0, 0.0], [x3 - x1, y3 - y1, 0.0]]
    } else {
        let g = (sumx * dy2 - dx2 * sumy) / det;
        let h = (dx1 * sumy - sumx * dy1) / det;
        [
            [x1 - x0 + g * x1, y1 - y0 + g * y1, g],
            [x2 - x0 + h * x2, y2 - y0 + h * y2, h],
        ]
    };
    [columns[0], columns[1], [x0, y0, 1.0]]
}

fn inverse_apply([a, b, c]: [[f64; 3]; 3], uv: [f64; 3]) -> [f64; 3] {
    let cross = |[ax, ay, az]: [f64; 3], [bx, by, bz]: [f64; 3]| {
        [ay * bz - az * by, az * bx - ax * bz, ax * by - ay * bx]
    };
    let dot = |a: [f64; 3], b: [f64; 3]| a.into_iter().zip(b).map(|(a, b)| a * b).sum::<f64>();
    let det = dot(a, cross(b, c));
    [
        dot(uv, cross(b, c)) / det,
        dot(uv, cross(c, a)) / det,
        dot(uv, cross(a, b)) / det,
    ]
}

#[test]
fn remapping_preserves_the_homogeneous_shader_coordinates() {
    let quad = direct_draw_quad(WARRIOR_POINTS, 1440).unwrap();
    let original = square_to_quad(WARRIOR_POINTS);
    let remapped = square_to_quad(quad.mesh.uv.try_into().unwrap());
    let [sx, sy] = quad.size.map(|size| f64::from(size) / 1440.0);
    for [u, v] in [[0.16, 0.25], [0.50, 0.50], [0.8, 0.6], [0.4, 0.95]] {
        let p = inverse_apply(original, [u, v, 1.0]);
        let q = inverse_apply(remapped, [0.5 + (u - 0.5) / sx, 0.5 + (v - 0.5) / sy, 1.0]);
        for (p, q) in p.into_iter().zip(q) {
            assert!((p - q).abs() < 2e-6, "UV {u}, {v}: {p} vs {q}");
        }
    }
}

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-shape-quad-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        std::fs::create_dir_all(root.join("shaders")).unwrap();
        let fixture = Self(root);
        fixture.write(
            "project.json",
            br#"{"title":"Shape quad fixture","type":"scene","file":"scene.json"}"#,
        );
        fixture.write(
            "effect.json",
            br#"{"passes":[{"material":"material.json"}]}"#,
        );
        fixture.write(
            "material.json",
            br#"{"passes":[{"shader":"shape_test","blending":"normal","combos":{"DIRECTDRAW":1}}]}"#,
        );
        fixture.write(
            "shaders/shape_test.vert",
            br#"
attribute vec3 a_Position;
attribute vec2 a_TexCoord;
uniform mat4 g_ModelViewProjectionMatrix;
uniform vec2 g_Point0; // {"material":"point0","require":{"DIRECTDRAW":0}}
uniform vec2 g_Point1; // {"material":"point1","require":{"DIRECTDRAW":0}}
uniform vec2 g_Point2; // {"material":"point2","require":{"DIRECTDRAW":0}}
uniform vec2 g_Point3; // {"material":"point3","require":{"DIRECTDRAW":0}}
varying vec3 v_Warp;
void main() {
    mat3 xform = mat3(vec3(g_Point1 - g_Point0, 0.0),
                      vec3(g_Point3 - g_Point0, 0.0), vec3(g_Point2, 1.0));
    v_Warp = mul(vec3(a_TexCoord, 1.0), inverse(xform));
    gl_Position = mul(vec4(a_Position, 1.0), g_ModelViewProjectionMatrix);
}
"#,
        );
        fixture.write(
            "shaders/shape_test.frag",
            b"varying vec3 v_Warp; void main() { gl_FragColor = vec4(v_Warp, 1.0); }",
        );
        fixture
    }

    fn write(&self, name: &str, bytes: &[u8]) {
        std::fs::write(self.0.join(name), bytes).unwrap();
    }

    fn scene(&self, objects: Value) {
        let scene = json!({
            "general": {"orthogonalprojection": {"width": 3440, "height": 1440}, "cameraparallax": true},
            "objects": objects,
        });
        self.write("scene.json", &serde_json::to_vec(&scene).unwrap());
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct InProcess;

impl ShaderCompileHost for InProcess {
    fn transact(
        &self,
        request: &CompileRequest,
        _: Instant,
        _: &dyn Fn() -> bool,
    ) -> Result<CompileResponse, ShaderHostError> {
        // The fixture owns all shader sources. Exercise the pure worker step and
        // its request format without starting a child process.
        let bytes = serde_json::to_vec(request).unwrap();
        Ok(serve(serde_json::from_slice(&bytes).unwrap()))
    }
}

fn warrior_object() -> Value {
    json!({
        "id": 19, "shape": "quad", "origin": "1110.81311 974.77386 0.00000",
        "scale": "1.28848 1.69209 1.28848", "angles": "0 0 0.25",
        "color": "0.25 0.5 0.75", "alpha": 0.5, "parallaxDepth": "0.2 0.4",
        "effects": [{"file": "effect.json", "id": 20, "visible": true, "passes": [{
            "id": 21, "combos": {"directdraw": 1},
            "constantshadervalues": {
                "point0": "0.05137 0.17668", "point1": "0.70932 0.17668",
                "point2": "1.53073 0.94022", "point3": "0.24300 1.07460"
            }
        }]}],
    })
}

#[test]
fn property_animation_directdraw_material_point_warns_once() {
    let fixture = Fixture::new();
    fixture.write(
        "material.json",
        br#"{"passes":[{"shader":"shape_test","blending":"normal","combos":{"DIRECTDRAW":1},
            "constantshadervalues":{"point0":{"value":"0.05137 0.17668","animation":{}}}}]}"#,
    );
    let mut object = warrior_object();
    object["effects"][0]["passes"][0]["constantshadervalues"]
        .as_object_mut()
        .unwrap()
        .remove("point0");
    fixture.scene(json!([object]));
    let project = crate::load_project(&fixture.0).unwrap();
    let options = SceneLoadOptions {
        shader_host: &InProcess,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
    };
    let (scene, warnings) = crate::collect_warnings(|| {
        crate::load_scene_with_options(&fixture.0, None, &project, &options).unwrap()
    });
    assert_eq!(scene.property_animation_count(), 0);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].message.contains("constantshadervalues.point0"));
}

#[test]
fn loads_a_shape_quad_with_remapped_authored_uniforms() {
    let fixture = Fixture::new();
    fixture.scene(json!([warrior_object()]));
    let project = crate::load_project(&fixture.0).unwrap();
    let options = SceneLoadOptions {
        shader_host: &InProcess,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
    };
    let scene = crate::load_scene_with_options(&fixture.0, None, &project, &options).unwrap();
    let [image] = scene.images.as_slice() else {
        panic!("one shape layer expected")
    };
    assert_eq!(
        scene.draw_order.as_deref(),
        Some(&[SceneDraw::Image(0)][..])
    );
    assert_eq!(image.blend_mode, BlendMode::Additive);
    assert_eq!(image.color, [0.25, 0.5, 0.75, 0.5]);
    assert_eq!(image.origin, [1110.8131, 974.77386, 0.0]);
    assert_eq!(image.scale, [1.28848, 1.69209, 1.28848]);
    assert_eq!(image.angles, [0.0, 0.0, 0.25]);
    assert_eq!(image.parallax_depth, [0.2, 0.4]);
    near(image.size, [2968.5024, 1654.848], 0.001);
    assert_eq!(image.source.extent(), [1, 1]);
    assert!(image.puppet.is_none());
    let mesh = image.mesh.as_ref().unwrap();
    let [ImageEffect::AuthoredPass(pass)] = image.effects.as_slice() else {
        panic!("one authored DIRECTDRAW pass expected");
    };
    assert_eq!(pass.pipeline.combos["DIRECTDRAW"], 1);
    assert_eq!(pass.output_extent, [2969, 1655]);
    let PassContext::LocalEffect(local) = pass.context else {
        panic!("expected a local pass for the first DIRECTDRAW");
    };
    assert_eq!(local.ingress_extent, [1, 1]);
    assert!(!local.pixel_quad, "the first DIRECTDRAW uses clip space");

    let position = pass
        .pipeline
        .attributes
        .iter()
        .find(|attribute| attribute.name == "a_Position")
        .expect("linked a_Position input");
    let geometry = &pass.geometry;
    let attribute = geometry
        .attributes
        .iter()
        .find(|attribute| attribute.location == position.location)
        .expect("packed a_Position input");
    assert_eq!(attribute.components, 3);
    assert_eq!(geometry.vertex_count, 6);
    let read_float = |bytes: &[u8], offset: usize| {
        f32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
    };
    let positions: [[f32; 3]; 6] = std::array::from_fn(|vertex| {
        let offset = vertex * geometry.stride as usize + attribute.offset as usize;
        std::array::from_fn(|component| read_float(&geometry.bytes, offset + component * 4))
    });
    assert_eq!(
        positions,
        [
            [-1., 1., 0.],
            [-1., -1., 0.],
            [1., 1., 0.],
            [1., 1., 0.],
            [-1., -1., 0.],
            [1., -1., 0.],
        ],
    );

    let (binding, offset) = pass
        .pipeline
        .uniform_blocks
        .iter()
        .find_map(|block| {
            let field = block
                .fields
                .iter()
                .find(|field| field.name == "g_ModelViewProjectionMatrix")?;
            Some((block.binding, field.offset as usize))
        })
        .expect("linked DIRECTDRAW MVP");
    let bytes = &pass
        .uniforms
        .iter()
        .find(|uniform| uniform.binding == binding)
        .expect("prepared DIRECTDRAW MVP block")
        .bytes;
    let mvp: [f32; 16] = std::array::from_fn(|i| read_float(bytes, offset + i * 4));
    assert_eq!(
        mvp,
        [
            1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.
        ],
    );

    assert!(pass.source_copy.is_none());
    assert!(pass.textures.is_empty());
    for (key, point) in POINT_KEYS.into_iter().zip(&mesh.uv) {
        let field = pass
            .pipeline
            .uniform_blocks
            .iter()
            .flat_map(|block| &block.fields)
            .find(|field| field.material.as_deref() == Some(key))
            .unwrap();
        assert!(
            matches!(&field.value, Some(ConstantValue::Floats(value)) if value.as_slice() == point)
        );
    }
}

#[test]
fn subsequent_effect_keeps_its_points_and_ordinary_pass_context() {
    let fixture = Fixture::new();
    let mut object = warrior_object();
    let mut subsequent = object["effects"][0].clone();
    subsequent["id"] = json!(22);
    subsequent["passes"][0]["id"] = json!(23);
    object["effects"].as_array_mut().unwrap().push(subsequent);
    fixture.scene(json!([object]));
    let project = crate::load_project(&fixture.0).unwrap();
    let options = SceneLoadOptions {
        shader_host: &InProcess,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
    };
    let scene = crate::load_scene_with_options(&fixture.0, None, &project, &options).unwrap();
    let [_, ImageEffect::AuthoredPass(pass)] = scene.images[0].effects.as_slice() else {
        panic!("two authored effects expected");
    };
    assert_eq!(pass.context, PassContext::Effect);
    let point = pass
        .pipeline
        .uniform_blocks
        .iter()
        .flat_map(|block| &block.fields)
        .find(|field| field.material.as_deref() == Some("point2"))
        .unwrap();
    assert_eq!(
        point.value,
        Some(ConstantValue::Floats(WARRIOR_POINTS[2].to_vec()))
    );
}

#[test]
fn rejects_unsupported_shapes_and_invalid_direct_draw_inputs() {
    let fixture = Fixture::new();
    let rejected = |object, expected: &str| {
        fixture.scene(json!([object]));
        assert!(
            matches!(
                crate::load_scene(&fixture.0, None),
                Err(ContentError::Unsupported { feature, .. }) if feature == expected
            ),
            "{expected}"
        );
    };
    rejected(json!({"shape":"circle"}), "shape 'circle'");
    rejected(json!({"shape":32}), "shape '32'");
    rejected(json!({"shape":"quad"}), NO_DIRECT_DRAW);
    rejected(
        json!({"shape":"quad","effects":[{"file":"effect.json","passes":[]}]}),
        NO_DIRECT_DRAW,
    );
    let mut object = warrior_object();
    object["effects"][0]["visible"] = json!(false);
    rejected(object, NO_DIRECT_DRAW);
    let mut object = warrior_object();
    object["effects"][0]["passes"][0]["combos"]["directdraw"] = json!(0);
    rejected(object, NO_DIRECT_DRAW);
    let mut object = warrior_object();
    object["perspective"] = json!(true);
    rejected(object, "perspective image");
    let mut object = warrior_object();
    object["angles"] = json!("1 0 0");
    rejected(object, "3D image rotation");
    let mut object = warrior_object();
    object["effects"][0]["passes"][0]["constantshadervalues"]["point0"] =
        json!({"user":"bound","value":"0.05137 0.17668"});
    rejected(object, "bound or animated shape quad point0");
    let mut object = warrior_object();
    object["effects"][0]["passes"][0]["constantshadervalues"]
        .as_object_mut()
        .unwrap()
        .remove("point0");
    fixture.scene(json!([object]));
    assert!(matches!(
        crate::load_scene(&fixture.0, None),
        Err(ContentError::Invalid { reason, .. }) if reason == "missing shape quad point0"
    ));
    for point in [json!("1 2 3"), json!("0 inf"), json!("broken"), json!(null)] {
        let mut object = warrior_object();
        object["effects"][0]["passes"][0]["constantshadervalues"]["point0"] = point;
        fixture.scene(json!([object]));
        assert!(matches!(
            crate::load_scene(&fixture.0, None),
            Err(ContentError::Invalid { reason, .. }) if reason.contains("point0")
        ));
    }
    rejected(warrior_object(), "shape quad requires authored effects");

    fixture.write("material.json", br#"{"passes":[{"shader":"shape_test"}]}"#);
    let mut object = warrior_object();
    object["effects"][0]["passes"][0]
        .as_object_mut()
        .unwrap()
        .remove("combos");
    rejected(object, NO_DIRECT_DRAW);
}

#[test]
fn rejects_zero_area_and_oversized_quads() {
    assert_eq!(
        direct_draw_quad([[0., 0.], [1., 0.], [2., 0.], [3., 0.]], 1440).unwrap_err(),
        "shape quad has zero area",
    );
    assert_eq!(
        direct_draw_quad([[0., 0.], [100., 0.], [100., 1.], [0., 1.]], 1440).unwrap_err(),
        "image size outside limits",
    );
}

#[test]
fn an_invisible_referenced_shape_is_planned_as_an_offscreen_producer() {
    let mut producer = warrior_object();
    producer["visible"] = json!(false);
    let reader = json!({"image":"models/reader.json", "effects":[{"passes":[
        {"textures":[null, "_rt_imageLayerComposite_19_a"]}
    ]}]});
    let objects = [reader, producer];
    let input = super::planning_objects(&objects);
    let graph = super::super::graph::LayerGraph::plan(&input, &Value::Null, "scene").unwrap();
    assert!(graph.is_producer(1));
    assert!(graph.offscreen(1));
    assert_eq!(graph.sequence(), [1, 0]);
    assert!(objects[1].get("image").is_none());
}
