//! Typed first-party upload/initializer controls, not public asset admission.
use super::*;
use crate::{LiveSource, Params, SCENE_GPU_PROFILE_BYTES, SceneRenderer, readback};
use std::time::Duration;
use wlr_content::{BlendMode, Scene, Tint};

fn scene(images: Vec<SceneImage>, size: [u32; 2]) -> Scene {
    Scene {
        width: size[0],
        height: size[1],
        clear_color: [0.; 4],
        images,
        particles: vec![],
        particle_atlases: vec![],
        sounds: vec![],
        property_animations: Vec::new(),
        property_modules: vec![],
        draw_order: None,
        bloom: None,
        parallax: None,
        camera_zoom: wlr_content::CameraZoom::ONE,
        shake: None,
    }
}
fn image(source: ImageSource, size: [u32; 2], effects: Vec<ImageEffect>) -> SceneImage {
    SceneImage {
        pivot: [0.; 2],
        initially_visible: true,
        source,
        origin: [size[0] as f32 * 0.5, size[1] as f32 * 0.5, 0.],
        parallax_depth: [0.; 2],
        perspective: false,
        size: [size[0] as f32, size[1] as f32],
        scale: [1.; 3],
        angles: [0.; 3],
        color: [1.; 4],
        blend_mode: BlendMode::Opaque,
        color_blend_mode: None,
        effects,
        puppet: None,
        mesh: None,
    }
}
fn pass(indirect: bool, repeat: bool) -> AuthoredPass {
    let mut pass = super::tests::ready();
    pass.context = PassContext::Base;
    pass.output_extent = [8, 4];
    pass.geometry.bytes = [
        [-1., -1., 0., 0., 1.],
        [-1., 1., 0., 0., 0.],
        [1., 1., 0., 1., 0.],
        [-1., -1., 0., 0., 1.],
        [1., 1., 0., 1., 0.],
        [1., -1., 0., 1., 1.],
    ]
    .into_iter()
    .flatten()
    .flat_map(f32::to_le_bytes)
    .collect();
    let helper = if indirect {
        "fn channel(v:vec4<f32>)->f32{return v.r;}"
    } else {
        ""
    };
    let extract = |operation: &str| {
        if indirect {
            format!("channel({operation})")
        } else {
            format!("({operation}).r")
        }
    };
    pass.program.fragment.wgsl = format!(
        r#"
@group(0) @binding(4) var image:texture_2d<f32>;
@group(0) @binding(5) var sampling:sampler;
{helper}
@fragment fn fs(@location(0) uv:vec2<f32>)->@location(0)vec4<f32>{{
let a={};
let b={};
let c={};
let size=textureDimensions(image,1);
let levels=textureNumLevels(image);
let red=(a+b+c+f32(size.x+size.y+levels)/255.)*0.25;
return vec4(red,red,red,1.);
}}
"#,
        extract("textureSample(image,sampling,uv*1.5-vec2(0.25))"),
        extract("textureSampleLevel(image,sampling,uv*0.5+vec2(0.125),1.25)"),
        extract("textureLoad(image,vec2<i32>(1,0),1)")
    );
    pass.program.fragment.entry_point = "fs".into();
    let PassTexture::Asset(texture) = pass.textures.get_mut(&1).unwrap() else {
        unreachable!()
    };
    texture.info.logical = [8, 4];
    texture.info.flags = if repeat { 0 } else { 2 };
    texture.info.sampling.address = if repeat {
        TextureAddress::Repeat
    } else {
        TextureAddress::ClampToEdge
    };
    for (level, mip) in texture.mips.iter_mut().enumerate() {
        for y in 0..mip.height {
            for x in 0..mip.width {
                let at = ((y * mip.width + x) * 4) as usize;
                mip.bytes[at..at + 4].copy_from_slice(&[
                    16 + (x * 3 + y * 5 + level as u32 * 17) as u8 * 4,
                    201 - x as u8,
                    7 + level as u8 * 31,
                    17 + y as u8,
                ]);
            }
        }
    }
    compiler::admit_gpu(&pass.program).unwrap();
    pass
}

fn live_pixels([width, height]: [u32; 2], rgb: [u8; 3]) -> wlr_content::DecodedImage {
    wlr_content::DecodedImage {
        width,
        height,
        rgba: [rgb[0], rgb[1], rgb[2], 255].repeat((width * height) as usize),
    }
}

fn raster_source(extent: [u32; 2]) -> ImageSource {
    ImageSource::TextureWithInfo {
        image: live_pixels(extent, [15, 45, 75]).into(),
        copy: SourceCopy {
            info: TextureInfo {
                storage: extent,
                logical: extent,
                mip_extents: vec![extent],
                ..super::tests::info()
            },
            texels: TexelLayout::Rgba8,
        },
    }
}

fn masked_canvas(extent: [u32; 2]) -> SceneImage {
    let mut effect = pass(false, false);
    effect.context = PassContext::Effect;
    effect.output_extent = extent;
    image(
        raster_source(extent),
        extent,
        vec![ImageEffect::AuthoredPass(Box::new(effect))],
    )
}

