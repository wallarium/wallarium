//! Driver-free Base resource admission and independent alpha/domain controls.

use super::*;
use wlr_content::shader::model::{InterfaceVar, PipelineInput, ValueType};

fn base() -> AuthoredPass {
    let pipeline = PipelineInput {
        label: "renamed-procedural-base-without-textures".into(),
        vertex: "#version 450\nlayout(location=0)in vec3 a_Position;void main(){gl_Position=vec4(a_Position,1.0);}".into(),
        fragment: "#version 450\nlayout(location=0)out vec4 color;void main(){color=vec4(0.8,0.4,0.2,0.25);}".into(),
        attributes: vec![InterfaceVar { name: "a_Position".into(), ty: ValueType::Vec3, array_len: 1, location: 0 }],
        varyings: Vec::new(), uniform_blocks: Vec::new(), samplers: Vec::new(), closure: Vec::new(),
        combos: BTreeMap::new(), discovered_combos: BTreeMap::new(), source_sha256: String::new(),
    };
    let program = compiler::compile(&pipeline, CompilerRoute::NagaGlsl).unwrap();
    AuthoredPass {
        context: PassContext::Base,
        constant_zero_alpha: false,
        pipeline,
        program,
        uniforms: Vec::new(),
        media_thumbnails: BTreeMap::new(),
        textures: BTreeMap::new(),
        geometry: wlr_content::PassGeometry {
            bytes: [-1f32, -1., 0., 1., -1., 0., 0., 1., 0.]
                .into_iter()
                .flat_map(f32::to_le_bytes)
                .collect(),
            stride: 12,
            vertex_count: 3,
            attributes: vec![PassAttribute {
                location: 0,
                components: 3,
                offset: 0,
            }],
        },
        output_extent: [17, 13],
        output_scale: None,
        source_copy: None,
    }
}

fn image(base: AuthoredPass) -> SceneImage {
    SceneImage {
        pivot: [0.; 2],
        initially_visible: true,
        source: ImageSource::AuthoredBase(Box::new(base)),
        origin: [8.5, 6.5, 0.],
        parallax_depth: [0.; 2],
        perspective: false,
        size: [17., 13.],
        scale: [1.; 3],
        angles: [0.; 3],
        color: [0.4, 0.6, 0.8, 0.25],
        blend_mode: wlr_content::BlendMode::Translucent,
        color_blend_mode: None,
        effects: Vec::new(),
        puppet: None,
        mesh: None,
    }
}

#[test]
fn zero_sampler_base_has_no_dummy_image_and_allocation_budget_is_known_before_any_device() {
    let mut base = base();
    assert_eq!(reserve(&base, false).unwrap(), 17 * 13 * 4 + 3 * 3 * 4);
    assert!(base.textures.is_empty());
    assert!(validate_current(PassContext::Base, false).is_ok());
    assert!(validate_current(PassContext::Base, true).is_err());
    assert!(validate_current(PassContext::Effect, true).is_ok());
    assert!(validate_current(PassContext::Effect, false).is_err());
    base.output_extent = [8193, 1];
    assert!(reserve(&base, false).is_err());
}

#[test]
fn base_cannot_reset_or_receive_current_but_its_result_can_feed_ordered_native_and_authored_effects()
 {
    let mut image = image(base());
    let mut effect = base();
    effect.context = PassContext::Effect;
    image.effects = vec![
        ImageEffect::Tint(wlr_content::Tint {
            mask: None,
            enabled: true,
            color: [0.5, 0.6, 0.7],
            alpha: 0.25,
            blend_mode: 0,
            slot: None,
        }),
        ImageEffect::AuthoredPass(Box::new(effect)),
    ];
    assert!(
        initial_copy(&image).unwrap().is_none(),
        "existing Base output, not a reset of an original texture"
    );
    let ImageEffect::AuthoredPass(effect) = &mut image.effects[1] else {
        unreachable!()
    };
    effect.context = PassContext::Base;
    assert!(initial_copy(&image).is_err());
    let mut pass = base();
    pass.pipeline
        .samplers
        .push(wlr_content::shader::model::SamplerBinding {
            slot: 0,
            texture_binding: 2,
            sampler_binding: 3,
            stages: vec![Stage::Fragment],
            asset: None,
        });
    pass.textures.insert(
        0,
        PassTexture::CurrentImage(TextureSampling {
            address: TextureAddress::ClampToEdge,
            mag: TextureFilter::Linear,
            min: TextureFilter::Linear,
            mip: TextureFilter::Linear,
        }),
    );
    assert!(
        reserve(&pass, false)
            .unwrap_err()
            .to_string()
            .contains("base cannot bind")
    );
}

fn encode(value: f64) -> u8 {
    (value.clamp(0., 1.) * 255.).round() as u8
}

#[test]
fn deferred_blend_transports_raw_straight_alpha_once_and_keeps_the_existing_port_alpha_policy() {
    // Literal mathematical oracle, independent of shaders/resource setup. The
    // extra raw RGBA8 target is quantized before the one final layer operation.
    let source = [0.8f64, 0.4, 0.2, 0.25];
    let destination = [0.2f64, 0.3, 0.4, 0.6];
    let ideal: [f64; 4] = std::array::from_fn(|channel| {
        if channel == 3 {
            source[3] + destination[3] * (1. - source[3])
        } else {
            source[channel] * source[3] + destination[channel] * (1. - source[3])
        }
    });
    for (actual, expected) in ideal.into_iter().zip([0.35, 0.325, 0.35, 0.7]) {
        assert!((actual - expected).abs() < 0.000000001);
    }
    let raw = source.map(encode);
    assert_eq!(raw, [204, 102, 51, 64]);
    let transport = raw.map(|byte| f64::from(byte) / 255.);
    let final_bytes: [u8; 4] = std::array::from_fn(|channel| {
        encode(if channel == 3 {
            transport[3] + destination[3] * (1. - transport[3])
        } else {
            transport[channel] * transport[3] + destination[channel] * (1. - transport[3])
        })
    });
    assert_eq!(final_bytes, [89, 83, 89, 179]);
    let wrong_premultiply =
        encode(transport[0] * transport[3] * transport[3] + destination[0] * (1. - transport[3]));
    assert!(final_bytes[0].abs_diff(wrong_premultiply) >= 8);
    let wrong_alpha_factor =
        encode(transport[3] * transport[3] + destination[3] * (1. - transport[3]));
    assert!(final_bytes[3].abs_diff(wrong_alpha_factor) >= 8);
    assert_eq!(
        wgpu::BlendState::ALPHA_BLENDING.alpha,
        wgpu::BlendComponent::OVER
    );
    assert_eq!(
        super::super::additive_blend().alpha,
        wgpu::BlendComponent::OVER
    );
}
