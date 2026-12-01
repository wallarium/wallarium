//! Synthetic Wallpaper Engine dialect shaders for generic-frontend compatibility relaxations.
//! Each case is a minimal first-party reproduction of a workshop pattern; no
//! authored shader body is copied.
use super::*;
use crate::shader::{compiler, frontend, model::*};

const VERTEX: &str = "attribute vec2 a_TexCoord;attribute vec3 a_Position;uniform mat4 g_ModelViewProjectionMatrix;varying vec2 v_TexCoord;void main(){v_TexCoord=a_TexCoord;vec4 corner=vec4(a_Position,1.0);gl_Position=mul(corner,g_ModelViewProjectionMatrix);}";

fn source(vertex: &str, fragment: &str) -> SourceProgram {
    SourceProgram {
        label: "synthetic-compat".into(),
        vertex: vertex.into(),
        fragment: fragment.into(),
        material_constants: BTreeMap::new(),
        override_constants: BTreeMap::new(),
        material_combos: BTreeMap::new(),
        override_combos: BTreeMap::new(),
        material_textures: BTreeMap::new(),
        override_textures: BTreeMap::new(),
        closure: Vec::new(),
        scripted_constants: Default::default(),
    }
}

fn texture() -> PassTexture {
    PassTexture::Asset(MaterialTexture {
        texels: crate::TexelLayout::Rgba8,
        info: crate::TextureInfo {
            storage: [4, 2],
            logical: [3, 2],
            flags: 3,
            sampling: crate::TextureSampling {
                address: crate::TextureAddress::ClampToEdge,
                mag: crate::TextureFilter::Nearest,
                min: crate::TextureFilter::Nearest,
                mip: crate::TextureFilter::Nearest,
            },
            mip_extents: vec![[4, 2]],
        },
        mips: vec![crate::MaterialLevel {
            width: 4,
            height: 2,
            bytes: vec![128; 32],
        }],
    })
}

/// Slot 0 is the pass source; other slots get a texture only when the
/// pipeline binds a sampler for them, as the scene loader does.
fn textures(pipeline: &PipelineInput) -> BTreeMap<u32, PassTexture> {
    pipeline
        .samplers
        .iter()
        .map(|sampler| (sampler.slot, texture()))
        .collect()
}

fn compile(source: &SourceProgram) -> Result<(PipelineInput, CompiledProgram), SpikeError> {
    let pipeline = frontend::prepare(source)?;
    let policies = sampling_policies(&pipeline, &textures(&pipeline), [4, 2], "compat").unwrap();
    let program = compiler::compile_with_sampling(&pipeline, &policies)?;
    compiler::admit_gpu(&program)?;
    Ok((pipeline, program))
}

fn uploaded(pipeline: &PipelineInput, program: &CompiledProgram) -> Vec<PreparedUniform> {
    uniforms_with_plan(
        pipeline,
        Some(program),
        &textures(pipeline),
        [4, 2],
        PassContext::Effect,
        None,
        None,
        Scripted::NONE,
        "compat",
    )
    .unwrap()
}

fn field<'a>(
    pipeline: &PipelineInput,
    uploads: &'a [PreparedUniform],
    name: &str,
) -> Option<&'a [u8]> {
    pipeline.uniform_blocks.iter().find_map(|block| {
        let field = block.fields.iter().find(|field| field.name == name)?;
        let upload = uploads
            .iter()
            .find(|upload| upload.binding == block.binding)?;
        let start = field.offset as usize;
        upload.bytes.get(start..start + 16)
    })
}

fn floats(bytes: &[u8]) -> Vec<f32> {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| f32::from_le_bytes(*chunk))
        .collect()
}