#[test]
fn live_texture_replacement_reserves_the_peak_and_keeps_the_old_draw_on_refusal() {
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let extent = [8, 4];
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let pixels = live_pixels([10, 4], [215, 245, 175]);
    let source = ImageSource::Texture(live_pixels(extent, [15, 45, 75]));
    let scene = scene(vec![image(source, extent, Vec::new())], extent);
    let mut renderer = SceneRenderer::new(&gpu, &scene, format).unwrap();
    let bytes = renderer.prepared_gpu_bytes();
    let final_bytes = bytes - rgba_bytes(extent).unwrap() + pixels.rgba.len() as u64;
    let uploads = renderer.source_upload_count();
    let before = renderer.capture(&gpu, extent, Duration::ZERO, 0).unwrap();

    renderer.set_live_external_gpu_bytes(SCENE_GPU_PROFILE_BYTES - final_bytes);
    assert!(
        renderer
            .replace_image_texture(&gpu, 0, &pixels)
            .unwrap_err()
            .to_string()
            .contains("GPU profile")
    );
    assert_eq!(renderer.prepared_gpu_bytes(), bytes);
    assert_eq!(renderer.source_upload_count(), uploads);
    assert_eq!(renderer.image_texture_extent(0), Some(extent));
    assert_eq!(
        renderer.capture(&gpu, extent, Duration::ZERO, 0).unwrap(),
        before
    );

    renderer
        .set_live_external_gpu_bytes(SCENE_GPU_PROFILE_BYTES - bytes - pixels.rgba.len() as u64);
    renderer.replace_image_texture(&gpu, 0, &pixels).unwrap();
    assert_eq!(renderer.prepared_gpu_bytes(), final_bytes);
    assert_eq!(renderer.image_texture_extent(0), Some([10, 4]));
}

#[test]
fn live_replacement_of_a_chain_source_writes_in_place_without_new_memory() {
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let extent = [16, 16];
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let scene = scene(vec![authored_bc_layer(extent, true)], extent);
    let mut renderer = SceneRenderer::new(&gpu, &scene, format).unwrap();
    let pixels = live_pixels(extent, [215, 245, 175]);
    let bytes = renderer.prepared_gpu_bytes();
    assert_ne!(
        renderer.capture(&gpu, extent, Duration::ZERO, 0).unwrap(),
        pixels.rgba
    );
    renderer.set_live_external_gpu_bytes(SCENE_GPU_PROFILE_BYTES - bytes);
    renderer.replace_image_texture(&gpu, 0, &pixels).unwrap();
    assert_eq!(renderer.prepared_gpu_bytes(), bytes);
    assert_eq!(
        renderer.capture(&gpu, extent, Duration::ZERO, 0).unwrap(),
        pixels.rgba
    );
}

#[test]
fn grown_canvas_keeps_the_prepared_red_mask_format_and_reservation() {
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let extent = [8, 4];
    let initial = scene(vec![masked_canvas(extent)], extent);
    let mut renderer = SceneRenderer::new(&gpu, &initial, format).unwrap();
    let grown = scene(vec![masked_canvas([12, 6])], extent);
    let image = &grown.images[0];
    let state = wlr_content::ImageLayerState {
        pivot: image.pivot,
        origin: image.origin,
        size: image.size,
        scale: image.scale,
        angles: image.angles,
        color: image.color,
        visible: true,
    };
    let mask_bytes = |renderer: &SceneRenderer| {
        let [crate::PreparedPass::Authored(pass)] = renderer.images[0].passes.as_slice() else {
            panic!("expected one authored effect after initialization");
        };
        let mask = &pass._textures[&1].texture;
        assert_eq!(mask.format(), wgpu::TextureFormat::R8Unorm);
        (0..mask.mip_level_count())
            .map(|mip| {
                texture_level_bytes(
                    mask.format(),
                    [(mask.width() >> mip).max(1), (mask.height() >> mip).max(1)],
                )
                .unwrap()
            })
            .sum::<u64>()
    };
    assert_eq!(mask_bytes(&renderer), 42);
    renderer.grow_text_canvas(&gpu, 0, image, &state).unwrap();
    let direct = SceneRenderer::new(&gpu, &grown, format).unwrap();
    assert_eq!(mask_bytes(&renderer), mask_bytes(&direct));
    assert_eq!(renderer.prepared_gpu_bytes(), direct.prepared_gpu_bytes());
}
fn padded(rgb: [u8; 3]) -> SceneImage {
    let info = TextureInfo {
        mip_extents: vec![[8, 4]],
        ..super::tests::info()
    };
    let mut pixels = vec![255; 8 * 4 * 4];
    for y in 0..3 {
        for x in 0..7 {
            pixels[(y * 8 + x) * 4..(y * 8 + x + 1) * 4]
                .copy_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
        }
    }
    image(
        ImageSource::TextureWithInfo {
            image: MaterialLevel {
                width: 8,
                height: 4,
                bytes: pixels,
            },
            copy: SourceCopy {
                texels: TexelLayout::Rgba8,
                info,
            },
        },
        [7, 3],
        vec![ImageEffect::Tint(Tint {
            mask: None,
            alpha: 0.,
            color: [1., 0., 0.],
            slot: None,
            enabled: true,
            blend_mode: 0,
        })],
    )
}

