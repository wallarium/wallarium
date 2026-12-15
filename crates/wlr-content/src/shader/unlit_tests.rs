//! First-party typed liveness/builtin controls; no original authored shader body.
use super::*;
use crate::shader::{compiler, frontend, model::*};
const VERTEX: &str = "uniform mat4 g_ModelMatrix;uniform mat4 g_ModelViewProjectionMatrix;uniform vec4 g_Texture0Rotation;uniform vec2 g_Texture0Translation;uniform vec3 g_EyePosition;attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 uv;void main(){vec3 position=a_Position;vec3 localPos=position;vec4 worldPos=mul(vec4(localPos,1.0),g_ModelMatrix);vec3 viewDir=g_EyePosition-worldPos.xyz;uv=a_TexCoord;gl_Position=mul(vec4(localPos,1.0),g_ModelViewProjectionMatrix);}";
const FRAGMENT: &str = "// [COMBO] {\"combo\":\"LIGHTING\",\"default\":0}\nuniform mat4 g_ViewProjectionMatrix;uniform vec4 g_Color4;uniform sampler2D g_Texture0;varying vec2 uv;\n#require LightingV1\nvoid main(){\n#if LIGHTING\nPerformLighting_V1();\n#endif\ngl_FragColor=texSample2D(g_Texture0,uv)*g_Color4;}";
fn source(vertex: &str, fragment: &str) -> SourceProgram {
    SourceProgram {
        label: "a-new-unregistered-program".into(),
        vertex: vertex.into(),
        fragment: fragment.into(),
        material_constants: BTreeMap::new(),
        override_constants: BTreeMap::new(),
        material_combos: BTreeMap::new(),
        override_combos: BTreeMap::new(),
        material_textures: BTreeMap::from([(0, "firstparty".into())]),
        override_textures: BTreeMap::new(),
        closure: Vec::new(),
        scripted_constants: Default::default(),
    }
}
fn textures() -> BTreeMap<u32, PassTexture> {
    BTreeMap::from([(
        0,
        PassTexture::Asset(MaterialTexture {
            texels: crate::TexelLayout::Rgba8,
            info: crate::TextureInfo {
                storage: [2, 2],
                logical: [2, 2],
                flags: 3,
                sampling: crate::TextureSampling {
                    address: crate::TextureAddress::ClampToEdge,
                    mag: crate::TextureFilter::Nearest,
                    min: crate::TextureFilter::Nearest,
                    mip: crate::TextureFilter::Nearest,
                },
                mip_extents: vec![[2, 2]],
            },
            mips: vec![crate::MaterialLevel {
                width: 2,
                height: 2,
                bytes: vec![
                    80, 120, 160, 128, 100, 140, 180, 160, 120, 160, 200, 192, 140, 180, 220, 224,
                ],
            }],
        }),
    )])
}
fn compile(source: &SourceProgram) -> (PipelineInput, CompiledProgram) {
    let pipeline = frontend::prepare(source).unwrap();
    let policies = sampling_policies(&pipeline, &textures(), [2, 2], "unlit").unwrap();
    let program = compiler::compile_with_sampling(&pipeline, &policies).unwrap();
    compiler::admit_gpu(&program).unwrap();
    (pipeline, program)
}
fn host() -> ObjectBuiltins {
    ObjectBuiltins {
        color4: [0.5, 0.75, 0.25, 0.5],
        opacity: 0.25,
    }
}
fn uploaded(
    pipeline: &PipelineInput,
    program: &CompiledProgram,
    host: ObjectBuiltins,
) -> Result<Vec<PreparedUniform>, ContentError> {
    uniforms_with_plan(
        pipeline,
        Some(program),
        &textures(),
        [2, 2],
        PassContext::Base,
        Some(host),
        None,
        Scripted::NONE,
        "unlit",
    )
}
fn bytes<'a>(pipeline: &PipelineInput, uploads: &'a [PreparedUniform], name: &str) -> &'a [u8] {
    let (block, field) = pipeline
        .uniform_blocks
        .iter()
        .find_map(|block| {
            block
                .fields
                .iter()
                .find(|field| field.name == name)
                .map(|field| (block, field))
        })
        .unwrap();
    let upload = uploads
        .iter()
        .find(|upload| upload.binding == block.binding)
        .unwrap();
    &upload.bytes[field.offset as usize..field.offset as usize + field.ty.components() * 4]
}
#[test]
fn dead_direct_locals_release_missing_fields_without_changing_layout_or_live_color() {
    let (pipeline, program) = compile(&source(VERTEX, FRAGMENT));
    let uploads = uploaded(&pipeline, &program, host()).unwrap();
    for block in &pipeline.uniform_blocks {
        let stage = if block.stage == Stage::Vertex {
            &program.vertex
        } else {
            &program.fragment
        };
        let binding = stage
            .bindings
            .iter()
            .find(|binding| binding.binding == block.binding)
            .unwrap();
        assert_eq!(
            binding.min_size.unwrap().div_ceil(16) * 16,
            u64::from(block.byte_len)
        );
        assert_eq!(binding.members.len(), block.fields.len());
        for (field, member) in block.fields.iter().zip(&binding.members) {
            assert_eq!((&field.name, field.offset), (&member.name, member.offset));
            assert_eq!(
                member.active,
                matches!(
                    field.name.as_str(),
                    "g_Color4" | "g_ModelViewProjectionMatrix"
                )
            );
        }
    }
    for name in [
        "g_ModelMatrix",
        "g_EyePosition",
        "g_Texture0Rotation",
        "g_Texture0Translation",
        "g_ViewProjectionMatrix",
    ] {
        assert!(
            bytes(&pipeline, &uploads, name)
                .iter()
                .all(|byte| *byte == 0),
            "only proven unread bytes zero: {name}"
        );
    }
    assert_eq!(
        bytes(&pipeline, &uploads, "g_Color4"),
        [0.5f32, 0.75, 0.25, 0.5]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect::<Vec<_>>()
    );
    let mut changed_host = host();
    changed_host.opacity = 0.75;
    let other = uploaded(&pipeline, &program, changed_host).unwrap();
    assert_eq!(
        uploads.iter().map(|u| &u.bytes).collect::<Vec<_>>(),
        other.iter().map(|u| &u.bytes).collect::<Vec<_>>(),
        "unlit source does not read opacity"
    );
    let mut renamed = source(VERTEX, FRAGMENT);
    renamed.label = "different-name/new-path".into();
    assert_eq!(compile(&renamed).1.vertex.wgsl, program.vertex.wgsl);
    let modified = source(VERTEX, &FRAGMENT.replace("*g_Color4", "*g_Color4*0.5"));
    assert_ne!(compile(&modified).1.fragment.wgsl, program.fragment.wgsl);
}
#[test]
fn live_eye_matrix_alias_refuse_but_by_value_vectors_keep_exact_members() {
    let visible = VERTEX.replace(
        "gl_Position=mul(vec4(localPos,1.0),g_ModelViewProjectionMatrix);",
        "gl_Position=mul(vec4(localPos,1.0),g_ModelViewProjectionMatrix)+vec4(viewDir,0.0);",
    );
    let (pipeline, program) = compile(&source(&visible, FRAGMENT));
    assert!(
        uploaded(&pipeline, &program, host())
            .unwrap_err()
            .to_string()
            .contains("g_ModelMatrix")
    );
    let alias = VERTEX
        .replace(
            "void main()",
            "void escape(inout vec3 x){x+=vec3(1.0);} void main()",
        )
        .replace("uv=a_TexCoord;", "escape(viewDir);uv=a_TexCoord;");
    let (pipeline, program) = compile(&source(&alias, FRAGMENT));
    assert!(
        uploaded(&pipeline, &program, host()).is_err(),
        "nonescaping proof cannot remove aliased local"
    );
    let called = FRAGMENT
        .replace("void main()", "vec4 take(vec4 x){return x;} void main()")
        .replace("*g_Color4", "*take(g_Color4)");
    let (pipeline, program) = compile(&source(VERTEX, &called));
    let uploads = uploaded(&pipeline, &program, host()).unwrap();
    let expected: Vec<u8> = host()
        .color4
        .into_iter()
        .flat_map(f32::to_le_bytes)
        .collect();
    assert_eq!(bytes(&pipeline, &uploads, "g_Color4"), expected);
    assert!(
        bytes(&pipeline, &uploads, "g_ViewProjectionMatrix")
            .iter()
            .all(|&b| b == 0)
    );
    assert!(
        !program
            .fragment
            .bindings
            .iter()
            .flat_map(|b| &b.members)
            .find(|m| m.name == "g_ViewProjectionMatrix")
            .unwrap()
            .active
    );
    let copied = FRAGMENT
        .replace("void main()", "vec4 take(vec4 x){return x;} void main()")
        .replace("gl_FragColor=", "vec4 copied=g_Color4;gl_FragColor=")
        .replace("*g_Color4", "*take(copied)");
    let (pipeline, program) = compile(&source(VERTEX, &copied));
    let uploads = uploaded(&pipeline, &program, host()).unwrap();
    assert_eq!(bytes(&pipeline, &uploads, "g_Color4"), expected);
    assert!(
        bytes(&pipeline, &uploads, "g_ViewProjectionMatrix")
            .iter()
            .all(|&b| b == 0)
    );
    assert!(
        !program
            .fragment
            .bindings
            .iter()
            .flat_map(|b| &b.members)
            .find(|m| m.name == "g_ViewProjectionMatrix")
            .unwrap()
            .active
    );
}
#[test]
fn known_require_is_selected_without_stub_unknown_or_active_consumer_refuses() {
    assert!(frontend::prepare(&source(VERTEX, FRAGMENT)).is_ok());
    let mut active = source(VERTEX, FRAGMENT);
    active.override_combos.insert("LIGHTING".into(), 1);
    assert_eq!(
        frontend::prepare(&active).unwrap_err().feature,
        "require_consumer"
    );
    assert_eq!(
        frontend::prepare(&source(
            VERTEX,
            &FRAGMENT.replace("LightingV1", "UnknownModule")
        ))
        .unwrap_err()
        .feature,
        "require_capability"
    );
    let disabled = "#if 0\n#require LightingV1\n#endif\nvoid main(){gl_FragColor=vec4(1.0);}";
    let mut disabled_source = source(VERTEX, disabled);
    // This fixture fragment has no sampler: inactive explicit texture overrides
    // remain an error rather than being silently ignored by preparation.
    disabled_source.material_textures.clear();
    let prepared = frontend::prepare(&disabled_source).unwrap();
    assert!(!prepared.fragment.contains("LightingV1"));
    assert!(prepared.samplers.is_empty());
}
#[test]
fn final_field_plan_cannot_hide_active_color_or_change_layout() {
    let (pipeline, mut program) = compile(&source(VERTEX, FRAGMENT));
    let original_color = program
        .fragment
        .bindings
        .iter()
        .flat_map(|b| &b.members)
        .find(|field| field.name == "g_Color4")
        .unwrap();
    assert_eq!(original_color.emitted_name.as_deref(), Some("g_Color4_"));
    for emitted in [None, Some("different_member".into())] {
        let (_, mut changed) = compile(&source(VERTEX, FRAGMENT));
        changed
            .fragment
            .bindings
            .iter_mut()
            .flat_map(|b| &mut b.members)
            .find(|field| field.name == "g_Color4")
            .unwrap()
            .emitted_name = emitted;
        assert_eq!(
            compiler::admit_gpu(&changed).unwrap_err().feature,
            "member_identity"
        );
    }
    let (_, mut changed_type) = compile(&source(VERTEX, FRAGMENT));
    changed_type
        .fragment
        .bindings
        .iter_mut()
        .flat_map(|b| &mut b.members)
        .find(|field| field.name == "g_Color4")
        .unwrap()
        .ty = "vec3".into();
    assert_eq!(
        compiler::admit_gpu(&changed_type).unwrap_err().feature,
        "member_identity"
    );
    let field = program
        .fragment
        .bindings
        .iter_mut()
        .flat_map(|b| &mut b.members)
        .find(|f| f.name == "g_Color4")
        .unwrap();
    field.active = false;
    assert_eq!(
        compiler::admit_gpu(&program).unwrap_err().feature,
        "member_identity"
    );
    let (_, mut program) = compile(&source(VERTEX, FRAGMENT));
    program
        .fragment
        .bindings
        .iter_mut()
        .flat_map(|b| &mut b.members)
        .find(|f| f.name == "g_Color4")
        .unwrap()
        .offset += 4;
    assert!(compiler::admit_gpu(&program).is_err());
    assert!(uploaded(&pipeline, &program, host()).is_err());
    let old: ReflectedMember =
        serde_json::from_str(r#"{"name":"field","ty":"vec4","offset":0}"#).unwrap();
    assert!(
        old.active,
        "missing schema field is conservative, never an authorization to zero"
    );
    assert!(
        old.emitted_name.is_none(),
        "old name metadata never guesses a backend rewrite"
    );
}
#[test]
fn color4_and_opacity_are_independent_host_values() {
    let fragment = "uniform sampler2D g_Texture0;uniform vec4 g_Color4;uniform float g_Alpha;varying vec2 uv;void main(){gl_FragColor=texSample2D(g_Texture0,uv)*g_Color4*g_Alpha;}";
    let (pipeline, program) = compile(&source(VERTEX, fragment));
    let uploads = uploaded(&pipeline, &program, host()).unwrap();
    assert_eq!(bytes(&pipeline, &uploads, "g_Alpha"), 0.25f32.to_le_bytes());
    assert_eq!(
        bytes(&pipeline, &uploads, "g_Color4")[12..16],
        0.5f32.to_le_bytes()
    );
}

/// Independent byte arithmetic, fixed by f59f26c8 before any GPU observation.
/// This does not use a production shader, packing, or compositing helper.
#[test]
fn preregistered_color_and_composite_literals_distinguish_wrong_alpha_policies() {
    const SOURCE: [[u8; 4]; 4] = [
        [80, 120, 160, 128],
        [100, 140, 180, 160],
        [120, 160, 200, 192],
        [140, 180, 220, 224],
    ];
    const RAW: [[u8; 4]; 4] = [
        [40, 90, 40, 64],
        [50, 105, 45, 80],
        [60, 120, 50, 96],
        [70, 135, 55, 112],
    ];
    const FINAL: [[u8; 4]; 4] = [
        [34, 71, 82, 255],
        [38, 77, 80, 255],
        [43, 85, 79, 255],
        [49, 95, 78, 255],
    ];
    const DOUBLE_OPACITY: [[u8; 4]; 4] = [
        [33, 66, 92, 255],
        [33, 67, 92, 255],
        [35, 69, 92, 255],
        [36, 72, 91, 255],
    ];
    const WRONG_COLOR_W: [u8; 4] = [32, 40, 48, 56];
    fn quantize(value: f64) -> u8 {
        value.clamp(0., 255.).round() as u8
    }
    let actual_raw: [[u8; 4]; 4] = SOURCE.map(|pixel| {
        std::array::from_fn(|channel| {
            quantize(f64::from(pixel[channel]) * [0.5, 0.75, 0.25, 0.5][channel])
        })
    });
    assert_eq!(actual_raw, RAW);
    let actual_final: [[u8; 4]; 4] = RAW.map(|pixel| {
        std::array::from_fn(|channel| {
            if channel == 3 {
                255
            } else {
                let alpha = f64::from(pixel[3]) / 255.;
                quantize(
                    f64::from(pixel[channel]) * alpha
                        + f64::from([32, 64, 96][channel]) * (1. - alpha),
                )
            }
        })
    });
    assert_eq!(actual_final, FINAL);
    assert_eq!(
        SOURCE.map(|pixel| quantize(f64::from(pixel[3]) * 0.25)),
        WRONG_COLOR_W
    );
    let doubled: [[u8; 4]; 4] = RAW.map(|pixel| {
        std::array::from_fn(|channel| {
            if channel == 3 {
                255
            } else {
                let alpha = f64::from(pixel[3]) / 255. * 0.25;
                quantize(
                    f64::from(pixel[channel]) * alpha
                        + f64::from([32, 64, 96][channel]) * (1. - alpha),
                )
            }
        })
    });
    assert_eq!(doubled, DOUBLE_OPACITY);
    assert!(
        RAW.iter()
            .zip(WRONG_COLOR_W)
            .all(|(pixel, wrong)| pixel[3].abs_diff(wrong) >= 32)
    );
    assert!(
        FINAL
            .iter()
            .zip(DOUBLE_OPACITY)
            .any(|(pixel, wrong)| pixel.iter().zip(wrong).any(|(&a, b)| a.abs_diff(b) >= 8))
    );
    assert_eq!(
        SOURCE.map(|p| quantize(f64::from(p[3]) * 0.5 * 0.25)),
        [16, 20, 24, 28]
    );
    assert_eq!(
        SOURCE.map(|p| quantize(f64::from(p[3]) * 0.5 * 0.75)),
        [48, 60, 72, 84]
    );
}

#[test]
fn scalar_uniform_natural_span_keeps_original_std140_upload_padding_and_live_clock() {
    let fragment = "uniform float g_Time; void main(){gl_FragColor=vec4(g_Time,0.0,0.0,1.0);}";
    let mut scalar_source = source(VERTEX, fragment);
    scalar_source.material_textures.clear();
    let pipeline = frontend::prepare(&scalar_source).unwrap();
    let policies = sampling_policies(&pipeline, &BTreeMap::new(), [2, 2], "unlit").unwrap();
    assert!(policies.is_empty());
    let program = compiler::compile_with_sampling(&pipeline, &policies).unwrap();
    compiler::admit_gpu(&program).unwrap();
    let uploads = uploaded(&pipeline, &program, host()).unwrap();
    let block = pipeline
        .uniform_blocks
        .iter()
        .find(|block| block.stage == Stage::Fragment)
        .unwrap();
    assert_eq!(block.byte_len, 16);
    let upload = uploads.iter().find(|u| u.binding == block.binding).unwrap();
    assert_eq!(upload.bytes.len(), 16);
    assert_eq!(upload.time_offsets, [0]);
    assert!(upload.bytes.iter().all(|byte| *byte == 0));
}

#[test]
fn unread_authored_values_still_validate_and_keep_their_bytes() {
    let (mut pipeline, program) = compile(&source(VERTEX, FRAGMENT));
    let field = pipeline
        .uniform_blocks
        .iter_mut()
        .flat_map(|block| &mut block.fields)
        .find(|field| field.name == "g_EyePosition")
        .unwrap();
    field.value = Some(ConstantValue::Float(0.5));
    assert!(
        uploaded(&pipeline, &program, host())
            .unwrap_err()
            .to_string()
            .contains("uniform_value_type")
    );
    pipeline
        .uniform_blocks
        .iter_mut()
        .flat_map(|block| &mut block.fields)
        .find(|field| field.name == "g_EyePosition")
        .unwrap()
        .value = Some(ConstantValue::Floats(vec![0.25, 0.5, 0.75]));
    let uploads = uploaded(&pipeline, &program, host()).unwrap();
    assert_eq!(
        bytes(&pipeline, &uploads, "g_EyePosition"),
        [0.25f32, 0.5, 0.75]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect::<Vec<_>>()
    );
}

#[test]
fn producer_only_outputs_are_valid_but_consumed_inputs_and_inactive_assets_stay_strict() {
    let vertex = "varying vec2 extra;void main(){extra=vec2(0.25);gl_Position=vec4(0.0);}";
    let fragment = "void main(){gl_FragColor=vec4(1.0);}";
    let mut input = source(vertex, fragment);
    input.material_textures.clear();
    let pipeline = frontend::prepare(&input).unwrap();
    assert_eq!(pipeline.varyings.len(), 1);
    let program = compiler::compile_with_sampling(&pipeline, &[]).unwrap();
    compiler::admit_gpu(&program).unwrap();
    let mut missing = source(
        "void main(){gl_Position=vec4(0.0);}",
        "varying vec2 missing;void main(){gl_FragColor=vec4(missing,0.0,1.0);}",
    );
    missing.material_textures.clear();
    assert_eq!(
        frontend::prepare(&missing).unwrap_err().feature,
        "linked_varyings"
    );
    let mut mismatch = source(
        vertex,
        "varying vec3 extra;void main(){gl_FragColor=vec4(extra,1.0);}",
    );
    mismatch.material_textures.clear();
    assert_eq!(
        frontend::prepare(&mismatch).unwrap_err().feature,
        "linked_varying_type"
    );
    let inactive = source(vertex, fragment);
    assert_eq!(
        frontend::prepare(&inactive).unwrap_err().feature,
        "inactive_texture_slot"
    );
}

// Compare the typed handoff after erasing debug names only.
fn legacy_typed_flow(stage: &CompiledStage) -> String {
    fn erase_names(function: &mut naga::Function) {
        for (_, local) in function.local_variables.iter_mut() {
            local.name = None;
        }
        function.named_expressions.clear();
    }
    let mut module = naga::front::wgsl::parse_str(&stage.wgsl).unwrap();
    for (_, constant) in module.constants.iter_mut() {
        constant.name = None;
    }
    for (_, function) in module.functions.iter_mut() {
        erase_names(function);
    }
    for entry in &mut module.entry_points {
        erase_names(&mut entry.function);
    }
    let info = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    )
    .validate(&module)
    .unwrap();
    naga::back::wgsl::write_string(
        &module,
        &info,
        naga::back::wgsl::WriterFlags::EXPLICIT_TYPES,
    )
    .unwrap()
}