#[test]
fn one_mip_linear_tex_and_raw_masks_use_hardware_sampling() {
    let fragment = "uniform sampler2D g_Texture1;varying vec2 v_TexCoord;void main(){gl_FragColor=vec4(1.0,1.0,1.0,texSample2D(g_Texture1,v_TexCoord).r);}";
    let mut authored = source(VERTEX, fragment);
    authored
        .material_textures
        .insert(1, "first-party-mask".into());
    let pipeline = frontend::prepare(&authored).unwrap();
    let [mask] = pipeline.samplers.as_slice() else {
        panic!("only the mask sampler should be planned");
    };
    assert_eq!((mask.slot, mask.texture_binding), (1, 4));

    // RGBA8, clamp with interpolation, 3×2, one uncompressed mip.
    let mut tex = b"TEXV0005\0TEXI0001\0".to_vec();
    for value in [0u32, 2, 3, 2, 3, 2, 0] {
        tex.extend_from_slice(&value.to_le_bytes());
    }
    tex.extend_from_slice(b"TEXB0001\0");
    for value in [1u32, 1, 3, 2, 24] {
        tex.extend_from_slice(&value.to_le_bytes());
    }
    tex.extend_from_slice(&[128; 24]);
    let asset = crate::texture::decode_material_page(
        &tex,
        "first-party-mask.tex",
        crate::Limits::default(),
        None,
    )
    .expect("valid one-mip TEX fixture");
    let raw = RawImageSource::new(
        crate::RawImage::Static(crate::DecodedImage {
            width: 3,
            height: 2,
            rgba: vec![128; 24],
        }),
        crate::TextureSampling {
            address: crate::TextureAddress::ClampToEdge,
            mag: crate::TextureFilter::Linear,
            min: crate::TextureFilter::Linear,
            mip: crate::TextureFilter::Linear,
        },
    );
    for (label, texture) in [
        ("TEX", PassTexture::Asset(asset)),
        ("Raw", PassTexture::Raw(raw)),
    ] {
        let textures = BTreeMap::from([(mask.slot, texture)]);
        let policies = sampling_policies(&pipeline, &textures, [4, 2], label).unwrap();
        let policy = &policies[0];
        assert_eq!(policy.mip_count, 1, "{label}");
        assert_eq!(
            (policy.mag, policy.min),
            (SamplingFilter::Linear, SamplingFilter::Linear),
            "{label}"
        );
        let program = compiler::compile_with_sampling(&pipeline, &policies).unwrap();
        let module = naga::front::wgsl::parse_str(&program.fragment.wgsl).unwrap();
        compiler::assert_hardware_sample(&module, mask.texture_binding);
    }
}

/// twirl/swing/reflection shape: the mask sampler and its resolution are read
/// only under `MASK`, but the resolution stays declared without it.
#[test]
fn declared_but_unread_mask_resolution_binds_no_sampler() {
    let vertex = "uniform mat4 g_ModelViewProjectionMatrix;uniform vec4 g_Texture1Resolution;attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 v_TexCoord;\n#if MASK == 1\nvarying vec2 v_Mask;\n#endif\nvoid main(){gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);v_TexCoord=a_TexCoord;\n#if MASK == 1\nv_Mask=a_TexCoord*g_Texture1Resolution.zw/g_Texture1Resolution.xy;\n#endif\n}";
    let fragment = "uniform sampler2D g_Texture0;\nuniform sampler2D g_Texture1; // {\"combo\":\"MASK\",\"mode\":\"opacitymask\"}\nvarying vec2 v_TexCoord;\n#if MASK == 1\nvarying vec2 v_Mask;\n#endif\nvoid main(){gl_FragColor=texSample2D(g_Texture0,v_TexCoord);\n#if MASK == 1\ngl_FragColor.a*=texSample2D(g_Texture1,v_Mask).r;\n#endif\n}";
    let (pipeline, program) = compile(&source(vertex, fragment)).unwrap();
    assert_eq!(
        pipeline.samplers.iter().map(|s| s.slot).collect::<Vec<_>>(),
        [0]
    );
    uploaded(&pipeline, &program);

    // With a mask texture the combo turns on and slot 1 is bound as before.
    let mut masked = source(vertex, fragment);
    masked.override_textures.insert(1, "masks/m".into());
    let (pipeline, _) = compile(&masked).unwrap();
    assert_eq!(
        pipeline.samplers.iter().map(|s| s.slot).collect::<Vec<_>>(),
        [0, 1]
    );
}