#[test]
fn physical_red_plan_matches_validated_mips_and_indirect_rgba_fallback() {
    let fixture = scene(
        vec![image(
            ImageSource::AuthoredBase(Box::new(pass(false, false))),
            [8, 4],
            vec![],
        )],
        [8, 4],
    );
    let plan = crate::material_storage::Plan::new(&fixture, true).unwrap();
    let ImageSource::AuthoredBase(pass) = &fixture.images[0].source else {
        unreachable!()
    };
    assert!(plan.red(pass, 1));
    let texture = pass.textures[&1].asset_texture().unwrap();
    assert_eq!(
        upload_texels(texture.texels, texture.info.storage, true, true),
        TexelLayout::R8
    );
    assert_eq!(
        material_upload_bytes(texture, true, true).unwrap(),
        material_bytes(texture, true).unwrap() / 4
    );
    assert_eq!(plan.saved(pass), 126, "168 RGBA bytes become 42 red bytes");
    assert_eq!(
        plan.reserve(pass).unwrap() + 126,
        reserve(pass, true).unwrap()
    );
    let fixture = scene(
        vec![image(
            ImageSource::AuthoredBase(Box::new(self::pass(true, false))),
            [8, 4],
            vec![],
        )],
        [8, 4],
    );
    let plan = crate::material_storage::Plan::new(&fixture, true).unwrap();
    let ImageSource::AuthoredBase(pass) = &fixture.images[0].source else {
        unreachable!()
    };
    assert!(!plan.red(pass, 1));
    assert_eq!(plan.saved(pass), 0);
}

#[test]
fn native_materials_already_have_their_physical_byte_charge() {
    for (layout, expected_bytes) in [(TexelLayout::R8, 42), (TexelLayout::Rg8, 84)] {
        let mut authored = pass(false, false);
        let PassTexture::Asset(texture) = authored.textures.get_mut(&1).unwrap() else {
            unreachable!()
        };
        texture.texels = layout;
        for mip in &mut texture.mips {
            mip.bytes
                .truncate(layout.level_bytes([mip.width, mip.height]).unwrap() as usize);
        }
        assert_eq!(material_bytes(texture, true).unwrap(), expected_bytes);
        let fixture = scene(
            vec![image(
                ImageSource::AuthoredBase(Box::new(authored)),
                [8, 4],
                vec![],
            )],
            [8, 4],
        );
        let plan = crate::material_storage::Plan::new(&fixture, true).unwrap();
        let ImageSource::AuthoredBase(pass) = &fixture.images[0].source else {
            unreachable!()
        };
        assert!(!plan.red(pass, 1));
        assert_eq!(plan.saved(pass), 0);
        assert_eq!(plan.reserve(pass).unwrap(), reserve(pass, true).unwrap());
    }
}

#[test]
fn bc1_material_charge_and_format_include_all_mip_tails() {
    use wgpu::TextureFormat::{Bc1RgbaUnorm, R8Unorm, Rgba8Unorm};
    use wlr_content::TexelLayout::{Bc1, R8, Rgba8};

    let mut authored = pass(false, false);
    let PassTexture::Asset(texture) = authored.textures.get_mut(&1).unwrap() else {
        unreachable!()
    };
    texture.info.storage = [8, 8];
    texture.info.mip_extents = vec![[8, 8], [4, 4], [2, 2], [1, 1]];
    texture.texels = Bc1;
    texture.mips = [(8, 32), (4, 8), (2, 8), (1, 8)]
        .into_iter()
        .map(|(side, bytes)| MaterialLevel {
            width: side,
            height: side,
            bytes: vec![0; bytes],
        })
        .collect();
    for (bc, red_only, layout, format, bytes) in [
        (true, false, Bc1, Bc1RgbaUnorm, 56),
        (true, true, Bc1, Bc1RgbaUnorm, 56),
        (false, false, Rgba8, Rgba8Unorm, 340),
        (false, true, R8, R8Unorm, 85),
    ] {
        let actual_layout = upload_texels(texture.texels, texture.info.storage, red_only, bc);
        assert_eq!(actual_layout, layout, "bc={bc}, red_only={red_only}");
        assert_eq!(texture_format(actual_layout), format);
        assert_eq!(material_upload_bytes(texture, red_only, bc).unwrap(), bytes);
    }
    let fixture = scene(
        vec![image(
            ImageSource::AuthoredBase(Box::new(authored)),
            [8, 4],
            vec![],
        )],
        [8, 4],
    );
    let ImageSource::AuthoredBase(pass) = &fixture.images[0].source else {
        unreachable!()
    };
    let native = crate::material_storage::Plan::new(&fixture, true).unwrap();
    assert!(!native.red(pass, 1));
    assert_eq!(native.saved(pass), 0);
    assert_eq!(native.reserve(pass).unwrap(), reserve(pass, true).unwrap());
    let fallback = crate::material_storage::Plan::new(&fixture, false).unwrap();
    assert!(fallback.red(pass, 1));
    assert_eq!(fallback.saved(pass), 255);
    assert_eq!(
        fallback.reserve(pass).unwrap(),
        reserve(pass, false).unwrap() - 255
    );
    assert_eq!(
        fallback.reserve(pass).unwrap() - native.reserve(pass).unwrap(),
        85 - 56
    );
}

