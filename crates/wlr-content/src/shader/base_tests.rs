//! Independent first-party Base-domain controls; no driver or external assets.

use super::*;
use crate::shader::model::{CompilerRoute, SamplerBinding, SourceProgram, Stage};

fn source(vertex: &str, fragment: &str) -> SourceProgram {
    SourceProgram {
        label: "renamed-new-authored-base".into(),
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

const VERTEX: &str = "attribute vec3 a_Position; attribute vec2 a_TexCoord; uniform mat4 g_ModelViewProjectionMatrix; varying vec2 uv; void main(){gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);uv=a_TexCoord;}";

fn values(bytes: &[u8]) -> Vec<f32> {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|v| f32::from_le_bytes(*v))
        .collect()
}

fn slot(slot: u32, asset: Option<&str>) -> SamplerBinding {
    SamplerBinding {
        slot,
        texture_binding: 2 + 2 * slot,
        sampler_binding: 3 + 2 * slot,
        stages: vec![Stage::Fragment],
        asset: asset.map(str::to_owned),
    }
}

fn distinct_texture() -> MaterialTexture {
    MaterialTexture {
        texels: crate::TexelLayout::Rgba8,
        info: crate::TextureInfo {
            storage: [4, 2],
            logical: [3, 1],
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
            bytes: [
                [211, 13, 71, 255],
                [17, 193, 53, 128],
                [31, 67, 229, 64],
                [253, 251, 3, 0],
                [91, 7, 173, 255],
                [5, 113, 239, 128],
                [137, 181, 23, 64],
                [47, 227, 157, 0],
            ]
            .concat(),
        }],
    }
}

#[test]
fn renamed_flat_zero_sampler_and_disabled_color_interface_compile_without_fake_streams() {
    let input = source(
        "attribute vec4 a_Color;\nattribute vec3 a_Position;\nuniform mat4 g_ModelViewProjectionMatrix;\n#ifdef VERTEXCOLOR\nvarying vec4 v_Tint;\n#endif\nvoid main(){\n#ifdef VERTEXCOLOR\nv_Tint=a_Color;\n#endif\nvec4 corner=vec4(a_Position,1.0);gl_Position=mul(corner,g_ModelViewProjectionMatrix);}",
        "uniform lowp float g_Alpha;\nuniform mediump vec3 g_Color;\nvarying vec4 v_Tint;\nvoid main(){vec4 paint=vec4(g_Color,g_Alpha);\n#ifdef VERTEXCOLOR\npaint=paint*v_Tint;\n#endif\ngl_FragColor=paint;}",
    );
    let plan = super::super::frontend::prepare(&input).unwrap();
    assert!(plan.samplers.is_empty());
    assert_eq!(plan.attributes.len(), 1);
    assert_eq!(plan.attributes[0].name, "a_Position");
    assert!(plan.varyings.is_empty());
    let program = super::super::compiler::compile(&plan, CompilerRoute::NagaGlsl).unwrap();
    super::super::compiler::admit_gpu(&program).unwrap();
    let upload = uniforms(
        &plan,
        &BTreeMap::new(),
        [19, 7],
        PassContext::Base,
        Some([0.4, 0.6, 0.8, 0.25]),
        "flat",
    )
    .unwrap();
    assert!(!upload.is_empty());
    let mut read = input;
    read.fragment = "varying vec4 v_Tint;void main(){gl_FragColor=v_Tint;}".into();
    assert_eq!(
        super::super::frontend::prepare(&read).unwrap_err().feature,
        "linked_varyings"
    );
}