/// blur_combine shape: the vertex stage always reads the mask resolution, the
/// fragment samples the mask only under `MASK`. GL leaves the uniform at zero.
#[test]
fn read_resolution_of_an_unread_assetless_slot_is_zero() {
    let vertex = "uniform mat4 g_ModelViewProjectionMatrix;uniform vec4 g_Texture1Resolution;attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec4 v_TexCoord;void main(){gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);v_TexCoord=vec4(a_TexCoord,a_TexCoord*g_Texture1Resolution.zw);}";
    let fragment = "uniform sampler2D g_Texture0;\nuniform sampler2D g_Texture1; // {\"combo\":\"MASK\"}\nvarying vec4 v_TexCoord;void main(){gl_FragColor=texSample2D(g_Texture0,v_TexCoord.xy);\n#if MASK\ngl_FragColor.a*=texSample2D(g_Texture1,v_TexCoord.zw).r;\n#endif\n}";
    let (pipeline, program) = compile(&source(vertex, fragment)).unwrap();
    assert_eq!(
        pipeline.samplers.iter().map(|s| s.slot).collect::<Vec<_>>(),
        [0]
    );
    let uploads = uploaded(&pipeline, &program);
    assert_eq!(
        floats(field(&pipeline, &uploads, "g_Texture1Resolution").unwrap()),
        [0.0; 4]
    );

    // A sampler that is read but has neither texture nor default stays refused.
    let strict = "uniform sampler2D g_Texture0;uniform sampler2D g_Texture1;varying vec4 v_TexCoord;void main(){gl_FragColor=texSample2D(g_Texture0,v_TexCoord.xy)*texSample2D(g_Texture1,v_TexCoord.zw);}";
    assert_eq!(
        compile(&source(vertex, strict)).unwrap_err().feature,
        "missing_sampler_asset"
    );
    // A default from the annotation binds it, and its resolution is real.
    let defaulted = "uniform sampler2D g_Texture0;\nuniform sampler2D g_Texture1; // {\"default\":\"util/white\"}\nvarying vec4 v_TexCoord;void main(){gl_FragColor=texSample2D(g_Texture0,v_TexCoord.xy);}";
    let (pipeline, program) = compile(&source(vertex, defaulted)).unwrap();
    assert_eq!(pipeline.samplers[1].asset.as_deref(), Some("util/white"));
    let uploads = uploaded(&pipeline, &program);
    assert_eq!(
        floats(field(&pipeline, &uploads, "g_Texture1Resolution").unwrap()),
        [4.0, 2.0, 3.0, 2.0]
    );
}

/// Simple_Audio_Bars shape: comma-separated vector defaults.
#[test]
fn comma_separated_vector_defaults_are_numbers() {
    let fragment = "uniform sampler2D g_Texture0;\nuniform vec2 u_Bounds; // {\"default\":\"0.0, 360.0\",\"material\":\"bounds\"}\nvarying vec2 v_TexCoord;void main(){gl_FragColor=texSample2D(g_Texture0,v_TexCoord)*u_Bounds.y;}";
    let (pipeline, program) = compile(&source(VERTEX, fragment)).unwrap();
    let uploads = uploaded(&pipeline, &program);
    let bytes = field(&pipeline, &uploads, "u_Bounds").unwrap();
    assert_eq!(floats(&bytes[..8]), [0.0, 360.0]);
    for malformed in ["0.0,,1.0", "0.0, ", ",1 2", "1 2, 3"] {
        let fragment = format!(
            "uniform sampler2D g_Texture0;\nuniform vec2 u_Bounds; // {{\"default\":\"{malformed}\",\"material\":\"bounds\"}}\nvarying vec2 v_TexCoord;void main(){{gl_FragColor=texSample2D(g_Texture0,v_TexCoord)*u_Bounds.y;}}"
        );
        let error = compile(&source(VERTEX, &fragment)).unwrap_err();
        assert!(
            ["constant_number", "constant_arity_or_range"].contains(&error.feature.as_str()),
            "{malformed}: {error}"
        );
    }
}