#[test]
fn legacy_local_sample_preserves_typed_reads_writes_and_shadowing() {
    let fragment = "uniform sampler2D g_Texture0;varying vec2 uv;void main(){vec4 sample=texSample2D(g_Texture0,uv);sample.rgb*=0.5;{vec4 sample=vec4(0.25);sample.a+=0.125;}gl_FragColor=sample;}";
    let (_, actual) = compile(&source(VERTEX, fragment));
    let twin_source = "uniform sampler2D g_Texture0;varying vec2 uv;void main(){vec4 color=texSample2D(g_Texture0,uv);color.rgb*=0.5;{vec4 color=vec4(0.25);color.a+=0.125;}gl_FragColor=color;}";
    let (_, twin) = compile(&source(VERTEX, twin_source));
    assert_eq!(
        legacy_typed_flow(&actual.fragment),
        legacy_typed_flow(&twin.fragment)
    );
    let changed = fragment.replace("sample.rgb*=0.5", "sample.rgb*=0.75");
    assert_ne!(
        legacy_typed_flow(&actual.fragment),
        legacy_typed_flow(&compile(&source(VERTEX, &changed)).1.fragment)
    );
}

#[test]
fn legacy_local_macro_expansion_and_declarators_preserve_typed_flow() {
    let fragment = "#define LOCAL sample\n#define EXISTING existingColor\nuniform sampler2D g_Texture0;varying vec2 uv;void main(){const float gain=0.5;vec4 EXISTING=vec4(0.125);vec4 LOCAL[2];vec4 other=vec4(gain);LOCAL[0]=texSample2D(g_Texture0,uv);LOCAL[1]=other;for(int flat=0;flat<2;flat++){LOCAL[flat]+=EXISTING;}gl_FragColor=LOCAL[0]+LOCAL[1];}";
    let twin = "uniform sampler2D g_Texture0;varying vec2 uv;void main(){const float gain=0.5;vec4 existingColor=vec4(0.125);vec4 colors[2];vec4 other=vec4(gain);colors[0]=texSample2D(g_Texture0,uv);colors[1]=other;for(int index=0;index<2;index++){colors[index]+=existingColor;}gl_FragColor=colors[0]+colors[1];}";
    // Pinned Naga rejects a mixed array/scalar comma declaration in both
    // namespaced and safe-name inputs (InvalidStoreTypes). Keep array and
    // scalar declarations separate; const/comma coverage is a separate control.
    let (pipeline, actual) = compile(&source(VERTEX, fragment));
    assert!(pipeline.fragment.contains("existingColor"));
    assert_eq!(
        legacy_typed_flow(&actual.fragment),
        legacy_typed_flow(&compile(&source(VERTEX, twin)).1.fragment)
    );
}