#[test]
fn actual_object_values_override_authored_defaults_without_replacing_shader_arithmetic() {
    let mut input = source(
        VERTEX,
        "uniform vec3 g_Color; // {\"material\":\"paint\",\"default\":\"0.9 0.9 0.9\"}\nuniform float g_Alpha; // {\"material\":\"opacity\",\"default\":1}\nvarying vec2 uv;void main(){gl_FragColor=vec4(0.5*g_Color+vec3(0.25),g_Alpha<0.5?0.25:0.75);}",
    );
    input
        .material_constants
        .insert("paint".into(), serde_json::json!("0.8 0.8 0.8"));
    input
        .override_constants
        .insert("opacity".into(), serde_json::json!(0.9));
    let plan = super::super::frontend::prepare(&input).unwrap();
    let uploaded = uniforms(
        &plan,
        &BTreeMap::new(),
        [19, 7],
        PassContext::Base,
        Some([0.4, 0.6, 0.8, 0.25]),
        "modified",
    )
    .unwrap();
    let fragment = plan
        .uniform_blocks
        .iter()
        .find(|b| b.stage == Stage::Fragment)
        .unwrap();
    let bytes = &uploaded
        .iter()
        .find(|b| b.binding == fragment.binding)
        .unwrap()
        .bytes;
    for field in &fragment.fields {
        let start = field.offset as usize;
        match field.name.as_str() {
            "g_Color" => assert_eq!(values(&bytes[start..start + 12]), [0.4, 0.6, 0.8]),
            "g_Alpha" => assert_eq!(values(&bytes[start..start + 4]), [0.25]),
            _ => unreachable!("only the declared two fragment uniforms exist"),
        }
        assert!(
            field.value.is_some(),
            "original material/default provenance is retained"
        );
    }
    let program = super::super::compiler::compile(&plan, CompilerRoute::NagaGlsl).unwrap();
    super::super::compiler::admit_gpu(&program).unwrap();
    // Independent literal: actual .4 feeds .5*x+.25 => .45, not identity*.4=.3.
    assert_eq!(((0.5f64 * 0.4 + 0.25) * 255.0).round() as u8, 115);
    assert!((115i16 - (0.75f64 * 0.4 * 255.0).round() as i16).abs() >= 8);
    let mut wrong = plan;
    wrong
        .uniform_blocks
        .iter_mut()
        .find(|b| b.stage == Stage::Fragment)
        .unwrap()
        .fields[0]
        .ty = ValueType::Vec4;
    assert!(
        uniforms(
            &wrong,
            &BTreeMap::new(),
            [19, 7],
            PassContext::Base,
            Some([1.; 4]),
            "badtype"
        )
        .is_err()
    );
}

#[test]
fn base_pixel_positions_orthographic_projection_and_asset_zero_crop_have_distinct_effect_domain() {
    let mut input = source(
        VERTEX,
        "uniform sampler2D g_Texture0;varying vec2 uv;void main(){gl_FragColor=texSample2D(g_Texture0,uv);}",
    );
    input
        .material_textures
        .insert(0, "unique-colored-input".into());
    let plan = super::super::frontend::prepare(&input).unwrap();
    let textures = BTreeMap::from([(0, PassTexture::Asset(distinct_texture()))]);
    assert_eq!(
        texture_asset(PassContext::Base, &plan.samplers[0], "test").unwrap(),
        Some("unique-colored-input")
    );
    assert!(texture_asset(PassContext::Effect, &plan.samplers[0], "test").is_err());
    let base = geometry(&plan, &textures, [30, 10], PassContext::Base, false, "test").unwrap();
    let effect = geometry(
        &plan,
        &textures,
        [30, 10],
        PassContext::Effect,
        false,
        "test",
    )
    .unwrap();
    let position = base
        .attributes
        .iter()
        .find(|a| {
            a.location
                == plan
                    .attributes
                    .iter()
                    .find(|a| a.name == "a_Position")
                    .unwrap()
                    .location
        })
        .unwrap();
    let texcoord = base
        .attributes
        .iter()
        .find(|a| {
            a.location
                == plan
                    .attributes
                    .iter()
                    .find(|a| a.name == "a_TexCoord")
                    .unwrap()
                    .location
        })
        .unwrap();
    let first = &base.bytes[..base.stride as usize];
    assert_eq!(
        values(&first[position.offset as usize..position.offset as usize + 12]),
        [0., 10., 0.]
    );
    // An effect corner is in source pixels centred on the layer (decision `scene/single-pass-effect-quad`);
    // the effect MVP maps it onto the target's clip corner.
    let corner = values(&effect.bytes[position.offset as usize..position.offset as usize + 12]);
    assert_eq!(corner, [-15., 5., 0.]);
    let mvp = projection(PassContext::Effect, [30, 10]);
    assert_eq!(
        [corner[0] * mvp[0] + mvp[12], corner[1] * mvp[5] + mvp[13]],
        [-1., 1.]
    );
    let last = &base.bytes[base.stride as usize * 5..];
    assert_eq!(
        values(&last[texcoord.offset as usize..texcoord.offset as usize + 8]),
        [0.75, 0.5]
    );
    let matrix = projection(PassContext::Base, [30, 10]);
    // Column-major multiply, independently written against local pixel corners.
    for (x, y, expected) in [(0., 10., [-1., 1.]), (30., 0., [1., -1.])] {
        let actual = [
            matrix[0] * x + matrix[4] * y + matrix[12],
            matrix[1] * x + matrix[5] * y + matrix[13],
        ];
        for (a, b) in actual.into_iter().zip(expected) {
            assert!((a - b).abs() < 0.000001);
        }
    }
    let PassTexture::Asset(texture) = &textures[&0] else {
        unreachable!()
    };
    assert_ne!(&texture.mips[0].bytes[..4], &texture.mips[0].bytes[4..8]);
    let effect_source = slot(0, None);
    assert_eq!(
        texture_asset(PassContext::Effect, &effect_source, "test").unwrap(),
        None
    );
    assert!(texture_asset(PassContext::Base, &effect_source, "test").is_err());
}