/// shift_hue shape: `"range":[0,01]` is not strict JSON, but WE reads it.
#[test]
fn annotation_numbers_with_leading_zeros_keep_their_material_key() {
    let fragment = "uniform sampler2D g_Texture0;\nuniform float u_Speed; // {\"material\":\"Speed\",\"default\":1,\"range\":[0,01],\"label\":\"a 01 b\"}\nvarying vec2 v_TexCoord;void main(){gl_FragColor=texSample2D(g_Texture0,v_TexCoord)*u_Speed;}";
    let mut authored = source(VERTEX, fragment);
    authored
        .override_constants
        .insert("Speed".into(), serde_json::json!(0.5));
    let (pipeline, program) = compile(&authored).unwrap();
    let uploads = uploaded(&pipeline, &program);
    assert_eq!(
        floats(&field(&pipeline, &uploads, "u_Speed").unwrap()[..4]),
        [0.5]
    );
}

/// oscilloscope shape: a runtime uniform member in `#if` is the undefined 0.
#[test]
fn uniform_members_in_conditional_directives_evaluate_as_zero() {
    let fragment = "uniform sampler2D g_Texture0;uniform vec4 g_Texture0Resolution;varying vec2 v_TexCoord;\n#if g_Texture0Resolution.x < g_Texture0Resolution . y\n#define K 2.0\n#elif 1\n#define K 3.0\n#endif\nvoid main(){gl_FragColor=texSample2D(g_Texture0,v_TexCoord)*K;}";
    let (pipeline, _) = compile(&source(VERTEX, fragment)).unwrap();
    assert!(
        pipeline.fragment.contains("3.0"),
        "0 < 0 is false, the #elif branch is taken"
    );
}

/// shift_hue/blurprecise neighbors: requirement metadata is editor-only.
#[test]
fn sampler_requirement_metadata_does_not_refuse_an_active_sampler() {
    let fragment = "uniform sampler2D g_Texture0;\nuniform sampler2D g_Texture1; // {\"combo\":\"NORMALMAP\",\"requireany\":true,\"require\":{\"LIGHTING\":1}}\nvarying vec2 v_TexCoord;void main(){gl_FragColor=texSample2D(g_Texture0,v_TexCoord)+texSample2D(g_Texture1,v_TexCoord);}";
    let mut authored = source(VERTEX, fragment);
    authored.material_textures.insert(1, "normal".into());
    let (pipeline, _) = compile(&authored).unwrap();
    assert_eq!(pipeline.samplers[1].asset.as_deref(), Some("normal"));
}

/// vhstest shape: HLSL truncates a float array index.
#[test]
fn float_array_index_is_truncated_like_hlsl() {
    let fragment = "uniform sampler2D g_Texture0;uniform float g_AudioSpectrum16Left[16];\nuniform float u_Pick; // {\"material\":\"pick\",\"default\":1}\nvarying vec2 v_TexCoord;void main(){gl_FragColor=texSample2D(g_Texture0,v_TexCoord)*g_AudioSpectrum16Left[u_Pick]+g_AudioSpectrum16Left[0];}";
    compile(&source(VERTEX, fragment)).unwrap();
}

/// rounded_mask shape: HLSL converts a float initializer of an `int` local.
#[test]
fn float_initializer_of_int_local_is_converted_like_hlsl() {
    let fragment = "uniform sampler2D g_Texture0;varying vec2 v_TexCoord;float pick(float a,float b){int k=step(a,0.5)*step(b,0.5);return k*a+(1-k)*b;}void main(){gl_FragColor=texSample2D(g_Texture0,v_TexCoord)*pick(v_TexCoord.x,v_TexCoord.y);}";
    compile(&source(VERTEX, fragment)).unwrap();
}