#[test]
fn bc3_with_unaligned_storage_falls_back_even_with_bc_support() {
    let texture = MaterialTexture {
        texels: TexelLayout::Bc3,
        info: TextureInfo {
            storage: [6, 6],
            logical: [6, 6],
            mip_extents: vec![[6, 6], [3, 3], [1, 1]],
            ..super::tests::info()
        },
        mips: [(6, 64), (3, 16), (1, 16)]
            .into_iter()
            .map(|(side, bytes)| MaterialLevel {
                width: side,
                height: side,
                bytes: vec![0; bytes],
            })
            .collect(),
    };
    assert_eq!(
        upload_texels(texture.texels, texture.info.storage, false, true),
        TexelLayout::Rgba8
    );
    assert_eq!(
        upload_texels(texture.texels, texture.info.storage, true, true),
        TexelLayout::R8
    );
    assert_eq!(material_bytes(&texture, true).unwrap(), 184);
    assert_eq!(material_upload_bytes(&texture, true, true).unwrap(), 46);
}

#[test]
fn upload_copy_layout_uses_block_rows_and_physical_mip_extent() {
    for (layout, size, bytes_per_row, rows, physical) in [
        (TexelLayout::Bc1, [8, 8], 16, 2, [8, 8]),
        (TexelLayout::Bc3, [8, 8], 32, 2, [8, 8]),
        (TexelLayout::Bc1, [2, 2], 8, 1, [4, 4]),
        (TexelLayout::Bc1, [1, 1], 8, 1, [4, 4]),
        (TexelLayout::Bc2, [6, 3], 32, 1, [8, 4]),
        (TexelLayout::Bc3, [1, 1], 16, 1, [4, 4]),
        (TexelLayout::Rgba8, [3, 5], 12, 5, [3, 5]),
    ] {
        assert_eq!(
            upload_copy_layout(layout, size),
            (bytes_per_row, rows, extent(physical)),
            "{layout:?} {size:?}"
        );
    }
}

#[test]
fn texture_staging_uses_aligned_texel_and_block_rows() {
    assert_eq!(staging_bytes(TexelLayout::Bc1, [4, 8192]), 2048 * 256);
    assert_eq!(staging_bytes(TexelLayout::Rgba8, [64, 1]), 256);
    assert_eq!(staging_bytes(TexelLayout::Rgba8, [3, 5]), 5 * 256);
}

#[test]
fn bc_source_reservation_charges_blocks_or_the_expanded_level() {
    let layer = bc_layer([8, 4], [7, 3]);
    let ImageSource::TextureWithInfo { mut image, copy } = layer.source else {
        unreachable!()
    };
    assert_eq!(
        source_upload_bytes(material_level(&image), &copy, true).unwrap(),
        32
    );
    assert_eq!(
        source_upload_bytes(material_level(&image), &copy, false).unwrap(),
        128
    );
    image.bytes.pop();
    for bc in [false, true] {
        assert!(source_upload_bytes(material_level(&image), &copy, bc).is_err());
    }
}

fn bc_layer(storage: [u32; 2], logical: [u32; 2]) -> SceneImage {
    let sampling = super::tests::info().sampling;
    image(
        ImageSource::TextureWithInfo {
            image: MaterialLevel {
                width: storage[0],
                height: storage[1],
                bytes: vec![0; TexelLayout::Bc3.level_bytes(storage).unwrap() as usize],
            },
            copy: SourceCopy {
                texels: TexelLayout::Bc3,
                info: TextureInfo {
                    storage,
                    logical,
                    flags: 2,
                    sampling,
                    mip_extents: vec![storage],
                },
            },
        },
        logical,
        Vec::new(),
    )
}

