//! Original CPU programs exercise the production compiler without GPU/desktop inputs.
use std::collections::BTreeMap;
use wlr_content::shader::{compiler, frontend, model::*};

fn source() -> SourceProgram {
    SourceProgram{label:"original-copper".into(),
        vertex:"attribute vec3 position; varying vec2 uv; void main(){gl_Position=vec4(position,1.0);uv=position.xy;}".into(),
        fragment:"varying vec2 uv; uniform float gain; // {\"material\":\"exact_gain\",\"default\":0.3}\nvoid main(){gl_FragColor=vec4(uv,gain,1.0);}".into(),
        material_constants:BTreeMap::new(),override_constants:BTreeMap::new(),material_combos:BTreeMap::new(),override_combos:BTreeMap::new(),material_textures:BTreeMap::new(),override_textures:BTreeMap::new(),closure:Vec::new(),scripted_constants:Default::default()}
}

#[test]
fn renamed_and_modified_original_programs_compile_without_identity_registry() {
    let mut source = source();
    source
        .material_constants
        .insert("exact_gain".into(), serde_json::json!(0.4));
    source
        .override_constants
        .insert("exact_gain".into(), serde_json::json!(0.7));
    let pipeline = frontend::prepare(&source).unwrap();
    assert_eq!(
        pipeline.uniform_blocks[0].fields[0].value,
        Some(ConstantValue::Float(0.7))
    );
    let compiled = compiler::compile(&pipeline, CompilerRoute::NagaGlsl).unwrap();
    compiler::admit_gpu(&compiled).unwrap();
    source.label = "unseen renamed material".into();
    assert_eq!(
        frontend::prepare(&source).unwrap().source_sha256,
        pipeline.source_sha256
    );
    source.fragment = source
        .fragment
        .replace("vec4(uv,gain,1.0)", "vec4(uv*0.5,gain,1.0)");
    let changed = frontend::prepare(&source).unwrap();
    assert_ne!(changed.source_sha256, pipeline.source_sha256);
    assert_ne!(
        compiler::compile(&changed, CompilerRoute::NagaGlsl)
            .unwrap()
            .fragment
            .wgsl,
        compiled.fragment.wgsl
    );
    source
        .override_constants
        .insert("gain".into(), serde_json::json!(0.8));
    assert_eq!(
        frontend::prepare(&source).unwrap_err().feature,
        "unbound_constant"
    );
}