/// Simple_Audio_Bars (2779107487 copy) shape: a float `%` initializes a `uint`
/// local that then indexes a 32-band spectrum.
#[test]
fn float_remainder_initializer_of_uint_local_is_converted_like_hlsl() {
    let fragment = "uniform sampler2D g_Texture0;uniform float g_AudioSpectrum32Left[32];\nuniform float u_BarCount; // {\"material\":\"bars\",\"default\":32}\nvarying vec2 v_TexCoord;void main(){float frequency=floor(v_TexCoord.x*u_BarCount)/u_BarCount*32;uint barFreq1=frequency % 32;uint barFreq2=(barFreq1+1) % 32;gl_FragColor=texSample2D(g_Texture0,v_TexCoord)*(g_AudioSpectrum32Left[barFreq1]+g_AudioSpectrum32Left[barFreq2]);}";
    let (_, program) = compile(&source(VERTEX, fragment)).unwrap();
    assert!(program.fragment.wgsl.contains('%'));
}

/// shift_hue shape: `albedo.rgb = mix(albedo, hsv, mask)` truncates like HLSL
/// `lerp`; same-size `mix`/`lerp` keep the builtin.
#[test]
fn mixed_size_mix_truncates_like_hlsl_lerp() {
    let fragment = "uniform sampler2D g_Texture0;varying vec2 v_TexCoord;void main(){vec4 albedo=texSample2D(g_Texture0,v_TexCoord);vec3 hsv=albedo.bgr;albedo.rgb=mix(albedo,hsv,0.5);albedo.rg=lerp(albedo.rg,albedo.ba,0.25);gl_FragColor=mix(albedo,vec4(1.0),v_TexCoord.x);}";
    compile(&source(VERTEX, fragment)).unwrap();
}

/// Simple_Audio_Bars (3608337642) vertex shape: one `#endif` more than open
/// blocks after the last conditional of `main`.
#[test]
fn stray_endif_after_the_last_block_is_ignored() {
    let vertex = "uniform mat4 g_ModelViewProjectionMatrix;attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 v_TexCoord;\nvoid main(){v_TexCoord=a_TexCoord;\n#if MODE == 1\nv_TexCoord.x*=2.0;\n#endif\n\n#endif\ngl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);}";
    let fragment = "uniform sampler2D g_Texture0;varying vec2 v_TexCoord;void main(){gl_FragColor=texSample2D(g_Texture0,v_TexCoord);}";
    compile(&source(vertex, fragment)).unwrap();
    let stray_else = vertex.replace("\n\n#endif\n", "\n#else\n");
    assert_eq!(
        compile(&source(&stray_else, fragment)).unwrap_err().feature,
        "preprocessor"
    );
}

/// Simple_Audio_Bars (2779107487 copy, `ANTIALIAS 0`) shape: an `int` bar
/// mask multiplied by float and bool factors, then read as float.
#[test]
fn integer_compound_assignment_with_float_and_bool_sides_compiles() {
    let fragment = "uniform sampler2D g_Texture0;varying vec2 v_TexCoord;void main(){int bar=step(1-v_TexCoord.y,0.5);bar*=1.0-step(1.0-v_TexCoord.y,0.25);bar*=v_TexCoord.x>0.0&&v_TexCoord.x<1.0;int count=2;count+=1;float alpha=bar*0.5;gl_FragColor=texSample2D(g_Texture0,v_TexCoord)*alpha*float(count);}";
    let (pipeline, program) = compile(&source(VERTEX, fragment)).unwrap();
    assert!(
        pipeline
            .fragment
            .contains("bar = int ( float ( bar ) * float ( 1.0 - step")
    );
    assert!(pipeline.fragment.contains("count += 1 ;"));
    assert!(program.fragment.wgsl.contains("i32("));
}

