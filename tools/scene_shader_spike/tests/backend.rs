use std::collections::BTreeMap;

use scene_shader_spike::{
    compiler::{admit_gpu, compile},
    model::{
        CompilerRoute, PipelineInput, SamplerBinding, Stage, UniformBlock, UniformField, ValueType,
    },
    oracle::{
        AlphaAdmission, EdgeParams, Filter, PixelAdmission, RgbaImage, SampleProfile,
        WaterFixtureParams, WaterParams, WaterVarying, WaterVertexPolicy, Wrap, compare_images,
        diagnostic_image, edge_reference, source_over, water_fixture, water_reference,
        water_reference_at, water_swapped_fixture, water_vertex_varyings,
    },
};

fn synthetic(vertex: &str, fragment: &str) -> PipelineInput {
    PipelineInput {
        label: "independent-new-program-name".into(),
        vertex: vertex.into(),
        fragment: fragment.into(),
        attributes: Vec::new(),
        varyings: Vec::new(),
        uniform_blocks: Vec::new(),
        samplers: Vec::new(),
        closure: Vec::new(),
        combos: BTreeMap::new(),
        discovered_combos: BTreeMap::new(),
        source_sha256: String::new(),
    }
}

const VERTEX: &str = "#version 450\nlayout(location=0) in vec2 a_Position; layout(location=0) out vec2 v_Uv; void main(){v_Uv=a_Position*0.5+0.5;gl_Position=vec4(a_Position,0.0,1.0);}";
const FRAGMENT: &str = "#version 450\nlayout(location=0) in vec2 v_Uv; layout(location=0) out vec4 color; void main(){color=vec4(v_Uv,0.375,1.0);}";

#[test]
fn generic_glsl_compilation_changes_with_source_and_ignores_filename() {
    let mut input = synthetic(VERTEX, FRAGMENT);
    let first =
        compile(&input, CompilerRoute::NagaGlsl).expect("original synthetic shader compiles");
    input.label = "an-unrelated/other-program".into();
    let renamed = compile(&input, CompilerRoute::NagaGlsl).expect("renamed shader compiles");
    assert_eq!(first.fragment.wgsl, renamed.fragment.wgsl);
    input.fragment = input.fragment.replace("0.375", "0.625");
    let changed =
        compile(&input, CompilerRoute::NagaGlsl).expect("changed synthetic shader compiles");
    assert_ne!(first.fragment.wgsl, changed.fragment.wgsl);
    assert_eq!(first.vertex.outputs[0].ty, "vec2");
    assert_eq!(first.fragment.inputs[0].location, 0);
}

#[test]
fn invalid_glsl_keeps_exact_stage_and_frontend_failure() {
    let input = synthetic(VERTEX, "#version 450\nvoid main(){unknown_function();}");
    let error = compile(&input, CompilerRoute::NagaGlsl).expect_err("unknown function must fail");
    assert_eq!(error.phase, "fragment.naga_glsl");
    assert_eq!(error.feature, "parse");
    assert!(!error.detail.is_empty());
}

#[test]
fn gpu_profile_rejects_reachable_infinite_loop_before_device_creation() {
    let fragment =
        "#version 450\nlayout(location=0) out vec4 color; void main(){for(;;){color=vec4(1.0);}}";
    let compiled = compile(&synthetic(VERTEX, fragment), CompilerRoute::NagaGlsl)
        .expect("loop is legal shader syntax");
    let error = admit_gpu(&compiled).expect_err("legal syntax does not admit unbounded GPU work");
    assert_eq!(error.phase, "fragment.gpu_profile");
    assert_eq!(error.feature, "reachable_loop");
}

#[test]
fn gpu_profile_accepts_straight_line_shader_without_touching_device() {
    let compiled = compile(&synthetic(VERTEX, FRAGMENT), CompilerRoute::NagaGlsl)
        .expect("straight line synthetic shader compiles");
    admit_gpu(&compiled).expect("finite pure vertex/fragment profile admitted");
}