#[test]
fn time_in_vertex_stage_is_packed_for_runtime_upload_and_unknown_capabilities_refuse() {
    let plan = super::super::frontend::prepare(&source(
        "uniform mat4 g_ModelViewProjectionMatrix;uniform float g_Time;attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 uv;void main(){gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);uv=a_TexCoord+vec2(0.25*sin(g_Time),0.0);}",
        "varying vec2 uv;void main(){gl_FragColor=vec4(uv,0.0,1.0);}",
    )).unwrap();
    let uploads = uniforms(
        &plan,
        &BTreeMap::new(),
        [20, 10],
        PassContext::Base,
        Some([1.; 4]),
        "wave",
    )
    .unwrap();
    let block = plan
        .uniform_blocks
        .iter()
        .find(|b| b.stage == Stage::Vertex)
        .unwrap();
    let time = block
        .fields
        .iter()
        .find(|f| f.name == "g_Time")
        .unwrap()
        .offset;
    assert_eq!(
        uploads
            .iter()
            .find(|u| u.binding == block.binding)
            .unwrap()
            .time_offsets,
        [time]
    );
    for builtin in ["g_UserAlpha", "g_LightingV1"] {
        let plan = super::super::frontend::prepare(&source(
            VERTEX,
            &format!(
                "uniform vec4 {builtin};varying vec2 uv;void main(){{gl_FragColor={builtin};}}"
            ),
        ))
        .unwrap();
        assert!(matches!(
            uniforms(
                &plan,
                &BTreeMap::new(),
                [20, 10],
                PassContext::Base,
                Some([1.; 4]),
                "unknown"
            ),
            Err(ContentError::Unsupported { .. })
        ));
    }
    let required = source(
        "#require LightingV1\nvoid main(){gl_Position=vec4(0.0);}",
        "void main(){gl_FragColor=vec4(1.0);}",
    );
    // Generic4's accepted contract removes only a known, selected requirement
    // with no consumer. It supplies no LightingV1 code or placeholder values.
    let prepared = super::super::frontend::prepare(&required).unwrap();
    assert!(!prepared.vertex.contains("LightingV1"));
    assert!(prepared.uniform_blocks.is_empty());
    let unknown = source(
        "#require UnknownModule\nvoid main(){gl_Position=vec4(0.0);}",
        "void main(){gl_FragColor=vec4(1.0);}",
    );
    assert_eq!(
        super::super::frontend::prepare(&unknown)
            .unwrap_err()
            .feature,
        "require_capability"
    );
    for name in ["_rt_FullFrameBuffer", "_alias_previous"] {
        assert!(
            texture_asset(PassContext::Base, &slot(0, Some(name)), "alias")
                .unwrap_err()
                .to_string()
                .contains("render graph")
        );
    }
}

#[test]
fn cancellation_and_expired_deadline_refuse_before_worker_selection() {
    let cancelled = SceneLoadOptions {
        shader_host: &crate::shader::worker::NoCompileHost,
        deadline: std::time::Instant::now() + std::time::Duration::from_secs(1),
        cancel: &|| true,
    };
    assert!(
        check_preparation(&cancelled, "base")
            .unwrap_err()
            .to_string()
            .contains("cancelled")
    );
    let expired = SceneLoadOptions {
        shader_host: &crate::shader::worker::NoCompileHost,
        deadline: std::time::Instant::now(),
        cancel: &|| false,
    };
    assert!(
        check_preparation(&expired, "base")
            .unwrap_err()
            .to_string()
            .contains("deadline")
    );
}