#[test]
fn legacy_qualifier_coexists_with_local_and_unsupported_scopes_are_precise() {
    let mut qualified = source(
        "sample out vec2 uv;void main(){float sample=0.5;uv=vec2(sample);gl_Position=vec4(0.0);}",
        "sample in vec2 uv;void main(){gl_FragColor=vec4(uv,0.0,1.0);}",
    );
    qualified.material_textures.clear();
    let prepared = frontend::prepare(&qualified).unwrap();
    assert!(prepared.vertex.contains("sample out"));
    assert!(prepared.fragment.contains("sample in"));
    for fragment in [
        "float sample;void main(){gl_FragColor=vec4(sample);}",
        "float sample(float x){return x;}void main(){gl_FragColor=vec4(1.0);}",
        "float f(float sample){return sample;}void main(){gl_FragColor=vec4(1.0);}",
        "struct S{float sample;};void main(){gl_FragColor=vec4(1.0);}",
        "void main(){vec4 sample=vec4(1.0);gl_FragColor=sample.sample;}",
        "void f(){float sample=1.0;}void main(){gl_FragColor=vec4(sample);}",
        "void main(){{float sample=1.0;}gl_FragColor=vec4(sample);}",
        "struct S{float x;};void main(){float sample=1.0;{S sample;}gl_FragColor=vec4(sample);}",
        "void main(){for(int sample=0;sample<2;sample++){}gl_FragColor=vec4(sample);}",
    ] {
        let mut input = source(VERTEX, fragment);
        input.material_textures.clear();
        assert_eq!(
            frontend::prepare(&input).unwrap_err().feature,
            "legacy_identifier_scope",
            "{fragment}"
        );
    }
}