#[test]
fn identity_layer_has_no_copy_and_only_rgba_pixels_are_replaceable() {
    let target = 3;
    let live = |layer: &SceneImage, bc| {
        assert!(initial_copy(layer).unwrap().is_none());
        let plan = ImagePlan::new(layer, false, bc).unwrap();
        assert!(matches!(plan.source, Some(SourcePath::Identity(_))));
        assert!(plan.scratch.is_none());
        [false, true].map(|keep| LiveSource::for_image(layer, plan.source, target, keep))
    };
    let blocks = bc_layer([8, 8], [8, 8]);
    let raster = image(raster_source([8, 8]), [8, 8], Vec::new());
    for bc in [false, true] {
        assert_eq!(
            live(&blocks, bc),
            [LiveSource::Composite, LiveSource::Composite]
        );
        assert_eq!(
            live(&raster, bc),
            [
                LiveSource::Replaceable { target },
                LiveSource::ChainSource { target },
            ]
        );
    }
    assert_eq!(
        texture_level_bytes(wgpu::TextureFormat::Bc3RgbaUnorm, [8, 8]).unwrap(),
        64,
    );
}

#[test]
fn identity_bc_layer_with_local_effects_matches_content_sampling() {
    let mut layer = super::tests::local_image();
    layer.source = bc_layer([8, 8], [8, 8]).source;
    let ImageSource::TextureWithInfo { copy, .. } = &mut layer.source else {
        unreachable!();
    };
    copy.info.flags = 1;
    copy.info.sampling = TextureSampling {
        address: TextureAddress::Repeat,
        mag: TextureFilter::Nearest,
        min: TextureFilter::Nearest,
        mip: TextureFilter::Nearest,
    };
    layer.effects.truncate(1);
    let ImageEffect::AuthoredPass(pass) = &mut layer.effects[0] else {
        unreachable!();
    };
    let PassContext::LocalEffect(local) = &mut pass.context else {
        unreachable!();
    };
    local.ingress_extent = [8, 8];
    local.output_sampling = copy.info.sampling;
    let PassTexture::LocalTarget {
        extent, sampling, ..
    } = pass.textures.get_mut(&1).unwrap()
    else {
        unreachable!();
    };
    *extent = [8, 8];
    *sampling = copy.info.sampling;

    // Validation compares the version-zero read with the captured ingress.
    assert!(initial_copy(&layer).unwrap().is_none());
    let plan = ImagePlan::new(&layer, false, true).unwrap();
    assert!(matches!(plan.source, Some(SourcePath::Identity(_))));
    assert!(plan.scratch.unwrap().copy().is_none());
}

#[test]
fn identity_bc_layer_reserves_only_its_upload_in_retention_and_initialization() {
    let size = [4096, 4096];
    let scene = scene(vec![bc_layer(size, size)], size);
    let layer = &scene.images[0];
    let buffers = std::mem::size_of::<Params>() as u64;

    for (bc, upload) in [(false, 4096 * 4096 * 4), (true, 4096 * 4096)] {
        let plan = ImagePlan::new(layer, false, bc).unwrap();
        let bytes = plan.source.unwrap().reservation(&layer.source, bc).unwrap();
        assert_eq!(bytes.upload, upload, "BC support: {bc}");
        assert_eq!(bytes.target, 0);
        assert_eq!(bytes.initialization_extra(), 0);
        assert_eq!(bytes.retained_bytes(), upload);
        assert_eq!(
            bytes.retained_bytes() + bytes.initialization_extra(),
            upload
        );
        assert!(plan.scratch.is_none());

        let storage = crate::material_storage::Plan::new(&scene, bc).unwrap();
        let total = upload + buffers;
        let largest = [(0, total), (0, 0), (0, 0), (0, 0)];
        let ledger = crate::gpu_budget::report(&scene, &[plan], &storage, total, &largest).unwrap();
        assert!(
            ledger.contains(&format!("non-copy uploads {upload}, buffers {buffers},")),
            "{ledger}"
        );
        assert!(ledger.contains("authored_scratch: 0,"), "{ledger}");
        assert!(ledger.contains("retired_source_mip0: 0,"), "{ledger}");
    }
}

/// An authored effect reading the layer picture, from BC3 blocks or from the
/// RGBA8 our decoder makes of them.
fn authored_bc_layer(logical: [u32; 2], expanded: bool) -> SceneImage {
    let mut layer = bc_layer([16, 16], logical);
    let ImageSource::TextureWithInfo { image, copy } = &mut layer.source else {
        unreachable!()
    };
    let mut state = 0x2545_f491_u32;
    for block in image.bytes.as_chunks_mut::<16>().0 {
        for byte in block {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *byte = (state >> 24) as u8;
        }
    }
    if expanded {
        image.bytes = copy
            .texels
            .rgba_level([image.width, image.height], &image.bytes)
            .unwrap()
            .into_owned();
        copy.texels = TexelLayout::Rgba8;
    }
    let mut effect = pass(false, false);
    effect.program = super::tests::ready().program;
    effect.context = PassContext::Effect;
    effect.output_extent = logical;
    effect
        .textures
        .insert(1, PassTexture::CurrentImage(copy.info.sampling));
    layer.effects = vec![ImageEffect::AuthoredPass(Box::new(effect))];
    layer
}

