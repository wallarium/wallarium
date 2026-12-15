use std::collections::BTreeMap;

use super::compare;
use crate::shader::model::SourceProgram;

const VERTEX: &str = "
uniform mat4 g_ModelViewProjectionMatrix;
attribute vec3 a_Position;
attribute vec2 a_TexCoord;
varying vec2 v_TexCoord;
varying vec3 v_Screen;
void main() {
    gl_Position = mul(vec4(a_Position, 1.0), g_ModelViewProjectionMatrix);
    v_TexCoord = a_TexCoord;
    v_Screen = gl_Position.xyw;
}
";
const FRAGMENT: &str = "
uniform sampler2D g_Texture0;
uniform float g_Gain; // {\"material\":\"gain\",\"default\":1.0}
varying vec2 v_TexCoord;
varying vec3 v_Screen;
void main() {
    vec4 color = texSample2D(g_Texture0, v_TexCoord + v_Screen.xy / v_Screen.z);
    color.rgb *= g_Gain;
    gl_FragColor = color;
}
";
/// The same computation after a typical engine refactor: helpers with out and
/// inout parameters, a wider varying, a constant format switch and new combos.
const REFACTORED_VERTEX: &str = "
uniform mat4 g_ModelViewProjectionMatrix;
attribute vec3 a_Position;
attribute vec2 a_TexCoord;
varying vec4 v_Screen;
varying vec2 v_TexCoord;
#if DEPTHOFFSET
uniform float g_Offset;
#endif
vec4 Project(vec3 position, out vec4 unused)
{
    vec4 projected = mul(vec4(position, 1.0), g_ModelViewProjectionMatrix);
    unused = projected;
#if DEPTHOFFSET
    projected.z += g_Offset;
#endif
    return projected;
}
void main() {
    vec4 unused;
    gl_Position = Project(a_Position, unused);
    v_Screen = gl_Position;
    v_TexCoord.xy = a_TexCoord.xy;
}
";
const REFACTORED_FRAGMENT: &str = "
// [COMBO] {\"material\":\"soft\",\"combo\":\"SOFT\",\"default\":0}
uniform sampler2D g_Texture0;
uniform float g_Gain; // {\"material\":\"gain\",\"default\":1.0,\"range\":[0,5]}
varying vec4 v_Screen;
varying vec2 v_TexCoord;
vec4 Convert(const int format, vec4 texel)
{
    if (format == 8 || format == 10)
        return texel.rrrg;
    if (format == 9)
        return vec4(1, 1, 1, texel.r);
    return texel;
}
void Finish(inout vec4 color)
{
#if SOFT
    color.a *= 0.5;
#endif
}
void main() {
    /* sampled once */
    vec4 color = Convert(0, texSample2D(g_Texture0, v_Screen.xy / v_Screen.w + v_TexCoord));
    gl_FragColor = vec4(g_Gain * color.rgb, color.a);
    Finish(gl_FragColor);
}
";

fn program(vertex: &str, fragment: &str, combos: &[(&str, i32)]) -> SourceProgram {
    SourceProgram {
        label: "fixture".into(),
        vertex: vertex.into(),
        fragment: fragment.into(),
        material_constants: BTreeMap::new(),
        override_constants: BTreeMap::new(),
        material_combos: combos
            .iter()
            .map(|&(name, value)| (name.into(), value))
            .collect(),
        override_combos: BTreeMap::new(),
        material_textures: BTreeMap::from([(0, "albedo".into())]),
        override_textures: BTreeMap::new(),
        closure: Vec::new(),
        scripted_constants: Default::default(),
    }
}

fn difference(vertex: &str, fragment: &str, combos: &[(&str, i32)]) -> Option<String> {
    compare(
        &program(vertex, fragment, combos),
        &program(VERTEX, FRAGMENT, combos),
    )
    .err()
    .map(|error| error.to_string())
}

fn assert_differs(vertex: &str, fragment: &str, combos: &[(&str, i32)], output: &str) {
    let difference = difference(vertex, fragment, combos).expect("the programs differ");
    assert!(difference.contains(output), "{difference}");
}

#[test]
fn refactored_source_computes_the_same_outputs() {
    assert_eq!(
        difference(REFACTORED_VERTEX, REFACTORED_FRAGMENT, &[]),
        None
    );
}

#[test]
fn selected_combo_that_changes_an_output_is_a_difference() {
    let (vertex, fragment) = (REFACTORED_VERTEX, REFACTORED_FRAGMENT);
    assert_differs(vertex, fragment, &[("SOFT", 1)], "color.w");
    assert_differs(vertex, fragment, &[("DEPTHOFFSET", 1)], "position.z");
}

#[test]
fn changed_computation_is_a_difference() {
    for (from, to, output) in [
        (
            "color.rgb *= g_Gain",
            "color.rgb *= g_Gain * g_Gain",
            "color.x",
        ),
        (
            "v_Screen.xy / v_Screen.z",
            "v_Screen.yx / v_Screen.z",
            "color.x",
        ),
        (
            "gl_FragColor = color;",
            "gl_FragColor = color; gl_FragColor.a = 1.0;",
            "color.w",
        ),
        ("\"default\":1.0", "\"default\":0.5", "color.x"),
        ("\"material\":\"gain\"", "\"material\":\"other\"", "color.x"),
    ] {
        assert!(FRAGMENT.contains(from));
        assert_differs(VERTEX, &FRAGMENT.replace(from, to), &[], output);
    }
    let moved = VERTEX.replace("a_Position, 1.0", "a_Position, 2.0");
    assert_differs(&moved, FRAGMENT, &[], "position.x");
}

#[test]
fn data_dependent_branch_selects_both_results() {
    let branch = |condition: &str, accept: &str, reject: &str| {
        FRAGMENT.replace(
            "gl_FragColor = color;",
            &format!("if ({condition}) {{ color.a = {accept}; }} else {{ color.a = {reject}; }} gl_FragColor = color;"),
        )
    };
    let reference = branch("color.r > 0.5", "0.25", "0.75");
    let compare = |fragment: &str| {
        compare(
            &program(VERTEX, fragment, &[]),
            &program(VERTEX, &reference, &[]),
        )
    };
    assert!(compare(&reference).is_ok());
    assert!(compare(&branch("color.r > 0.5", "0.75", "0.25")).is_err());
    assert!(compare(&branch("color.g > 0.5", "0.25", "0.75")).is_err());
}

#[test]
fn construct_outside_the_executed_subset_is_never_equal() {
    for statement in [
        "if (color.a < 0.5) discard;",
        "for (int i = 0; i < 4; i++) { color.a *= color.r; }",
    ] {
        let fragment = FRAGMENT.replace(
            "gl_FragColor = color;",
            &format!("{statement} gl_FragColor = color;"),
        );
        let same = program(VERTEX, &fragment, &[]);
        let error = compare(&same, &same).unwrap_err().to_string();
        assert!(error.contains("unproven"), "{error}");
    }
}