/// Simple_Audio_Bars (3608337642, side and circle shapes) shape: the fragment
/// rewrites its input varying like an HLSL local, and a float component is
/// incremented by a comparison.
#[test]
fn written_fragment_input_and_bool_increment_compile() {
    let fragment = "uniform sampler2D g_Texture0;varying vec2 v_TexCoord;void main(){v_TexCoord=v_TexCoord.yx;v_TexCoord.y=1.0-v_TexCoord.y;vec2 c=v_TexCoord;c.x+=c.y-0.5<0.0;float bar=1.0;bar*=c.x>0.0&&c.x<1.0;gl_FragColor=texSample2D(g_Texture0,v_TexCoord)*bar;}";
    let (pipeline, _) = compile(&source(VERTEX, fragment)).unwrap();
    assert!(pipeline.fragment.contains("in vec2 _we_in_v_TexCoord;"));
    assert!(pipeline.fragment.contains("v_TexCoord=_we_in_v_TexCoord;"));
    // An input that is only read keeps its declaration.
    let read_only = compile(&source(VERTEX, "uniform sampler2D g_Texture0;varying vec2 v_TexCoord;void main(){gl_FragColor=texSample2D(g_Texture0,v_TexCoord);}")).unwrap().0;
    assert!(!read_only.fragment.contains("_we_in_"));
}

/// audio_responsive_oscilloscope (2799421411) shape: a combo is the whole
/// condition of `?:` and of `if`.
#[test]
fn combo_literal_condition_compiles_as_bool() {
    let fragment = "// [COMBO] {\"material\":\"m\",\"combo\":\"MOVE\",\"type\":\"options\",\"default\":0}\nuniform sampler2D g_Texture0;varying vec2 v_TexCoord;\nuniform float u_position; // {\"material\":\"p\",\"default\":0.25}\nvoid main(){float value=0.0;value+=MOVE?u_position:0.5;if(MOVE){value=1.0;}gl_FragColor=texSample2D(g_Texture0,v_TexCoord)*value;}";
    compile(&source(VERTEX, fragment)).unwrap();
}

/// audio_responsive_oscilloscope (2799421411) shape: 32 scalar varyings,
/// written and read with a dynamic loop index in both stages.
#[test]
fn scalar_varying_array_is_packed_into_vec4_slots() {
    let vertex = "uniform mat4 g_ModelViewProjectionMatrix;uniform float g_AudioSpectrum32Left[32];attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec4 v_TexCoord;varying float level[RESOLUTION];\nvoid main(){for(int i=0;i<RESOLUTION;i++){level[i]=pow(g_AudioSpectrum32Left[i],2.0);}\ngl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);v_TexCoord=vec4(a_TexCoord,a_TexCoord);}";
    let fragment = "// [COMBO] {\"material\":\"r\",\"combo\":\"RESOLUTION\",\"type\":\"options\",\"default\":32}\nuniform sampler2D g_Texture0;varying vec4 v_TexCoord;varying float level[RESOLUTION];void main(){float sum=0.0;for(int i=0;i<RESOLUTION;i++){sum+=level[i]*v_TexCoord.x;}gl_FragColor=texSample2D(g_Texture0,v_TexCoord.xy)*(sum+level[31]);}";
    let (pipeline, program) = compile(&source(vertex, fragment)).unwrap();
    let names: Vec<_> = pipeline.varyings.iter().map(|v| v.name.as_str()).collect();
    assert_eq!(names.len(), 9, "{names:?}");
    assert_eq!(names[8], "_we_p_level_7");
    assert!(pipeline.vertex.contains(
        "_we_p_level_7=vec4(_we_va_level[28],_we_va_level[29],_we_va_level[30],_we_va_level[31]);"
    ));
    assert!(
        pipeline
            .fragment
            .contains("_we_va_level[31]=_we_p_level_7.w;")
    );
    for wgsl in [&program.vertex.wgsl, &program.fragment.wgsl] {
        assert!(wgsl.contains("@location(8)"), "{wgsl}");
        assert!(!wgsl.contains("@location(9)"), "{wgsl}");
    }
    // 64 scalars fill all 16 locations; with `v_TexCoord` they do not fit.
    let wide = |stage: &str| stage.replace("RESOLUTION]", "64]");
    assert_eq!(
        compile(&source(&wide(vertex), &wide(fragment)))
            .unwrap_err()
            .feature,
        "interface_locations"
    );
}