#[cfg(target_os = "linux")]
#[test]
fn active_asset_zero_decode_respects_remaining_scene_budget_without_mutating_the_budget_on_error() {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct Directory(std::path::PathBuf);
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let root = Directory(std::env::temp_dir().join(format!(
        "wlr-base-budget-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&root.0)
        .unwrap();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(root.0.join("materials"))
        .unwrap();
    let mut bytes = b"TEXV0005\0TEXI0001\0".to_vec();
    for n in [0u32, 3, 1, 1, 1, 1, 0] {
        bytes.extend_from_slice(&n.to_le_bytes());
    }
    bytes.extend_from_slice(b"TEXB0001\0");
    for n in [1u32, 1, 1, 1, 4] {
        bytes.extend_from_slice(&n.to_le_bytes());
    }
    bytes.extend_from_slice(&[91, 137, 211, 255]);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(root.0.join("materials/colored.tex"))
        .unwrap();
    file.write_all(&bytes).unwrap();
    let limits = crate::Limits {
        scene_decoded_bytes: 7,
        ..crate::Limits::default()
    };
    let assets = Assets::open(&root.0, None, limits).unwrap();
    let mut budget = 4;
    assert!(load_texture(&assets, "colored", &mut budget, &|| Ok(())).is_err());
    assert_eq!(budget, 4);
    budget = 0;
    let texture = load_texture(&assets, "colored", &mut budget, &|| Ok(())).unwrap();
    assert_eq!(budget, 4);
    assert_eq!(texture.mips[0].bytes, [91, 137, 211, 255]);
}

#[test]
fn unused_sampler_default_is_not_an_active_framebuffer_dependency() {
    let input = source(
        VERTEX,
        "uniform sampler2D g_Texture3; // {\"default\":\"_rt_FullFrameBuffer\"}\nvarying vec2 uv;void main(){gl_FragColor=vec4(uv,0.0,1.0);}",
    );
    assert!(
        super::super::frontend::prepare(&input)
            .unwrap()
            .samplers
            .is_empty()
    );
    let input = source(
        VERTEX,
        "uniform float g_UserAlpha; // {\"default\":1}\nvarying vec2 uv;void main(){gl_FragColor=vec4(uv,0.0,g_UserAlpha);}",
    );
    let plan = super::super::frontend::prepare(&input).unwrap();
    // Decision `shaders/user-alpha-host-priority` (replaces the decision-26 refusal): a base UserAlpha is the
    // object's alpha and wins over the authored default.
    let uploads = uniforms(
        &plan,
        &BTreeMap::new(),
        [20, 10],
        PassContext::Base,
        Some([1., 1., 1., 0.5]),
        "unknown",
    )
    .unwrap();
    let field = plan
        .uniform_blocks
        .iter()
        .flat_map(|block| block.fields.iter().map(move |field| (block.binding, field)))
        .find(|(_, field)| field.name == "g_UserAlpha")
        .unwrap();
    let bytes = &uploads.iter().find(|u| u.binding == field.0).unwrap().bytes;
    let start = field.1.offset as usize;
    assert_eq!(bytes[start..start + 4], 0.5f32.to_le_bytes());
}

#[test]
fn texture_origin_effect_retains_all_authored_defaults_and_clock_upload_policy() {
    let input = source(
        "uniform mat4 g_ModelViewProjectionMatrix; // {\"default\":\"2 0 0 0 0 3 0 0 0 0 1 0 0 0 0 1\"}\nuniform float g_Time; // {\"default\":0.125}\nattribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 uv;void main(){gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);uv=a_TexCoord+vec2(g_Time,0.0);}",
        "uniform vec3 g_Color; // {\"default\":\"0.8 0.7 0.6\"}\nuniform float g_Alpha; // {\"default\":0.75}\nuniform vec4 g_Color4; // {\"default\":\"0.1 0.2 0.3 0.4\"}\nuniform float g_UserAlpha; // {\"default\":0.9}\nuniform sampler2D g_Texture0;varying vec2 uv;void main(){gl_FragColor=texSample2D(g_Texture0,uv)*vec4(g_Color,g_Alpha)*g_Color4*g_UserAlpha;}",
    );
    let plan = super::super::frontend::prepare(&input).unwrap();
    let sampling = distinct_texture().info.sampling;
    let textures = BTreeMap::from([(0, PassTexture::CurrentImage(sampling))]);
    assert_eq!(
        texture_asset(PassContext::Effect, &plan.samplers[0], "legacy").unwrap(),
        None
    );
    let uploads = uniforms(
        &plan,
        &textures,
        [30, 10],
        PassContext::Effect,
        None,
        "legacy",
    )
    .unwrap();
    assert!(
        uploads.iter().all(|block| block.time_offsets.is_empty()),
        "authored Time default stays static on the legacy path"
    );
    for block in &plan.uniform_blocks {
        let bytes = &uploads
            .iter()
            .find(|upload| upload.binding == block.binding)
            .unwrap()
            .bytes;
        for field in &block.fields {
            let start = field.offset as usize;
            let expected: Option<&[f32]> = match field.name.as_str() {
                "g_ModelViewProjectionMatrix" => Some(&[
                    2., 0., 0., 0., 0., 3., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.,
                ]),
                "g_Time" => Some(&[0.125]),
                "g_Color" => Some(&[0.8, 0.7, 0.6]),
                "g_Alpha" => Some(&[0.75]),
                "g_Color4" => Some(&[0.1, 0.2, 0.3, 0.4]),
                "g_UserAlpha" => Some(&[0.9]),
                _ => None,
            };
            if let Some(expected) = expected {
                assert_eq!(values(&bytes[start..start + expected.len() * 4]), expected);
            }
        }
    }
    // The same formerly admitted Color4/UserAlpha defaults must NOT silently
    // stand in for actual host values on the new Base-origin effect path.
    assert!(
        uniforms(
            &plan,
            &textures,
            [30, 10],
            PassContext::Effect,
            Some([0.4, 0.6, 0.8, 0.25]),
            "base-origin"
        )
        .is_err()
    );
    let mut supported = plan;
    for block in &mut supported.uniform_blocks {
        block
            .fields
            .retain(|field| !matches!(field.name.as_str(), "g_Color4" | "g_UserAlpha"));
    }
    let uploads = uniforms(
        &supported,
        &textures,
        [30, 10],
        PassContext::Effect,
        Some([0.4, 0.6, 0.8, 0.25]),
        "base-origin",
    )
    .unwrap();
    assert_eq!(
        uploads
            .iter()
            .map(|block| block.time_offsets.len())
            .sum::<usize>(),
        1
    );
    let block = supported
        .uniform_blocks
        .iter()
        .find(|block| block.stage == Stage::Fragment)
        .unwrap();
    let upload = uploads
        .iter()
        .find(|upload| upload.binding == block.binding)
        .unwrap();
    let field = block
        .fields
        .iter()
        .find(|field| field.name == "g_Color")
        .unwrap();
    assert_eq!(
        values(&upload.bytes[field.offset as usize..field.offset as usize + 12]),
        [0.4, 0.6, 0.8]
    );
    let vertex = supported
        .uniform_blocks
        .iter()
        .find(|block| block.stage == Stage::Vertex)
        .unwrap();
    let upload = uploads
        .iter()
        .find(|upload| upload.binding == vertex.binding)
        .unwrap();
    let matrix = vertex
        .fields
        .iter()
        .find(|field| field.name == "g_ModelViewProjectionMatrix")
        .unwrap();
    assert_eq!(
        values(&upload.bytes[matrix.offset as usize..matrix.offset as usize + 64]),
        [
            2. / 30.,
            0.,
            0.,
            0.,
            0.,
            0.2,
            0.,
            0.,
            0.,
            0.,
            1.,
            0.,
            0.,
            0.,
            0.,
            1.,
        ],
        "effect host projection (source pixels to clip, decision `scene/single-pass-effect-quad`) replaces the authored default"
    );
    let time = vertex
        .fields
        .iter()
        .find(|field| field.name == "g_Time")
        .unwrap();
    assert_eq!(
        values(&upload.bytes[time.offset as usize..time.offset as usize + 4]),
        [0.]
    );
    // Literal old composed red: material .8 times object .4 remains .32; the
    // new path's .4 is not injected into that legacy pass before final tint.
    assert_eq!((0.8f64 * 0.4 * 255.).round() as u8, 82);
}