#[test]
fn legacy_const_and_comma_locals_match_safe_typed_twin() {
    let fragment = "uniform sampler2D g_Texture0;varying vec2 uv;void main(){const float sample=0.5,flat=0.25;gl_FragColor=texSample2D(g_Texture0,uv)*(sample+flat);}";
    let twin = "uniform sampler2D g_Texture0;varying vec2 uv;void main(){const float gain=0.5,bias=0.25;gl_FragColor=texSample2D(g_Texture0,uv)*(gain+bias);}";
    assert_eq!(
        legacy_typed_flow(&compile(&source(VERTEX, fragment)).1.fragment),
        legacy_typed_flow(&compile(&source(VERTEX, twin)).1.fragment)
    );
}

#[test]
fn legacy_authored_generated_namespace_stays_reserved_before_preprocessing() {
    let fragment = "#define EXISTING _we_legacy_0\nuniform sampler2D g_Texture0;varying vec2 uv;void main(){vec4 EXISTING=texSample2D(g_Texture0,uv);gl_FragColor=EXISTING;}";
    assert_eq!(
        frontend::prepare(&source(VERTEX, fragment))
            .unwrap_err()
            .feature,
        "reserved_identifier"
    );
}

// Four scattered taps per fragment, mixed by a luminance-derived weight.
const ARRAY_VERTEX: &str = "attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 taps[4];void main(){taps[0]=a_TexCoord+vec2(0.375,-0.0625);taps[1]=a_TexCoord+vec2(-0.1875,-0.3125);taps[2]=a_TexCoord+vec2(-0.4375,0.25);taps[3]=a_TexCoord+vec2(0.0625,0.4375);gl_Position=vec4(a_Position,1.0);}";
const ARRAY_LOOP_FRAGMENT: &str = "uniform sampler2D g_Texture0;varying vec2 taps[4];void main(){vec4 result=vec4(0.0);float energy=0.0;for(int i=0;i<4;++i){vec4 texel=texSample2D(g_Texture0,taps[i]);float w=dot(texel.rgb,vec3(0.25,0.5,0.25))+0.125;result+=texel*w;energy+=w;}gl_FragColor=result/energy;}";
const ARRAY_LITERAL_FRAGMENT: &str = concat!(
    "uniform sampler2D g_Texture0;varying vec2 taps[4];void main(){vec4 result=vec4(0.0);float energy=0.0;{",
    "{vec4 texel=texSample2D(g_Texture0,taps[0]);float w=dot(texel.rgb,vec3(0.25,0.5,0.25))+0.125;result+=texel*w;energy+=w;}",
    "{vec4 texel=texSample2D(g_Texture0,taps[1]);float w=dot(texel.rgb,vec3(0.25,0.5,0.25))+0.125;result+=texel*w;energy+=w;}",
    "{vec4 texel=texSample2D(g_Texture0,taps[2]);float w=dot(texel.rgb,vec3(0.25,0.5,0.25))+0.125;result+=texel*w;energy+=w;}",
    "{vec4 texel=texSample2D(g_Texture0,taps[3]);float w=dot(texel.rgb,vec3(0.25,0.5,0.25))+0.125;result+=texel*w;energy+=w;}",
    "}gl_FragColor=result/energy;}"
);

#[test]
fn varying_array_loop_matches_ordered_literal_weighted_reads_and_live_coordinates() {
    let (pipeline, actual) = compile(&source(ARRAY_VERTEX, ARRAY_LOOP_FRAGMENT));
    let (_, twin) = compile(&source(ARRAY_VERTEX, ARRAY_LITERAL_FRAGMENT));
    assert_eq!(pipeline.varyings.len(), 4);
    assert_eq!(
        legacy_typed_flow(&actual.vertex),
        legacy_typed_flow(&twin.vertex)
    );
    assert_eq!(
        legacy_typed_flow(&actual.fragment),
        legacy_typed_flow(&twin.fragment)
    );
    let changed_vertex = ARRAY_VERTEX.replace("vec2(0.0625,0.4375)", "vec2(0.1875,0.4375)");
    assert_ne!(
        legacy_typed_flow(&actual.vertex),
        legacy_typed_flow(
            &compile(&source(&changed_vertex, ARRAY_LOOP_FRAGMENT))
                .1
                .vertex
        )
    );
    let changed_value = ARRAY_LOOP_FRAGMENT.replace("texel*w", "texel*(w+0.125)");
    assert_ne!(
        legacy_typed_flow(&actual.fragment),
        legacy_typed_flow(&compile(&source(ARRAY_VERTEX, &changed_value)).1.fragment)
    );
}

#[test]
fn varying_array_loop_refuses_unproved_domain_mutation_alias_and_control_flow() {
    for fragment in [
        ARRAY_LOOP_FRAGMENT.replace("i<4", "i<5"),
        ARRAY_LOOP_FRAGMENT.replace("i<4", "i<0"),
        ARRAY_LOOP_FRAGMENT.replace("int i=0", "int i=1"),
        ARRAY_LOOP_FRAGMENT.replace("++i", "i+=1"),
        ARRAY_LOOP_FRAGMENT.replace("result+=texel", "++i;result+=texel"),
        ARRAY_LOOP_FRAGMENT.replace("result+=texel", "{int i=1;}result+=texel"),
        ARRAY_LOOP_FRAGMENT.replace("result+=texel", "escape(i);result+=texel"),
        ARRAY_LOOP_FRAGMENT.replace("result+=texel", "break;result+=texel"),
        ARRAY_LOOP_FRAGMENT.replace("result+=texel", "continue;result+=texel"),
        ARRAY_LOOP_FRAGMENT.replace("result+=texel", "for(int j=0;j<2;++j){}result+=texel"),
        ARRAY_LOOP_FRAGMENT.replace("result+=texel", "taps[i]=vec2(0.5);result+=texel"),
        ARRAY_LOOP_FRAGMENT.replace("result+=texel", "escape(taps[i]);result+=texel"),
    ] {
        let error = frontend::prepare(&source(ARRAY_VERTEX, &fragment)).unwrap_err();
        assert_eq!(
            error.feature, "interface_array_loop",
            "{fragment}: {error:?}"
        );
    }
    let dynamic = ARRAY_LITERAL_FRAGMENT.replace("taps[0]", "taps[index]");
    assert_eq!(
        frontend::prepare(&source(ARRAY_VERTEX, &dynamic))
            .unwrap_err()
            .feature,
        "dynamic_interface_array_index"
    );
    let vertex = ARRAY_VERTEX.replace(
        "taps[0]=a_TexCoord+vec2(0.375,-0.0625);",
        "for(int i=0;i<4;++i){taps[i]=a_TexCoord;}",
    );
    assert_eq!(
        frontend::prepare(&source(&vertex, ARRAY_LITERAL_FRAGMENT))
            .unwrap_err()
            .feature,
        "dynamic_interface_array_index"
    );
    let outside = ARRAY_LITERAL_FRAGMENT.replace("taps[3]", "taps[4]");
    assert_eq!(
        frontend::prepare(&source(ARRAY_VERTEX, &outside))
            .unwrap_err()
            .feature,
        "varying_index"
    );
}

#[test]
fn varying_array_loop_expansion_refuses_stage_budget_without_partial_admission() {
    let fragment = ARRAY_LOOP_FRAGMENT.replace(
        "result+=texel*w;",
        &format!("{}result+=texel*w;", "result+=vec4(0.0001);".repeat(14_000)),
    );
    assert!(
        fragment.len() < 1 << 20,
        "fixture itself fits input byte cap"
    );
    assert_eq!(
        frontend::prepare(&source(ARRAY_VERTEX, &fragment))
            .unwrap_err()
            .feature,
        "interface_array_expansion"
    );
}

#[test]
fn varying_array_loop_expansion_retains_output_delimiter_depth_bound() {
    let fragment = format!(
        "uniform sampler2D g_Texture0;varying vec2 taps[4];void main(){{vec4 result=vec4(0.0);for(int i=0;i<4;++i){{{}vec4 color=texSample2D(g_Texture0,taps[i]);result+=color;{}}}gl_FragColor=result;}}",
        "{".repeat(60),
        "}".repeat(60)
    );
    assert_eq!(
        frontend::prepare(&source(ARRAY_VERTEX, &fragment))
            .unwrap_err()
            .feature,
        "interface_array_expansion"
    );
}