#[cfg(feature = "gpu")]
#[test]
fn probe_admission_rejects_layout_texture_and_loop_without_driver_use() {
    use scene_shader_spike::gpu::{ProbeInput, VertexAttribute, VertexScalar, admit_probe};
    let program =
        compile(&synthetic(VERTEX, FRAGMENT), CompilerRoute::NagaGlsl).expect("synthetic compile");
    let mut input = ProbeInput {
        width: 17,
        height: 13,
        vertex_bytes: vec![0; 24],
        vertex_stride: 8,
        vertex_count: 3,
        attributes: vec![VertexAttribute {
            location: 0,
            components: 2,
            scalar: VertexScalar::Float,
            offset: 0,
        }],
        uniform_bytes: BTreeMap::new(),
        textures: BTreeMap::new(),
        background: None,
    };
    admit_probe(&program, &input).expect("pure admission accepts finite explicit layout");
    input.attributes[0].offset = 8;
    assert_eq!(
        admit_probe(&program, &input)
            .expect_err("attribute outside stride")
            .feature,
        "vertices"
    );
    input.attributes[0].offset = 0;
    input.textures.insert(
        0,
        (
            RgbaImage {
                width: 7,
                height: 5,
                rgba: vec![0; 4],
            },
            linear_clamp(),
        ),
    );
    assert_eq!(
        admit_probe(&program, &input)
            .expect_err("malformed texture")
            .feature,
        "texture"
    );
    input.textures.clear();
    let loop_program = compile(&synthetic(VERTEX, "#version 450\nlayout(location=0) out vec4 color;void main(){for(;;){color=vec4(1.0);}}"), CompilerRoute::NagaGlsl).expect("legal loop source compiles");
    assert_eq!(
        admit_probe(&loop_program, &input)
            .expect_err("reachable GPU loop")
            .feature,
        "reachable_loop"
    );
}

#[test]
fn mismatched_link_locations_are_rejected_after_stage_compilation() {
    let fragment = FRAGMENT
        .replace("in vec2 v_Uv", "in vec3 v_Uv")
        .replace("vec4(v_Uv,0.375,1.0)", "vec4(v_Uv,1.0)");
    let error = compile(&synthetic(VERTEX, &fragment), CompilerRoute::NagaGlsl)
        .expect_err("vec2 to vec3 must not link");
    assert_eq!(error.phase, "fragment.link");
    assert_eq!(error.feature, "varying_mismatch");
}

#[test]
fn reflected_conditional_uniforms_keep_stage_specific_vec2_and_vec4() {
    let vertex = VERTEX.replace("void main()", "layout(std140,set=0,binding=0) uniform VertexParams { vec2 g_CloudSpeeds; }; void main()").replace("v_Uv=a_Position*0.5+0.5", "v_Uv=a_Position*0.5+g_CloudSpeeds");
    let fragment = FRAGMENT.replace("void main()", "layout(std140,set=0,binding=1) uniform FragmentParams { vec4 g_CloudSpeeds; float amount; }; void main()").replace("vec4(v_Uv,0.375,1.0)", "g_CloudSpeeds+vec4(v_Uv,amount,1.0)");
    let mut input = synthetic(&vertex, &fragment);
    input.uniform_blocks = vec![
        UniformBlock {
            stage: Stage::Vertex,
            binding: 0,
            byte_len: 16,
            fields: vec![field("g_CloudSpeeds", ValueType::Vec2, 0)],
        },
        UniformBlock {
            stage: Stage::Fragment,
            binding: 1,
            byte_len: 32,
            fields: vec![
                field("g_CloudSpeeds", ValueType::Vec4, 0),
                field("amount", ValueType::Float, 16),
            ],
        },
    ];
    let compiled = compile(&input, CompilerRoute::NagaGlsl)
        .expect("disjoint conditional stage blocks compile");
    let vertex_block = &compiled.vertex.bindings[0];
    let fragment_block = &compiled.fragment.bindings[0];
    assert!(vertex_block.active && fragment_block.active);
    assert_eq!(vertex_block.binding, 0);
    assert_eq!(fragment_block.binding, 1);
    assert_eq!(vertex_block.members[0].ty, "vec2");
    assert_eq!(fragment_block.members[0].ty, "vec4");
    assert_eq!(fragment_block.members[1].offset, 16);
    input.uniform_blocks[0].fields[0].ty = ValueType::Vec4;
    let wrong_type = compile(&input, CompilerRoute::NagaGlsl)
        .expect_err("vec2 declaration cannot satisfy vec4 material plan");
    assert_eq!(wrong_type.feature, "uniform_field");
}