#[test]
fn authored_effects_read_native_blocks_like_the_expanded_picture() {
    let with_bc = Gpu::new(Gpu::instance(), None).unwrap();
    let mut without_bc = Gpu::new(Gpu::instance(), None).unwrap();
    let (device, queue) = pollster::block_on(
        without_bc
            .adapter
            .request_device(&wgpu::DeviceDescriptor::default()),
    )
    .unwrap();
    without_bc.device = device;
    without_bc.queue = crate::GpuQueue::new(queue);
    assert!(!without_bc.bc_textures());

    let format = wgpu::TextureFormat::Rgba8Unorm;
    for logical in [[16, 16], [14, 13]] {
        for gpu in [&with_bc, &without_bc] {
            let [(blocks, block_bytes), (expanded, expanded_bytes)] = [false, true].map(|rgba| {
                let scene = scene(vec![authored_bc_layer(logical, rgba)], logical);
                let mut renderer = SceneRenderer::new(gpu, &scene, format).unwrap();
                let bytes = renderer.prepared_gpu_bytes();
                let frame = renderer.capture(gpu, logical, Duration::ZERO, 0).unwrap();
                (frame, bytes)
            });
            assert!(expanded.iter().any(|&value| value != expanded[0]));
            // Drivers may round interpolated block colours differently.
            let allowed = if gpu.bc_textures() { 6 } else { 0 };
            let worst = blocks
                .iter()
                .zip(&expanded)
                .map(|(a, b)| a.abs_diff(*b))
                .max();
            assert!(worst <= Some(allowed), "{logical:?}: {worst:?} > {allowed}");
            // A padded source is normalized once and its upload is dropped, so
            // only the identity source stays resident as blocks.
            let saved = if gpu.bc_textures() && logical == [16, 16] {
                16 * 16 * 3
            } else {
                0
            };
            assert_eq!(expanded_bytes - block_bytes, saved, "{logical:?}");
        }
    }
}

#[test]
fn direct_composite_retains_only_bc_mip_zero_for_three_lucy_layers() {
    let mut saved = 0;
    for (storage, logical) in [
        ([3840, 2176], [3840, 2160]),
        ([3840, 2176], [3824, 2148]),
        ([5760, 3264], [5757, 3240]),
    ] {
        let layer = bc_layer(storage, logical);
        let direct = ImagePlan::new(&layer, false, true).unwrap();
        assert!(direct.scratch.is_none());
        let direct = direct.source.unwrap();
        assert!(matches!(direct, SourcePath::Direct(_)));
        let direct = direct.reservation(&layer.source, true).unwrap();
        assert_eq!(direct.initialization_extra(), 0);

        // A LayerOutput reader forces COPY while keeping the source upload BC3.
        let normalized = ImagePlan::new(&layer, true, true).unwrap();
        assert_eq!(normalized.scratch.as_ref().unwrap().saved, 0);
        let normalized = normalized.source.unwrap();
        assert!(matches!(
            normalized,
            SourcePath::Normalize {
                initialize: true,
                ..
            }
        ));
        let normalized = normalized.reservation(&layer.source, true).unwrap();
        assert_eq!(
            normalized.initialization_extra(),
            direct.retained_bytes() + 16
        );
        saved += normalized.retained_bytes() - direct.retained_bytes();
    }
    // The old initializer already retired its 16-byte uniform for each layer.
    assert_eq!(saved, 105_131_808);
}

#[test]
fn direct_composite_ledger_charges_the_retained_upload() {
    let scene = scene(vec![bc_layer([8, 8], [6, 5])], [6, 5]);
    let layer = &scene.images[0];
    let storage = crate::material_storage::Plan::new(&scene, true).unwrap();
    let buffers = std::mem::size_of::<Params>() as u64;

    for (consumed, upload, target, retired) in [(false, 64, 0, 0), (true, 0, 120, 64)] {
        let plan = ImagePlan::new(layer, consumed, true).unwrap();
        let bytes = plan
            .source
            .unwrap()
            .reservation(&layer.source, true)
            .unwrap();
        let total = bytes.retained_bytes() + buffers;
        let largest = [(0, total), (0, 0), (0, 0), (0, 0)];
        let ledger = crate::gpu_budget::report(&scene, &[plan], &storage, total, &largest).unwrap();
        assert!(
            ledger.contains(&format!("non-copy uploads {upload}, buffers {buffers},")),
            "{ledger}"
        );
        assert!(
            ledger.contains(&format!("authored_scratch: {target},")),
            "{ledger}"
        );
        assert!(
            ledger.contains(&format!("retired_source_mip0: {retired},")),
            "{ledger}"
        );
    }
}