/// tone_mapping (2812601803) shape: HLSL broadcasts a scalar `pow` operand;
/// same-type and literal-exponent calls keep the builtin.
#[test]
fn mixed_scalar_vector_pow_broadcasts_like_hlsl() {
    let fragment = "uniform sampler2D g_Texture0;varying vec2 v_TexCoord;\nuniform float u_Sat; // {\"material\":\"s\",\"default\":1}\nvoid main(){vec3 c=texSample2D(g_Texture0,v_TexCoord).rgb;float luma=dot(c,vec3(0.2126,0.7152,0.0722))+0.001;c=pow(c/luma,u_Sat)+pow(2.0,c)+pow(c,c)+vec3(pow(luma,2.0));gl_FragColor=vec4(c,1.0);}";
    compile(&source(VERTEX, fragment)).unwrap();
}

/// sharpen_filter (2798696916) shape: a `float`/`vec3` local initialized with
/// a whole texture sample keeps the leading components, as HLSL truncation does.
#[test]
fn scalar_local_initialized_by_a_sample_truncates_like_hlsl() {
    let fragment = "// [COMBO] {\"material\":\"i\",\"combo\":\"INVERT\",\"type\":\"options\",\"default\":0}\nuniform sampler2D g_Texture0;\nuniform sampler2D g_Texture1; // {\"default\":\"util/white\"}\nvarying vec2 v_TexCoord;void main(){vec4 albedo=texSample2D(g_Texture0,v_TexCoord);float mask=texSample2D(g_Texture1,v_TexCoord);float lod=texSample2DLod(g_Texture0,v_TexCoord*(1.0),0.0);float red=texSample2D(g_Texture0,v_TexCoord).r;vec3 rgb=texSample2D(g_Texture0,v_TexCoord);mask=INVERT?1-mask:mask;gl_FragColor=albedo*(mask+lod+red)+vec4(rgb,0.0);}";
    let (pipeline, _) = compile(&source(VERTEX, fragment)).unwrap();
    assert!(
        pipeline
            .fragment
            .contains("_we_sampler1) , v_TexCoord ) . x ;"),
        "{}",
        pipeline.fragment
    );
    assert!(pipeline.fragment.contains("0.0 ) . x ;"));
    // Explicit swizzles and vector locals are untouched.
    assert!(pipeline.fragment.contains(". r ;"));
    assert!(!pipeline.fragment.contains(". r . x"));
    assert_eq!(pipeline.fragment.matches(" . x ;").count(), 2);
    // cutout_vignette (2138904733) shape: `vec3 albedo = texSample2D(…)`.
    assert_eq!(pipeline.fragment.matches(" . xyz ;").count(), 1);
}

const VERTEX3: &str = "uniform mat4 g_ModelViewProjectionMatrix;attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec3 v_TexCoord;void main(){gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);v_TexCoord=vec3(a_TexCoord,0.0);}";