fn field(name: &str, ty: ValueType, offset: u32) -> UniformField {
    UniformField {
        name: name.into(),
        ty,
        array_len: 1,
        offset,
        material: None,
        value: None,
    }
}

#[test]
fn sparse_texture_and_sampler_bindings_survive_reflection() {
    let fragment = FRAGMENT.replace("void main()", "layout(set=0,binding=6) uniform texture2D sparseTexture; layout(set=0,binding=7) uniform sampler sparseSampler; void main()").replace("vec4(v_Uv,0.375,1.0)", "texture(sampler2D(sparseTexture,sparseSampler),v_Uv)");
    let mut input = synthetic(VERTEX, &fragment);
    input.samplers.push(SamplerBinding {
        slot: 2,
        texture_binding: 6,
        sampler_binding: 7,
        stages: vec![Stage::Fragment],
        asset: None,
    });
    let compiled =
        compile(&input, CompilerRoute::NagaGlsl).expect("sparse explicit binding program compiles");
    assert_eq!(
        compiled
            .fragment
            .bindings
            .iter()
            .map(|b| b.binding)
            .collect::<Vec<_>>(),
        [6, 7]
    );
    assert!(compiled.fragment.bindings.iter().all(|b| b.active));
    assert_eq!(compiled.fragment.bindings[0].kind, "texture_2d_float");
    assert_eq!(compiled.fragment.bindings[1].kind, "sampler_filtering");
    input.samplers[0].texture_binding = 4;
    let wrong_slot = compile(&input, CompilerRoute::NagaGlsl)
        .expect_err("sparse texture slot cannot be rebound independently");
    assert_eq!(wrong_slot.feature, "unplanned_sampler");
}

#[cfg(not(feature = "shaderc-backend"))]
#[test]
fn branch_b_without_its_feature_is_an_explicit_error() {
    let error = compile(&synthetic(VERTEX, FRAGMENT), CompilerRoute::ShadercSpirv)
        .expect_err("disabled B never falls back to A");
    assert_eq!(error.feature, "backend_disabled");
}

#[cfg(feature = "shaderc-backend")]
#[test]
fn branch_b_uses_same_synthetic_semantics_and_linked_locations() {
    let input = synthetic(VERTEX, FRAGMENT);
    let a = compile(&input, CompilerRoute::NagaGlsl).expect("A compiles synthetic");
    let b = compile(&input, CompilerRoute::ShadercSpirv).expect("B compiles synthetic");
    assert_eq!(a.vertex.inputs[0].ty, b.vertex.inputs[0].ty);
    assert_eq!(a.vertex.outputs[0].ty, b.vertex.outputs[0].ty);
    assert_eq!(a.fragment.inputs[0].location, b.fragment.inputs[0].location);
    assert_ne!(b.fragment.wgsl.len(), 0);
}

fn linear_clamp() -> SampleProfile {
    SampleProfile {
        filter: Filter::Linear,
        wrap_u: Wrap::Clamp,
        wrap_v: Wrap::Clamp,
    }
}

fn image(width: u32, height: u32) -> RgbaImage {
    diagnostic_image(width, height).expect("bounded first-party diagnostic image")
}

fn water_varyings(width: u32, height: u32) -> Vec<WaterVarying> {
    (0..height)
        .flat_map(|y| {
            (0..width).map(move |x| {
                let uv = [
                    (x as f32 + 0.5) / width as f32,
                    (y as f32 + 0.5) / height as f32,
                ];
                WaterVarying {
                    source_uv: uv,
                    mask_uv: [uv[0] * 0.83, uv[1] * 0.71],
                    direction: [0.6, 0.8],
                }
            })
        })
        .collect()
}