#[test]
fn varying_array_loop_preserves_unrelated_unbraced_loop_computation() {
    let add_loop = |fragment: &str| {
        fragment.replace(
            "vec4 result=vec4(0.0);",
            "vec4 result=vec4(0.0);for(int j=0;j<2;++j)result+=vec4(0.01);",
        )
    };
    let fragment = add_loop(ARRAY_LOOP_FRAGMENT);
    let twin = add_loop(ARRAY_LITERAL_FRAGMENT);
    let actual = compile(&source(ARRAY_VERTEX, &fragment)).1;
    assert_eq!(
        legacy_typed_flow(&actual.fragment),
        legacy_typed_flow(&compile(&source(ARRAY_VERTEX, &twin)).1.fragment)
    );
    let changed = fragment.replace("vec4(0.01)", "vec4(0.02)");
    assert_ne!(
        legacy_typed_flow(&actual.fragment),
        legacy_typed_flow(&compile(&source(ARRAY_VERTEX, &changed)).1.fragment)
    );
    let unbraced = "uniform sampler2D g_Texture0;varying vec2 taps[4];void main(){vec4 result=vec4(0.0);for(int i=0;i<4;++i)result+=texSample2D(g_Texture0,taps[i]);gl_FragColor=result;}";
    assert_eq!(
        frontend::prepare(&source(ARRAY_VERTEX, unbraced))
            .unwrap_err()
            .feature,
        "dynamic_interface_array_index"
    );
}

// Deliberately closed interpreter for this straight-line coordinate control.
// Emit snapshots SSA loads; unsupported shader operations fail the test.
#[derive(Clone, Debug, PartialEq)]
enum CoordinateValue {
    Number(f32),
    Parts(Vec<CoordinateValue>),
    Pointer(bool, usize, Vec<usize>),
}
fn coordinate_parts(values: &[f32]) -> CoordinateValue {
    CoordinateValue::Parts(
        values
            .iter()
            .copied()
            .map(CoordinateValue::Number)
            .collect(),
    )
}
fn coordinate_zero(module: &naga::Module, ty: naga::Handle<naga::Type>) -> CoordinateValue {
    match &module.types[ty].inner {
        naga::TypeInner::Scalar(_) => CoordinateValue::Number(0.0),
        naga::TypeInner::Vector { size, .. } => coordinate_parts(&vec![0.0; *size as usize]),
        naga::TypeInner::Struct { members, .. } => CoordinateValue::Parts(
            members
                .iter()
                .map(|m| coordinate_zero(module, m.ty))
                .collect(),
        ),
        other => panic!("unsupported coordinate storage: {other:?}"),
    }
}
fn coordinate_slot<'a>(value: &'a mut CoordinateValue, path: &[usize]) -> &'a mut CoordinateValue {
    if let Some((index, rest)) = path.split_first() {
        let CoordinateValue::Parts(parts) = value else {
            panic!("coordinate path")
        };
        coordinate_slot(&mut parts[*index], rest)
    } else {
        value
    }
}
fn coordinate_binary(
    op: naga::BinaryOperator,
    left: CoordinateValue,
    right: CoordinateValue,
) -> CoordinateValue {
    use CoordinateValue::{Number, Parts};
    match (left, right) {
        (Number(a), Number(b)) => Number(match op {
            naga::BinaryOperator::Add => a + b,
            naga::BinaryOperator::Subtract => a - b,
            naga::BinaryOperator::Multiply => a * b,
            naga::BinaryOperator::Divide => a / b,
            other => panic!("unsupported coordinate binary: {other:?}"),
        }),
        (Parts(a), Parts(b)) => {
            assert_eq!(a.len(), b.len());
            Parts(
                a.into_iter()
                    .zip(b)
                    .map(|(a, b)| coordinate_binary(op, a, b))
                    .collect(),
            )
        }
        (Parts(a), b @ Number(_)) => Parts(
            a.into_iter()
                .map(|a| coordinate_binary(op, a, b.clone()))
                .collect(),
        ),
        (a @ Number(_), Parts(b)) => Parts(
            b.into_iter()
                .map(|b| coordinate_binary(op, a.clone(), b))
                .collect(),
        ),
        other => panic!("coordinate binary operands: {other:?}"),
    }
}
struct CoordinateInvocation<'a> {
    module: &'a naga::Module,
    function: &'a naga::Function,
    args: Vec<CoordinateValue>,
    locals: Vec<CoordinateValue>,
    globals: &'a mut Vec<CoordinateValue>,
    values: Vec<Option<CoordinateValue>>,
}
impl CoordinateInvocation<'_> {
    fn expression(&mut self, h: naga::Handle<naga::Expression>) -> CoordinateValue {
        if let Some(value) = &self.values[h.index()] {
            return value.clone();
        }
        use CoordinateValue::{Number, Parts, Pointer};
        use naga::Expression as E;
        // Only Emit/Call installs snapshots; pointer/literal lookups do not.
        let function = self.function;
        match &function.expressions[h] {
            E::Literal(naga::Literal::F32(n)) => Number(*n),
            E::Literal(naga::Literal::I32(n)) => Number(*n as f32),
            E::Literal(naga::Literal::U32(n)) => Number(*n as f32),
            E::Literal(naga::Literal::Bool(n)) => Number(u8::from(*n) as f32),
            E::ZeroValue(ty) => coordinate_zero(self.module, *ty),
            E::FunctionArgument(i) => self.args[*i as usize].clone(),
            E::GlobalVariable(g) => Pointer(true, g.index(), vec![]),
            E::LocalVariable(l) => Pointer(false, l.index(), vec![]),
            E::Load { pointer } => {
                let Pointer(global, index, path) = self.expression(*pointer) else {
                    panic!("load pointer")
                };
                coordinate_slot(
                    if global {
                        &mut self.globals[index]
                    } else {
                        &mut self.locals[index]
                    },
                    &path,
                )
                .clone()
            }
            E::AccessIndex { base, index } => match self.expression(*base) {
                Pointer(g, i, mut path) => {
                    path.push(*index as usize);
                    Pointer(g, i, path)
                }
                Parts(parts) => parts[*index as usize].clone(),
                other => panic!("coordinate access: {other:?}"),
            },
            E::Compose { ty, components } => {
                let values: Vec<_> = components.iter().map(|h| self.expression(*h)).collect();
                if matches!(self.module.types[*ty].inner, naga::TypeInner::Vector { .. }) {
                    Parts(
                        values
                            .into_iter()
                            .flat_map(|v| match v {
                                Parts(p) => p,
                                Number(n) => vec![Number(n)],
                                other => panic!("vector component {other:?}"),
                            })
                            .collect(),
                    )
                } else {
                    assert!(matches!(
                        self.module.types[*ty].inner,
                        naga::TypeInner::Struct { .. }
                    ));
                    Parts(values)
                }
            }
            E::Splat { size, value } => Parts(vec![self.expression(*value); *size as usize]),
            E::Swizzle {
                size,
                vector,
                pattern,
            } => {
                let Parts(parts) = self.expression(*vector) else {
                    panic!("swizzle vector")
                };
                Parts(
                    pattern[..*size as usize]
                        .iter()
                        .map(|p| parts[*p as usize].clone())
                        .collect(),
                )
            }
            E::Binary { op, left, right } => {
                let a = self.expression(*left);
                let b = self.expression(*right);
                coordinate_binary(*op, a, b)
            }
            E::Unary {
                op: naga::UnaryOperator::Negate,
                expr,
            } => coordinate_binary(
                naga::BinaryOperator::Multiply,
                self.expression(*expr),
                Number(-1.0),
            ),
            E::Math {
                fun,
                arg,
                arg1: None,
                arg2: None,
                arg3: None,
            } => {
                // Vulkan bounds sin/cos error only inside [-pi, pi]. The slack is
                // for the rounded turn count of week-long arguments.
                let trig = |value: fn(f32) -> f32, n: f32| {
                    assert!(
                        n.abs() <= std::f32::consts::PI * 1.1,
                        "{fun:?}({n}) is outside the range GPUs must evaluate"
                    );
                    value(n)
                };
                let scalar = |n: f32| match fun {
                    naga::MathFunction::Sin => trig(f32::sin, n),
                    naga::MathFunction::Cos => trig(f32::cos, n),
                    naga::MathFunction::Tan => trig(f32::tan, n),
                    naga::MathFunction::Round => n.round_ties_even(),
                    other => panic!("unsupported coordinate math {other:?}"),
                };
                let component = |value| match value {
                    Number(n) => Number(scalar(n)),
                    other => panic!("coordinate math operand {other:?}"),
                };
                match self.expression(*arg) {
                    Parts(parts) => Parts(parts.into_iter().map(component).collect()),
                    value => component(value),
                }
            }
            E::Select {
                condition,
                accept,
                reject,
            } => {
                let Number(c) = self.expression(*condition) else {
                    panic!("select condition")
                };
                self.expression(if c != 0.0 { *accept } else { *reject })
            }
            other => panic!("unsupported coordinate expression: {other:?}"),
        }
    }
    fn block(&mut self, block: &naga::Block) -> Option<CoordinateValue> {
        for statement in block {
            match statement {
                naga::Statement::Emit(range) => {
                    for h in range.clone() {
                        let value = self.expression(h);
                        self.values[h.index()] = Some(value);
                    }
                }
                naga::Statement::Store { pointer, value } => {
                    let value = self.expression(*value);
                    let CoordinateValue::Pointer(global, index, path) = self.expression(*pointer)
                    else {
                        panic!("store pointer")
                    };
                    *coordinate_slot(
                        if global {
                            &mut self.globals[index]
                        } else {
                            &mut self.locals[index]
                        },
                        &path,
                    ) = value;
                }
                naga::Statement::Call {
                    function,
                    arguments,
                    result,
                } => {
                    let args = arguments.iter().map(|a| self.expression(*a)).collect();
                    let value = coordinate_call(
                        self.module,
                        &self.module.functions[*function],
                        args,
                        self.globals,
                    );
                    if let Some(result) = result {
                        self.values[result.index()] = Some(value.expect("call result"));
                    }
                }
                naga::Statement::Block(block) => {
                    if let Some(value) = self.block(block) {
                        return Some(value);
                    }
                }
                naga::Statement::Return { value } => return value.map(|v| self.expression(v)),
                other => panic!("unsupported coordinate statement: {other:?}"),
            }
        }
        None
    }
}
fn coordinate_call(
    module: &naga::Module,
    function: &naga::Function,
    args: Vec<CoordinateValue>,
    globals: &mut Vec<CoordinateValue>,
) -> Option<CoordinateValue> {
    assert_eq!(function.arguments.len(), args.len());
    let locals = function
        .local_variables
        .iter()
        .map(|(_, local)| {
            if let Some(init) = local.init {
                assert!(matches!(function.expressions[init], naga::Expression::ZeroValue(ty) if ty == local.ty), "only explicit zero local initializers admitted");
            }
            coordinate_zero(module, local.ty)
        })
        .collect();
    CoordinateInvocation {
        module,
        function,
        args,
        locals,
        globals,
        values: vec![None; function.expressions.len()],
    }
    .block(&function.body)
}
fn coordinate_input(
    module: &naga::Module,
    ty: naga::Handle<naga::Type>,
    binding: Option<&naga::Binding>,
) -> CoordinateValue {
    match binding {
        Some(naga::Binding::Location { location: 0, .. }) => coordinate_parts(&[0.125, 0.25, 0.0]),
        Some(naga::Binding::Location { location: 1, .. }) => coordinate_parts(&[0.25, 0.75]),
        None => {
            let naga::TypeInner::Struct { members, .. } = &module.types[ty].inner else {
                panic!("input struct")
            };
            CoordinateValue::Parts(
                members
                    .iter()
                    .map(|m| coordinate_input(module, m.ty, m.binding.as_ref()))
                    .collect(),
            )
        }
        other => panic!("unsupported coordinate input {other:?}"),
    }
}
fn compiled_coordinates(stage: &CompiledStage) -> CoordinateValue {
    compiled_coordinate_output(
        stage,
        &BTreeMap::from([
            (
                "g_Texture0Resolution",
                coordinate_parts(&[8.0, 4.0, 8.0, 4.0]),
            ),
            (
                "g_Texture1Resolution",
                coordinate_parts(&[8.0, 4.0, 4.0, 2.0]),
            ),
        ]),
        0,
    )
}
fn compiled_coordinate_output(
    stage: &CompiledStage,
    uniforms: &BTreeMap<&str, CoordinateValue>,
    output_location: u32,
) -> CoordinateValue {
    let module = naga::front::wgsl::parse_str(&stage.wgsl).unwrap();
    let mut globals = module
        .global_variables
        .iter()
        .map(|(_, global)| match global.space {
            naga::AddressSpace::Private => {
                // WGSL writing may rename the private IO copy when its name
                // collides with the entry-point input/output of this fixture.
                let name = global.name.as_deref().expect("private IO name").trim_end_matches('_');
                let expected_size = match name {
                    "a_Position" | "a_Position_1" => naga::VectorSize::Tri,
                    "a_TexCoord" | "a_TexCoord_1" => naga::VectorSize::Bi,
                    "coords" | "coords_1" | "gl_Position" | "gl_Position_1" | "ripple" | "ripple_1" => naga::VectorSize::Quad,
                    _ => panic!("unknown private IO {global:?}; globals {:?}", module.global_variables),
                };
                assert!(matches!(&module.types[global.ty].inner, naga::TypeInner::Vector { size, scalar } if *size == expected_size && scalar.kind == naga::ScalarKind::Float && scalar.width == 4), "private IO role/type mismatch {global:?}");
                if let Some(init) = global.init {
                    assert!(matches!(module.global_expressions[init], naga::Expression::ZeroValue(ty) if ty == global.ty), "only explicit zero global initializers admitted");
                }
                coordinate_zero(&module, global.ty)
            }
            naga::AddressSpace::Uniform => {
                let naga::TypeInner::Struct { members, .. } = &module.types[global.ty].inner else {
                    panic!("uniform block")
                };
                CoordinateValue::Parts(
                    members
                        .iter()
                        .map(|member| {
                            let name = member.name.as_deref().expect("uniform name").trim_end_matches('_');
                            uniforms.get(name).unwrap_or_else(|| panic!("unknown coordinate uniform {name}")).clone()
                        })
                        .collect(),
                )
            }
            other => panic!("unsupported coordinate global {other:?}"),
        })
        .collect();
    let entry = module
        .entry_points
        .iter()
        .find(|e| e.name == stage.entry_point)
        .unwrap();
    let args = entry
        .function
        .arguments
        .iter()
        .map(|a| coordinate_input(&module, a.ty, a.binding.as_ref()))
        .collect();
    let result = coordinate_call(&module, &entry.function, args, &mut globals).unwrap();
    let result_ty = entry.function.result.as_ref().unwrap().ty;
    let naga::TypeInner::Struct { members, .. } = &module.types[result_ty].inner else {
        panic!("vertex output struct")
    };
    let index = members
        .iter()
        .position(|m| matches!(m.binding, Some(naga::Binding::Location { location, .. }) if location == output_location))
        .unwrap();
    let CoordinateValue::Parts(parts) = result else {
        panic!("vertex output")
    };
    parts[index].clone()
}