/// cutout_vignette (2138904733) shape: `vec3 − vec2` is a `vec2` operation
/// in HLSL; naga's own operand types place the narrowing swizzle.
#[test]
fn mixed_width_vector_operation_narrows_like_hlsl() {
    let fragment = "uniform sampler2D g_Texture0;varying vec3 v_TexCoord;\nuniform float u_offset; // {\"material\":\"o\",\"default\":0.5}\nvoid main(){vec4 albedo=texSample2D(g_Texture0,v_TexCoord.xy);float scale=pow(length(abs(v_TexCoord-CAST2(u_offset))*1.0),3.0);vec2 back=CAST2(u_offset)+v_TexCoord;gl_FragColor=albedo*scale+vec4(back,0.0,0.0);}";
    let (_, program) = compile(&source(VERTEX3, fragment)).unwrap();
    // Both operations run at two components; nothing reads a third.
    let wgsl = &program.fragment.wgsl;
    assert!(wgsl.matches(".xy").count() >= 2, "{wgsl}");
}

/// chromatic_aberration (2423877731) shape: a vec4 sample coordinate, a vec2
/// stored into a float, `vec2 − vec4`, a vec4 initializer of a vec3 local,
/// and fragment varyings no vertex output produces, each shadowed by a local.
#[test]
fn chromatic_aberration_shape_compiles_like_hlsl() {
    let vertex = "uniform mat4 g_ModelViewProjectionMatrix;attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec4 v_TexCoord;void main(){gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);v_TexCoord.xy=a_TexCoord;}";
    let fragment = "uniform sampler2D g_Texture0;\nuniform vec2 u_p; // {\"material\":\"p\",\"default\":\"0.5 0.5\"}\nuniform float u_r; // {\"material\":\"r\",\"default\":0.01}\nvarying vec4 v_TexCoord;varying vec4 rValue;varying vec4 timer;void main(){vec4 scene=texSample2D(g_Texture0,v_TexCoord);vec4 timer=texSample2D(g_Texture0,v_TexCoord);float pointer=u_p*u_r;vec4 rValue=texSample2D(g_Texture0,v_TexCoord.xy-(u_r*timer+pointer));vec3 finalColor=vec4(rValue.r,scene.g,scene.b,0.1);gl_FragColor=vec4(finalColor,scene.a);}";
    let (pipeline, program) = compile(&source(vertex, fragment)).unwrap();
    let names: Vec<_> = pipeline.varyings.iter().map(|v| v.name.as_str()).collect();
    assert_eq!(names, ["v_TexCoord"]);
    assert_eq!(program.fragment.inputs.len(), 1);
    // A producer-less input that IS read (before its shadowing local) stays strict.
    let read = fragment.replace(
        "vec4 timer=texSample2D",
        "vec4 early=timer;vec4 timer=texSample2D",
    );
    assert_eq!(
        compile(&source(vertex, &read)).unwrap_err().feature,
        "linked_varyings"
    );
}

/// color_grading (2795521260) shape: the vertex writes `vec4 v_TexCoord`,
/// the fragment declares `vec2 v_TexCoord` and reads its leading components.
#[test]
fn narrower_fragment_input_reads_leading_components() {
    let vertex = "uniform mat4 g_ModelViewProjectionMatrix;attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec4 v_TexCoord;void main(){v_TexCoord=vec4(a_TexCoord,vec2(1.0)-a_TexCoord);gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);}";
    let (pipeline, program) = compile(&source(vertex, VERTEX_FRAGMENT_VEC2)).unwrap();
    assert!(pipeline.fragment.contains("in vec4 _we_in_v_TexCoord;"));
    assert!(
        pipeline
            .fragment
            .contains("v_TexCoord=_we_in_v_TexCoord.xy;")
    );
    assert_eq!(program.fragment.inputs.len(), 1);
    // A wider fragment input than its producer stays a link error.
    let wider = VERTEX_FRAGMENT_VEC2
        .replace("varying vec2", "varying vec4")
        .replace("v_TexCoord)", "v_TexCoord.xy)");
    assert_eq!(
        compile(&source(VERTEX, &wider)).unwrap_err().feature,
        "linked_varying_type"
    );
}
const VERTEX_FRAGMENT_VEC2: &str = "uniform sampler2D g_Texture0;varying vec2 v_TexCoord;void main(){gl_FragColor=texSample2D(g_Texture0,v_TexCoord);}";