fn max_rgb_difference(a: &RgbaImage, b: &RgbaImage) -> u8 {
    a.rgba
        .chunks_exact(4)
        .zip(b.rgba.chunks_exact(4))
        .flat_map(|(a, b)| (0..3).map(move |i| a[i].abs_diff(b[i])))
        .max()
        .expect("nonempty images")
}

#[test]
fn edge_constant_sobel_zero_and_texel_center_alpha_are_literal() {
    let mut source = image(17, 13);
    for pixel in source.rgba.chunks_exact_mut(4) {
        pixel[..3].copy_from_slice(&[49, 93, 177]);
    }
    let params = EdgeParams {
        texel_step: [1.0 / 17.0, 1.0 / 13.0],
        threshold: 0.0,
        multiply: 1.0,
        blend_alpha: 1.0,
        background: [0.0; 3],
        edge: [1.0; 3],
    };
    let output = edge_reference(&source, params, linear_clamp()).expect("constant edge oracle");
    for (actual, original) in output.rgba.chunks_exact(4).zip(source.rgba.chunks_exact(4)) {
        assert_eq!(actual, [0, 0, 0, original[3]]);
    }
    let unchanged = edge_reference(
        &source,
        EdgeParams {
            blend_alpha: 0.0,
            ..params
        },
        linear_clamp(),
    )
    .expect("zero blend oracle");
    assert_eq!(unchanged, source);
}

#[test]
fn edge_opposed_channels_distinguish_abs_after_dot_from_dot_after_abs() {
    // Every horizontal step is (+10,-2,0), so the weighted gradient
    // dot is -0.64/255, whereas weighted absolute components sum 18.24/255.
    let mut source = image(17, 13);
    for y in 0..13 {
        for x in 0..17 {
            let offset = (y * 17 + x) * 4;
            source.rgba[offset..offset + 3].copy_from_slice(&[
                (x * 10) as u8,
                (100 - x * 2) as u8,
                50,
            ]);
        }
    }
    let output = edge_reference(
        &source,
        EdgeParams {
            texel_step: [1.0 / 17.0, 1.0 / 13.0],
            threshold: 0.0,
            multiply: 1.0,
            blend_alpha: 1.0,
            background: [0.0; 3],
            edge: [1.0; 3],
        },
        linear_clamp(),
    )
    .expect("chromatic edge oracle");
    let middle = (6 * 17 + 8) * 4;
    assert!(
        output.rgba[middle] <= 1,
        "correct abs(dot) yields about 0.64 LSB"
    );
    assert!(
        18u8.abs_diff(output.rgba[middle]) >= 8,
        "wrong dot(abs) is a nonvacuous control"
    );
}

#[test]
fn edge_threshold_sides_equality_multiply_zero_and_saturation_are_literal() {
    let mut source = image(17, 13);
    for y in 0..13 {
        for x in 0..17 {
            let offset = (y * 17 + x) * 4;
            source.rgba[offset..offset + 3].fill((x * 8) as u8);
        }
    }
    let gradient = 64.0 / 255.0;
    let params = EdgeParams {
        texel_step: [1.0 / 17.0, 1.0 / 13.0],
        threshold: gradient,
        multiply: 2.0,
        blend_alpha: 1.0,
        background: [0.0; 3],
        edge: [1.0; 3],
    };
    let middle = (6 * 17 + 8) * 4;
    for (threshold, multiply, expected) in [
        (gradient - 0.0625, 2.0, 32),
        (gradient, 2.0, 0),
        (gradient + 0.0625, 2.0, 0),
        (gradient - 0.0625, 64.0, 255),
        (0.0, 0.0, 0),
    ] {
        let result = edge_reference(
            &source,
            EdgeParams {
                threshold,
                multiply,
                ..params
            },
            linear_clamp(),
        )
        .expect("threshold control");
        assert_eq!(&result.rgba[middle..middle + 3], [expected; 3]);
        assert_eq!(result.rgba[middle + 3], source.rgba[middle + 3]);
    }
}