#[test]
fn direct_composite_requires_native_bc_clamp_without_effects_or_readers() {
    let mut layer = bc_layer([8, 8], [6, 5]);
    let assert_normalizes = |layer: &SceneImage, consumed, bc| {
        assert!(!direct_composite(layer, consumed, bc));
        let plan = ImagePlan::new(layer, consumed, bc).unwrap();
        assert!(matches!(plan.source, Some(SourcePath::Normalize { .. })));
        assert!(plan.scratch.unwrap().copy().is_some());
    };

    assert!(direct_composite(&layer, false, true));
    assert_normalizes(&layer, true, true);
    assert_normalizes(&layer, false, false);
    assert_normalizes(&bc_layer([7, 8], [6, 5]), false, true);

    let ImageSource::TextureWithInfo { copy, .. } = &mut layer.source else {
        unreachable!()
    };
    copy.info.sampling.address = TextureAddress::Repeat;
    assert_normalizes(&layer, false, true);

    let mut layer = bc_layer([8, 8], [6, 5]);
    layer.effects.push(ImageEffect::Tint(Tint {
        mask: None,
        alpha: 0.5,
        color: [1.; 3],
        slot: None,
        enabled: false,
        blend_mode: 0,
    }));
    assert!(direct_composite(&layer, false, true));
    assert!(
        ImagePlan::new(&layer, false, true)
            .unwrap()
            .scratch
            .is_none()
    );
    let ImageEffect::Tint(tint) = &mut layer.effects[0] else {
        unreachable!()
    };
    tint.enabled = true;
    assert_normalizes(&layer, false, true);

    let ImageSource::TextureWithInfo { copy, .. } = &layer.source else {
        unreachable!()
    };
    let mut pass = super::tests::ready();
    pass.output_extent = copy.info.logical;
    layer.effects = vec![ImageEffect::AuthoredPass(Box::new(pass))];
    assert_normalizes(&layer, false, true);
}

#[test]
fn direct_composite_uv_clamps_to_logical_texel_centers_in_storage() {
    let module = naga::front::wgsl::parse_str(include_str!("scene.wgsl")).unwrap();
    let (direct_uv, function) = module
        .functions
        .iter()
        .find(|(_, function)| function.name.as_deref() == Some("direct_source_uv"))
        .expect("the scene shader defines direct_source_uv");
    assert!(function.expressions.iter().any(|(_, expression)| matches!(
        expression,
        naga::Expression::Math {
            fun: naga::MathFunction::Clamp,
            ..
        }
    )));
    let fragment = module
        .entry_points
        .iter()
        .find(|entry| entry.name == "fragment" && entry.stage == naga::ShaderStage::Fragment)
        .expect("the scene shader has its fragment entry point");
    assert!(fragment.function.expressions.iter().any(|(_, expression)| {
        matches!(expression, naga::Expression::CallResult(callee) if *callee == direct_uv)
    }));

    // CPU reference for the mode-0 mapping in scene.wgsl.
    fn source_uv(params: &Params, uv: [f32; 2]) -> [f32; 2] {
        if params.v[0][3] == 0. {
            return uv;
        }
        let [width, height, storage_width, storage_height] = params.v[13];
        let logical = [width, height];
        let storage = [storage_width, storage_height];
        std::array::from_fn(|axis| {
            (uv[axis] * logical[axis]).clamp(0.5, logical[axis] - 0.5) / storage[axis]
        })
    }
    let layer = bc_layer([8, 8], [6, 5]);
    let plan = ImagePlan::new(&layer, false, true).unwrap();
    let mut params = Params::default();
    assert_eq!(source_uv(&params, [1., 1.]), [1., 1.]);
    params.set_direct_source(&plan.source.unwrap().metadata().info);
    assert_eq!(source_uv(&params, [0., 0.]), [0.5 / 8., 0.5 / 8.]);
    assert_eq!(source_uv(&params, [1., 1.]), [5.5 / 8., 4.5 / 8.]);
    assert_eq!(source_uv(&params, [0.5, 0.5]), [3. / 8., 2.5 / 8.]);
}

#[test]
#[ignore = "Vulkan GPU"]
fn native_channels_match_rgba_when_authored_pass_samples_all_channels() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    for (native, format) in [
        (TexelLayout::R8, wgpu::TextureFormat::R8Unorm),
        (TexelLayout::Rg8, wgpu::TextureFormat::Rg8Unorm),
    ] {
        let capture = |layout, expected_format| {
            let mut authored = pass(false, false);
            authored.program.fragment.wgsl = r#"
@group(0) @binding(4) var image: texture_2d<f32>;
@group(0) @binding(5) var sampling: sampler;
@fragment fn fs(@location(0) uv: vec2<f32>) -> @location(0) vec4<f32> {
    return textureSampleLevel(image, sampling, uv, 0.5);
}
"#
            .into();
            compiler::admit_gpu(&authored.program).unwrap();
            let PassTexture::Asset(texture) = authored.textures.get_mut(&1).unwrap() else {
                unreachable!()
            };
            texture.texels = layout;
            for mip in &mut texture.mips {
                mip.bytes = mip
                    .bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .flat_map(|&[r, g, _, _]| {
                        let green = if native == TexelLayout::R8 { 0 } else { g };
                        [r, green, 0, 255]
                            .into_iter()
                            .take(layout.level_bytes([1, 1]).unwrap() as usize)
                    })
                    .collect();
            }
            let fixture = scene(
                vec![image(
                    ImageSource::AuthoredBase(Box::new(authored)),
                    [8, 4],
                    vec![],
                )],
                [8, 4],
            );
            let mut renderer =
                SceneRenderer::new(&gpu, &fixture, wgpu::TextureFormat::Rgba8Unorm).unwrap();
            renderer.capture(&gpu, [8, 4], Duration::ZERO, 0).unwrap();
            let crate::PreparedPass::Authored(pass) = &renderer.images[0].passes[0] else {
                unreachable!()
            };
            assert_eq!(pass._textures[&1].texture.format(), expected_format);
            readback(&gpu, &renderer.targets[pass.output], [8, 4]).unwrap()
        };
        let actual = capture(native, format);
        let expected = capture(TexelLayout::Rgba8, wgpu::TextureFormat::Rgba8Unorm);
        assert_eq!(actual, expected, "all sampled channels for {native:?}");
        let pixels = actual.as_chunks::<4>().0;
        assert!(pixels.iter().all(|p| p[0] > 0 && p[2] == 0 && p[3] == 255));
        assert!(pixels.windows(2).any(|pair| pair[0][0] != pair[1][0]));
        assert!(
            pixels
                .iter()
                .all(|p| (p[1] == 0) == (native == TexelLayout::R8))
        );
    }
}