#[test]
fn modified_godrays_uv_contract_keeps_logical_storage_and_optional_half_texel_distinct() {
    // Independent reference for the coordinate contract; expected numbers below
    // are hand-authored binary-exact values, not output captured from a shader.
    const UV_ORACLE: &str = "fn expected_coordinates(uv:vec2<f32>,source_storage:vec2<f32>,mask_storage:vec2<f32>,mask_logical:vec2<f32>,half_texel:bool)->vec4<f32>{let mask_uv=uv*mask_logical/mask_storage;let source_uv=select(uv,uv+vec2<f32>(0.5)/source_storage,half_texel);return vec4<f32>(source_uv,mask_uv);}";
    let oracle = naga::front::wgsl::parse_str(UV_ORACLE).unwrap();
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    )
    .validate(&oracle)
    .unwrap();
    let expected = |half: bool| {
        let (_, function) = oracle
            .functions
            .iter()
            .find(|(_, f)| f.name.as_deref() == Some("expected_coordinates"))
            .unwrap();
        coordinate_call(
            &oracle,
            function,
            vec![
                coordinate_parts(&[0.25, 0.75]),
                coordinate_parts(&[8.0, 4.0]),
                coordinate_parts(&[8.0, 4.0]),
                coordinate_parts(&[4.0, 2.0]),
                CoordinateValue::Number(u8::from(half) as f32),
            ],
            &mut Vec::new(),
        )
        .unwrap()
    };
    assert_eq!(
        expected(false),
        coordinate_parts(&[0.25, 0.75, 0.125, 0.375])
    );
    assert_eq!(
        expected(true),
        coordinate_parts(&[0.3125, 0.875, 0.125, 0.375])
    );
    let vertex = "attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec4 coords;\nuniform vec4 g_Texture0Resolution; // {\"material\":\"source_extent\",\"default\":\"8 4 8 4\"}\nuniform vec4 g_Texture1Resolution; // {\"material\":\"mask_extent\",\"default\":\"8 4 4 2\"}\nvoid main(){gl_Position=vec4(a_Position,1.0);coords.xy=a_TexCoord;coords.zw=vec2(coords.x*g_Texture1Resolution.z/g_Texture1Resolution.x,coords.y*g_Texture1Resolution.w/g_Texture1Resolution.y);\n#ifdef HLSL_SM30\ncoords.xy+=vec2(0.5)/g_Texture0Resolution.xy;\n#endif\n}";
    let fragment = "varying vec4 coords;void main(){gl_FragColor=coords;}";
    let compile_coordinates = |input: &SourceProgram| {
        let pipeline = frontend::prepare(input).unwrap();
        let program = compiler::compile_with_sampling(&pipeline, &[]).unwrap();
        compiler::admit_gpu(&program).unwrap();
        (pipeline, program)
    };
    let mut input = source(vertex, fragment);
    input.material_textures.clear();
    let (pipeline, program) = compile_coordinates(&input);
    let block = pipeline
        .uniform_blocks
        .iter()
        .find(|block| block.stage == Stage::Vertex)
        .unwrap();
    let field = block
        .fields
        .iter()
        .find(|field| field.material.as_deref() == Some("mask_extent"))
        .unwrap();
    let packed = frontend::pack_uniform_block(block, &BTreeMap::new()).unwrap();
    assert_eq!(
        &packed[field.offset as usize..field.offset as usize + 16],
        [8.0f32, 4.0, 4.0, 2.0]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect::<Vec<_>>()
    );
    assert_eq!(compiled_coordinates(&program.vertex), expected(false));
    input.override_combos.insert("HLSL_SM30".into(), 1);
    let (_, half_texel) = compile_coordinates(&input);
    assert_eq!(compiled_coordinates(&half_texel.vertex), expected(true));
    assert_ne!(
        expected(false),
        compiled_coordinates(&half_texel.vertex),
        "optional source offset must remain active only when selected"
    );
    input.override_combos.clear();
    input.vertex = vertex.replace(
        "g_Texture1Resolution.z/g_Texture1Resolution.x",
        "g_Texture1Resolution.x/g_Texture1Resolution.z",
    );
    let (_, inverted) = compile_coordinates(&input);
    assert_ne!(
        expected(false),
        compiled_coordinates(&inverted.vertex),
        "supplied vertex ratio must not be replaced by a native formula"
    );
}