#[test]
fn water_verified_vertex_uses_opposite_bases_and_resolution_ratio() {
    let canonical = WaterVertexPolicy {
        angle_radians: 0.0,
        base_y: 1.0,
        texture1_resolution: [8.0, 8.0, 7.0, 5.0],
    };
    let positive = water_vertex_varyings(17, 13, canonical).expect("canonical vertex oracle");
    let negative = water_vertex_varyings(
        17,
        13,
        WaterVertexPolicy {
            base_y: -1.0,
            ..canonical
        },
    )
    .expect("legacy vertex oracle");
    assert_eq!(positive[0].direction, [0.0, 1.0]);
    assert_eq!(negative[0].direction, [0.0, -1.0]);
    assert_eq!(
        positive[0].mask_uv,
        [
            positive[0].source_uv[0] * 7.0 / 8.0,
            positive[0].source_uv[1] * 5.0 / 8.0
        ]
    );
    assert_eq!(positive[0].source_uv, [0.5 / 17.0, 0.5 / 13.0]);
}

#[test]
fn swapped_fixture_preserves_both_real_images_uniform_policy_and_output_geometry() {
    let source = image(31, 19);
    let mask = image(7, 5);
    let background = image(31, 19);
    let params = WaterFixtureParams {
        shader: WaterParams {
            time: 0.375,
            speed: 1.3,
            scale: 7.0,
            strength: 0.24,
            perspective: 0.03,
        },
        vertex: WaterVertexPolicy {
            angle_radians: 0.6435011,
            base_y: 1.0,
            texture1_resolution: [7.0, 5.0, 6.0, 4.0],
        },
        source_profile: linear_clamp(),
        mask_profile: linear_clamp(),
    };
    let reference = water_fixture(
        "reference".into(),
        source.clone(),
        mask.clone(),
        background.clone(),
        params,
    )
    .expect("original fixture");
    let swapped = water_swapped_fixture("swap".into(), source, mask, background, params)
        .expect("genuine slot exchange");
    assert_eq!(Some(&swapped.source), reference.mask.as_ref());
    assert_eq!(swapped.mask.as_ref(), Some(&reference.source));
    assert_eq!(
        (swapped.raw_expected.width, swapped.raw_expected.height),
        (31, 19)
    );
    assert_eq!(swapped.oracle, reference.oracle);
    assert!(max_rgb_difference(&swapped.raw_expected, &reference.raw_expected) >= 8);
}

#[test]
fn water_mask_zero_is_identity_and_strength_zero_with_perspective_is_not() {
    let source = image(31, 19);
    let mask_zero = RgbaImage {
        width: 7,
        height: 5,
        rgba: [0, 13, 29, 255].repeat(35),
    };
    let mask_one = RgbaImage {
        rgba: [255, 13, 29, 255].repeat(35),
        ..mask_zero.clone()
    };
    let varyings = water_varyings(31, 19);
    let params = WaterParams {
        time: 0.375,
        speed: 1.3,
        scale: 7.0,
        strength: 0.0,
        perspective: 0.03,
    };
    let identity = water_reference(
        &source,
        &mask_zero,
        params,
        linear_clamp(),
        linear_clamp(),
        &varyings,
    )
    .expect("mask zero oracle");
    assert_eq!(identity, source);
    let displaced = water_reference(
        &source,
        &mask_one,
        params,
        linear_clamp(),
        linear_clamp(),
        &varyings,
    )
    .expect("fractional perspective oracle");
    assert!(max_rgb_difference(&identity, &displaced) >= 8);
}