#[test]
#[ignore = "Vulkan GPU"]
fn lossless_red_mips_and_completed_static_normalization_match_rgba_and_literal_pixels() {
    let expected = [64u8, 128, 32, 255].repeat(21);
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let mut address_pixels = Vec::new();
    for repeat in [false, true] {
        let optimized = scene(
            vec![image(
                ImageSource::AuthoredBase(Box::new(pass(false, repeat))),
                [8, 4],
                vec![],
            )],
            [8, 4],
        );
        let reference = scene(
            vec![image(
                ImageSource::AuthoredBase(Box::new(pass(true, repeat))),
                [8, 4],
                vec![],
            )],
            [8, 4],
        );
        let mut red =
            SceneRenderer::new(&gpu, &optimized, wgpu::TextureFormat::Rgba8Unorm).unwrap();
        let mut rgba =
            SceneRenderer::new(&gpu, &reference, wgpu::TextureFormat::Rgba8Unorm).unwrap();
        for (renderer, format) in [
            (&red, wgpu::TextureFormat::R8Unorm),
            (&rgba, wgpu::TextureFormat::Rgba8Unorm),
        ] {
            let crate::PreparedPass::Authored(pass) = &renderer.images[0].passes[0] else {
                unreachable!()
            };
            let actual = &pass._textures[&1].texture;
            assert_eq!(actual.format(), format);
            assert_eq!(actual.mip_level_count(), 3);
            assert_eq!([actual.width(), actual.height()], [8, 4]);
            assert_eq!(pass.source_upload_count(), Some(3));
        }
        assert_eq!(rgba.prepared_gpu_bytes() - red.prepared_gpu_bytes(), 126);
        let actual = red.capture(&gpu, [8, 4], Duration::ZERO, 0).unwrap();
        let baseline = rgba.capture(&gpu, [8, 4], Duration::ZERO, 0).unwrap();
        assert_eq!(
            actual, baseline,
            "bitexact red UNORM/filter/mip/load/query contract"
        );
        assert!(
            actual
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| p[3] == 255 && p[0] > 0)
        );
        assert!(
            actual.as_chunks::<4>().0.windows(2).any(|p| p[0] != p[1]),
            "not a blank/constant oracle"
        );
        address_pixels.push(actual);
    }
    assert_ne!(
        address_pixels[0], address_pixels[1],
        "outside-UV address policy is observable"
    );
    let mut later = padded([128, 32, 64]);
    later.origin = [1000., 1000., 0.];
    let fixture = scene(vec![padded([64, 128, 32]), later], [7, 3]);
    let mut renderer = SceneRenderer::new(&gpu, &fixture, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    assert_eq!(
        renderer.targets.len(),
        4,
        "two normalized and two Tint outputs, no original uploads"
    );
    assert_eq!(
        renderer.prepared_gpu_bytes(),
        2 * (168 + 2 * std::mem::size_of::<Params>() as u64)
    );
    assert_eq!(
        renderer.source_upload_count(),
        Some(2),
        "retired initial uploads remain counted"
    );
    assert_eq!(
        readback(&gpu, &renderer.targets[0], [7, 3]).unwrap(),
        expected,
        "initialization completed before first prepare"
    );
    assert_eq!(
        readback(&gpu, &renderer.targets[2], [7, 3]).unwrap(),
        [128u8, 32, 64, 255].repeat(21),
        "earlier indices survive the second retirement"
    );
    assert!(renderer.images.iter().all(|image| image.passes.len() == 1));
    for time in [Duration::ZERO, Duration::from_secs(3)] {
        let actual = renderer.capture(&gpu, [7, 3], time, 0).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(renderer.source_upload_count(), Some(2));
    }
}