#[test]
fn modified_ripple_coordinates_preserve_negative_scroll_and_asymmetric_scaling() {
    // First-party arithmetic fixture, not a copied external shader. The reference
    // receives independently known rotated displacements, so it shares no trig.
    let vertex = "attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec4 ripple;\nuniform float g_Time;\nuniform float direction; // {\"material\":\"direction\",\"default\":0}\nvec2 rotated(vec2 v,float angle){vec2 cs=vec2(cos(angle),sin(angle));return vec2(v.x*cs.x-v.y*cs.y,v.x*cs.y+v.y*cs.x);}\nvoid main(){gl_Position=vec4(a_Position,1.0);vec2 scroll=rotated(vec2(0.0,-1.0),direction)*0.5*0.5*g_Time;float phase=g_Time*0.5*0.5;ripple.xy=a_TexCoord+phase+scroll;ripple.zw=a_TexCoord*1.333-phase+scroll;ripple*=2.0;ripple.xz*=8.0/4.0;ripple.yw*=0.5;}";
    let fragment = "varying vec4 ripple;void main(){gl_FragColor=ripple;}";
    let oracle = naga::front::wgsl::parse_str("fn reference(uv:vec2<f32>,known_scroll:vec2<f32>)->vec4<f32>{let scale=vec2<f32>(4.0,1.0);return vec4<f32>((uv+vec2<f32>(0.125)+known_scroll)*scale,(uv*1.333-vec2<f32>(0.125)+known_scroll)*scale);}").unwrap();
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    )
    .validate(&oracle)
    .unwrap();
    let (_, reference) = oracle
        .functions
        .iter()
        .find(|(_, f)| f.name.as_deref() == Some("reference"))
        .unwrap();
    let compile = |vertex: &str, angle: f32| {
        let mut input = source(vertex, fragment);
        input.material_textures.clear();
        input
            .override_constants
            .insert("direction".into(), serde_json::json!(angle));
        let pipeline = frontend::prepare(&input).unwrap();
        let program = compiler::compile_with_sampling(&pipeline, &[]).unwrap();
        compiler::admit_gpu(&program).unwrap();
        let uniforms = BTreeMap::from([
            ("g_Time", CoordinateValue::Number(0.5)),
            ("direction", CoordinateValue::Number(angle)),
        ]);
        compiled_coordinate_output(&program.vertex, &uniforms, 0)
    };
    let numbers = |value: CoordinateValue| {
        let CoordinateValue::Parts(parts) = value else {
            panic!("coordinate vector")
        };
        parts
            .into_iter()
            .map(|p| {
                let CoordinateValue::Number(n) = p else {
                    panic!("coordinate scalar")
                };
                n
            })
            .collect::<Vec<_>>()
    };
    for (angle, scroll, literal) in [
        (0.0, [0.0, -0.125], [1.5, 0.75, 0.833, 0.74975]),
        (
            std::f32::consts::FRAC_PI_2,
            [0.125, 0.0],
            [2.0, 0.875, 1.333, 0.87475],
        ),
    ] {
        let expected = numbers(
            coordinate_call(
                &oracle,
                reference,
                vec![coordinate_parts(&[0.25, 0.75]), coordinate_parts(&scroll)],
                &mut Vec::new(),
            )
            .unwrap(),
        );
        let actual = numbers(compile(vertex, angle));
        assert_eq!(actual.len(), 4, "compiled vec4 output");
        assert_eq!(expected.len(), 4, "reference vec4 output");
        // 1e-6 covers f32 rounding of 1.333 and cos(pi/2), not pixel error.
        for ((actual, expected), literal) in actual.iter().zip(&expected).zip(literal) {
            assert!(
                (expected - literal).abs() < 1e-6,
                "independent reference vs literal"
            );
            assert!(
                (actual - expected).abs() < 1e-6,
                "compiled {actual} != reference {expected}"
            );
        }
        let positive = numbers(compile(
            &vertex.replace("vec2(0.0,-1.0)", "vec2(0.0,1.0)"),
            angle,
        ));
        let inverted = numbers(compile(&vertex.replace("8.0/4.0", "4.0/8.0"), angle));
        for mutation in [positive, inverted] {
            assert_eq!(mutation.len(), 4, "mutation vec4 output");
            assert!(
                mutation
                    .iter()
                    .zip(&expected)
                    .any(|(a, b)| (a - b).abs() > 0.1),
                "mutation must disagree with unchanged independent reference"
            );
        }
    }
}

#[test]
fn scalar_helper_calls_keep_only_loaded_uniform_members_and_missing_live_resolution_refuses() {
    // First-party analogue of an unmasked timed effect, not an authored asset copy.
    let vertex = r#"uniform mat4 g_ModelViewProjectionMatrix;
uniform float g_Time;
uniform float rate; // {"material":"rate","default":0.5}
uniform vec4 g_Texture1Resolution;
attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 uv;
float wave(float phase){return sin(phase);}
void main(){float phase=rate*g_Time;vec3 position=a_Position;
position.x+=wave(phase);uv=a_TexCoord;
gl_Position=mul(vec4(position,1.0),g_ModelViewProjectionMatrix);}"#;
    let fragment = "uniform sampler2D g_Texture0;varying vec2 uv;void main(){gl_FragColor=texSample2D(g_Texture0,uv);}";
    let (pipeline, program) = compile(&source(vertex, fragment));
    let upload = uploaded(&pipeline, &program, host()).unwrap();
    let missing = program
        .vertex
        .bindings
        .iter()
        .flat_map(|b| &b.members)
        .find(|m| m.name == "g_Texture1Resolution")
        .unwrap();
    assert!(
        !missing.active,
        "unbound dimensions never read through scalar time argument"
    );
    assert!(
        bytes(&pipeline, &upload, "g_Texture1Resolution")
            .iter()
            .all(|&b| b == 0)
    );
    assert!(
        program
            .vertex
            .bindings
            .iter()
            .flat_map(|b| &b.members)
            .any(|m| m.name == "g_Time" && m.active)
    );
    assert!(upload.iter().any(|b| !b.time_offsets.is_empty()));

    // Reading that same unbound member remains an error, even after scalar precision improves.
    let live_vertex = r#"uniform mat4 g_ModelViewProjectionMatrix;uniform float g_Time;
uniform vec4 g_Texture1Resolution;attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 uv;
float wave(float phase){return sin(phase);}
void main(){vec3 position=a_Position;position.x+=wave(g_Time);
uv=a_TexCoord*g_Texture1Resolution.xy;gl_Position=mul(vec4(position,1.0),g_ModelViewProjectionMatrix);}"#;
    let (pipeline, program) = compile(&source(live_vertex, fragment));
    assert!(
        matches!(uploaded(&pipeline,&program,host()),Err(ContentError::Unsupported{feature,..}) if feature=="resolution for missing texture slot 1")
    );
}