#[test]
fn water_controls_distinguish_squared_strength_bool_perspective_slots_mask_uv_and_wrap() {
    for (width, height) in [(17, 13), (31, 19)] {
        let source = image(width, height);
        let mask = image(7, 5);
        let varyings = water_varyings(width, height);
        let params = WaterParams {
            time: 0.375,
            speed: 1.3,
            scale: 7.0,
            strength: 0.24,
            perspective: 0.03,
        };
        let correct = water_reference(
            &source,
            &mask,
            params,
            linear_clamp(),
            linear_clamp(),
            &varyings,
        )
        .expect("water correct oracle");
        // sqrt(strength) makes the correct formula evaluate the wrong linear-strength formula.
        let linear_strength = water_reference(
            &source,
            &mask,
            WaterParams {
                strength: params.strength.sqrt(),
                ..params
            },
            linear_clamp(),
            linear_clamp(),
            &varyings,
        )
        .expect("linear strength mutant");
        let bool_perspective = water_reference(
            &source,
            &mask,
            WaterParams {
                perspective: 1.0,
                ..params
            },
            linear_clamp(),
            linear_clamp(),
            &varyings,
        )
        .expect("boolean perspective mutant");
        let wrong_uv: Vec<_> = varyings
            .iter()
            .map(|v| WaterVarying {
                mask_uv: v.source_uv,
                ..*v
            })
            .collect();
        let wrong_mask_uv = water_reference(
            &source,
            &mask,
            params,
            linear_clamp(),
            linear_clamp(),
            &wrong_uv,
        )
        .expect("mask UV mutant");
        let repeat = SampleProfile {
            wrap_u: Wrap::Repeat,
            wrap_v: Wrap::Repeat,
            ..linear_clamp()
        };
        let wrong_wrap = water_reference(&source, &mask, params, repeat, linear_clamp(), &varyings)
            .expect("source wrap mutant");
        // Exchange the two original, nonconstant images without resampling
        // textures or changing output geometry, UVs, D or uniforms.
        let wrong_slots = water_reference_at(
            &mask,
            &source,
            params,
            [linear_clamp(), linear_clamp()],
            [width, height],
            &varyings,
        )
        .expect("slot mutant");
        assert_eq!((wrong_slots.width, wrong_slots.height), (width, height));
        for (name, mutant) in [
            ("linear_strength", linear_strength),
            ("bool_perspective", bool_perspective),
            ("mask_uv", wrong_mask_uv),
            ("source_wrap", wrong_wrap),
            ("slots", wrong_slots),
        ] {
            assert!(
                max_rgb_difference(&correct, &mutant) >= 8,
                "{name} control must separate by at least 8 LSB at {width}x{height}"
            );
        }
    }
}

#[test]
fn composite_quantizes_raw_then_uses_literal_straight_alpha_factors() {
    let source = RgbaImage {
        width: 1,
        height: 1,
        rgba: vec![200, 100, 50, 128],
    };
    let background = RgbaImage {
        width: 1,
        height: 1,
        rgba: vec![20, 40, 80, 64],
    };
    assert_eq!(
        source_over(&source, &background)
            .expect("composite oracle")
            .rgba,
        [110, 70, 65, 160]
    );
}

#[test]
fn malformed_oracle_inputs_fail_before_sampling() {
    let source = RgbaImage {
        width: 17,
        height: 13,
        rgba: vec![0; 4],
    };
    assert!(source.validate().is_err());
    let source = image(17, 13);
    let params = WaterParams {
        time: 0.0,
        speed: 1.0,
        scale: 1.0,
        strength: 0.1,
        perspective: 0.03,
    };
    assert!(
        water_reference(
            &source,
            &image(7, 5),
            params,
            linear_clamp(),
            linear_clamp(),
            &[]
        )
        .is_err()
    );
}

#[test]
fn pixel_admission_covers_last_border_pixel_and_exact_alpha() {
    let expected = image(17, 13);
    let mut actual = expected.clone();
    let end = actual.rgba.len();
    actual.rgba[end - 4] = actual.rgba[end - 4].wrapping_add(3);
    actual.rgba[3] = actual.rgba[3].wrapping_add(1);
    let comparison = compare_images(
        &actual,
        &expected,
        PixelAdmission {
            max_rgba_error: 2,
            alpha: AlphaAdmission::Exact,
        },
    )
    .expect("complete pixel comparison");
    assert_eq!(comparison.mismatching_channels, 2);
    let first = comparison.first_mismatch.expect("alpha failure recorded");
    assert_eq!((first.x, first.y), (0, 0));
    assert!(comparison.max_abs[0] >= 3);
    assert_eq!(comparison.max_abs[3], 1);
}