/// A wallpaper runs for days, so `speed * g_Time` leaves the range where GPUs
/// must evaluate trigonometry (Intel breaks past 2^16 quarter turns, 5.7 h at
/// speed 5). Shapes cover a scalar, a vector, a helper and nested calls.
#[test]
fn trigonometry_of_long_running_time_stays_in_the_range_gpus_must_evaluate() {
    let vertex = "attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec4 ripple;\nuniform float g_Time;\nfloat wave(float phase){return sin(phase);}\nvoid main(){gl_Position=vec4(a_Position,1.0);vec2 turn=cos(g_Time*vec2(5.0,-0.8)+a_TexCoord);ripple=vec4(wave(5.0*g_Time),turn,tan(sin(g_Time)));}";
    let fragment = "varying vec4 ripple;void main(){gl_FragColor=ripple;}";
    let mut input = source(vertex, fragment);
    input.material_textures.clear();
    let pipeline = frontend::prepare(&input).unwrap();
    let program = compiler::compile_with_sampling(&pipeline, &[]).unwrap();
    for time in [0.5_f32, 600.0, 20_600.0, 86_400.0, 604_800.0] {
        let uniforms = BTreeMap::from([("g_Time", CoordinateValue::Number(time))]);
        let CoordinateValue::Parts(actual) =
            compiled_coordinate_output(&program.vertex, &uniforms, 0)
        else {
            panic!("coordinate vector")
        };
        // The same f32 arguments, evaluated independently in f64.
        let expected = [
            f64::from(5.0 * time).sin(),
            f64::from(time * 5.0 + 0.25).cos(),
            f64::from(time * -0.8 + 0.75).cos(),
            f64::from(time).sin().tan(),
        ];
        for (actual, expected) in actual.iter().zip(expected) {
            let CoordinateValue::Number(actual) = actual else {
                panic!("coordinate scalar")
            };
            assert!(
                (f64::from(*actual) - expected).abs() <= 2e-6,
                "time {time}: {actual} instead of {expected}"
            );
        }
    }
}

#[test]
fn timed_vector_helper_keeps_center_live_without_missing_mask_resolution_or_layout_changes() {
    // Independent first-party timed position helper: same value flow as the traced
    // vec2 center argument, without an external shader body or name-based routing.
    let vertex = r#"uniform mat4 g_ModelViewProjectionMatrix;uniform float g_Time;
uniform vec4 g_Texture0Resolution;uniform vec4 g_Texture1Resolution;
uniform float rate; // {"material":"rate","default":-0.35}
uniform vec2 center; // {"material":"center","default":"0.25 0.75"}
attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 uv;
vec2 move_point(vec2 point,float time){return vec2(point.y+time,point.x-time);}
void main(){float unusedAspect=g_Texture0Resolution.z/g_Texture0Resolution.w;
vec3 position=a_Position;position.xy=move_point(position.xy-center,rate*g_Time)+center;
uv=a_TexCoord;gl_Position=mul(vec4(position,1.0),g_ModelViewProjectionMatrix);}"#;
    let fragment = "uniform sampler2D g_Texture0;varying vec2 uv;void main(){gl_FragColor=texSample2D(g_Texture0,uv);}";
    let (pipeline, program) = compile(&source(vertex, fragment));
    let uploads = uploaded(&pipeline, &program, host()).unwrap();
    let members: Vec<_> = program
        .vertex
        .bindings
        .iter()
        .flat_map(|b| &b.members)
        .collect();
    assert!(members.iter().find(|m| m.name == "center").unwrap().active);
    assert!(members.iter().find(|m| m.name == "g_Time").unwrap().active);
    assert!(
        !members
            .iter()
            .find(|m| m.name == "g_Texture1Resolution")
            .unwrap()
            .active
    );
    let expected: Vec<u8> = [0.25f32, 0.75]
        .into_iter()
        .flat_map(f32::to_le_bytes)
        .collect();
    assert_eq!(bytes(&pipeline, &uploads, "center"), expected);
    assert!(
        bytes(&pipeline, &uploads, "g_Texture1Resolution")
            .iter()
            .all(|&b| b == 0)
    );
    assert!(uploads.iter().any(|b| !b.time_offsets.is_empty()));
    for block in &pipeline.uniform_blocks {
        let binding = program
            .vertex
            .bindings
            .iter()
            .chain(&program.fragment.bindings)
            .find(|b| b.binding == block.binding && b.kind == "uniform")
            .unwrap();
        assert_eq!(binding.members.len(), block.fields.len());
        for (member, field) in binding.members.iter().zip(&block.fields) {
            assert_eq!((&member.name, member.offset), (&field.name, field.offset));
        }
        assert_eq!(
            binding.min_size.unwrap().div_ceil(16) * 16,
            u64::from(block.byte_len)
        );
    }
    // Actually reading unbound mask dimensions remains a typed refusal.
    let live = r#"uniform mat4 g_ModelViewProjectionMatrix;uniform float g_Time;
uniform vec4 g_Texture1Resolution;
uniform vec2 center; // {"material":"center","default":"0.25 0.75"}
attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 uv;
vec2 move_point(vec2 point,float time){return vec2(point.y+time,point.x-time);}
void main(){vec3 position=a_Position;position.xy=move_point(position.xy-center,g_Time)+center;
uv=a_TexCoord*g_Texture1Resolution.xy;gl_Position=mul(vec4(position,1.0),g_ModelViewProjectionMatrix);}"#;
    let (pipeline, program) = compile(&source(live, fragment));
    assert!(
        matches!(uploaded(&pipeline,&program,host()),Err(ContentError::Unsupported{feature,..}) if feature=="resolution for missing texture slot 1")
    );
}

#[test]
fn matrix_helper_value_keeps_exact_member_layout_and_live_missing_fields_refuse() {
    let vertex = r#"uniform mat4 g_ModelViewProjectionMatrix;
uniform mat4 g_ModelMatrix;uniform vec4 g_Texture1Resolution;
attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 uv;
vec4 project(mat4 transform,vec4 position){return transform*position;}
void main(){uv=a_TexCoord;
gl_Position=project(g_ModelViewProjectionMatrix,vec4(a_Position,1.0));}"#;
    let fragment = "uniform sampler2D g_Texture0;varying vec2 uv;void main(){gl_FragColor=texSample2D(g_Texture0,uv);}";
    let (pipeline, program) = compile(&source(vertex, fragment));
    let uploads = uploaded(&pipeline, &program, host()).unwrap();
    let members: BTreeMap<_, _> = program
        .vertex
        .bindings
        .iter()
        .flat_map(|binding| &binding.members)
        .map(|member| (member.name.as_str(), member.active))
        .collect();
    assert!(members["g_ModelViewProjectionMatrix"]);
    for missing in ["g_ModelMatrix", "g_Texture1Resolution"] {
        assert!(!members[missing]);
        assert!(bytes(&pipeline, &uploads, missing).iter().all(|&b| b == 0));
    }
    // An independently written direct expression needs the same host matrix and
    // exact ABI; passing its copied value to a helper cannot expose the block.
    let direct = vertex.replace(
        "project(g_ModelViewProjectionMatrix,vec4(a_Position,1.0))",
        "g_ModelViewProjectionMatrix*vec4(a_Position,1.0)",
    );
    let (direct_pipeline, direct_program) = compile(&source(&direct, fragment));
    let direct_uploads = uploaded(&direct_pipeline, &direct_program, host()).unwrap();
    assert_eq!(pipeline.uniform_blocks, direct_pipeline.uniform_blocks);
    assert_eq!(
        bytes(&pipeline, &uploads, "g_ModelViewProjectionMatrix"),
        bytes(
            &direct_pipeline,
            &direct_uploads,
            "g_ModelViewProjectionMatrix"
        )
    );
    assert_eq!(
        bytes(&pipeline, &uploads, "g_ModelViewProjectionMatrix").len(),
        64
    );
    for (live, expected) in [
        (
            vertex.replace(
                "project(g_ModelViewProjectionMatrix,",
                "project(g_ModelMatrix,",
            ),
            "g_ModelMatrix",
        ),
        (
            vertex.replace("uv=a_TexCoord;", "uv=a_TexCoord*g_Texture1Resolution.xy;"),
            "resolution for missing texture slot 1",
        ),
    ] {
        let (pipeline, program) = compile(&source(&live, fragment));
        let error = uploaded(&pipeline, &program, host()).unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    }
}
