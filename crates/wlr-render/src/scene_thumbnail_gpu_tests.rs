//! Offscreen cover binding and effect cache regression.
use std::time::Duration;

use wlr_content::{
    BlendMode, ImageSource, MaterialLevel, MediaThumbnailKind, PassContext, PassTexture,
    PreparedUniform, Scene, SceneImage,
    shader::{
        compiler,
        model::{CompilerRoute, Stage, UniformBlock, UniformField, ValueType},
    },
};

use super::{Gpu, ImageTarget, MediaThumbnail, SceneRenderer, authored, readback};

const BLUE: [u8; 4] = [0, 0, 255, 255];
const RED: [u8; 4] = [255, 0, 0, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
pub(super) const RED_COVER: MediaThumbnail<'static> = MediaThumbnail {
    id: 1,
    width: 1,
    height: 1,
    rgba: &RED,
};

fn quad(x: f32, kind: MediaThumbnailKind) -> SceneImage {
    let mut pass = authored::tests::ready();
    pass.context = PassContext::Base;
    pass.output_extent = [2, 2];
    pass.media_thumbnails.insert(1, kind);
    let Some(PassTexture::Asset(fallback)) = pass.textures.get_mut(&1) else {
        panic!("expected authored fallback in slot 1");
    };
    for level in &mut fallback.mips {
        for pixel in level.bytes.as_chunks_mut::<4>().0 {
            *pixel = BLUE;
        }
    }
    let vertices: [[f32; 5]; 6] = [
        [-1., 1., 0., 0., 0.],
        [-1., -1., 0., 0., 1.],
        [1., 1., 0., 1., 0.],
        [1., 1., 0., 1., 0.],
        [-1., -1., 0., 0., 1.],
        [1., -1., 0., 1., 1.],
    ];
    pass.geometry.bytes = bytemuck::cast_slice(&vertices).to_vec();
    SceneImage {
        pivot: [0.; 2],
        initially_visible: true,
        source: ImageSource::AuthoredBase(Box::new(pass)),
        origin: [x, 1., 0.],
        parallax_depth: [0.; 2],
        perspective: false,
        size: [2., 2.],
        scale: [1.; 3],
        angles: [0.; 3],
        color: [1.; 4],
        blend_mode: BlendMode::Opaque,
        color_blend_mode: None,
        effects: Vec::new(),
        puppet: None,
        mesh: None,
    }
}

fn scene(images: Vec<SceneImage>) -> Scene {
    Scene {
        width: images.len() as u32 * 2,
        height: 2,
        clear_color: [0.; 4],
        images,
        particles: Vec::new(),
        particle_atlases: Vec::new(),
        sounds: Vec::new(),
        property_animations: Vec::new(),
        property_modules: Vec::new(),
        draw_order: None,
        bloom: None,
        parallax: None,
        camera_zoom: wlr_content::CameraZoom::ONE,
        shake: None,
    }
}

#[test]
fn media_covers_share_uploads_and_restore_the_authored_texture() {
    let instance = Gpu::instance();
    let adapter = match Gpu::default_adapter(&instance, None) {
        Ok(adapter) => adapter,
        Err(error) => {
            eprintln!("skipping media cover rendering: {error}");
            return;
        }
    };
    let gpu = Gpu::open_on_adapter(instance, adapter, |_, _| Ok(None)).unwrap();
    let scene = scene(vec![
        quad(1., MediaThumbnailKind::Current),
        quad(3., MediaThumbnailKind::Current),
        quad(5., MediaThumbnailKind::Previous),
    ]);
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let output = ImageTarget::new(&gpu, scene.width, scene.height, format).unwrap();
    let mut renderer = SceneRenderer::new(&gpu, &scene, format).unwrap();
    let uploads = renderer.source_upload_count().unwrap();
    let render = |renderer: &mut SceneRenderer, colors, passes| {
        let stats = renderer
            .produce_into(&gpu, Duration::ZERO, &[&output])
            .unwrap();
        assert_eq!(stats.effect_passes, passes);
        let pixels = readback(&gpu, &output, [scene.width, scene.height]).unwrap();
        let [left, middle, right]: [[u8; 4]; 3] = colors;
        assert_eq!(
            pixels,
            [left, left, middle, middle, right, right]
                .concat()
                .repeat(2)
        );
    };
    render(&mut renderer, [BLUE, BLUE, BLUE], 3);
    render(&mut renderer, [BLUE, BLUE, BLUE], 0);

    let red = RED_COVER;
    assert!(renderer.set_media_thumbnails(Some(red), None).unwrap());
    render(&mut renderer, [RED, RED, BLUE], 2);
    assert_eq!(renderer.source_upload_count(), Some(uploads + 1));
    assert!(!renderer.set_media_thumbnails(Some(red), None).unwrap());
    render(&mut renderer, [RED, RED, BLUE], 0);
    assert_eq!(renderer.source_upload_count(), Some(uploads + 1));

    let green = MediaThumbnail {
        id: 2,
        rgba: &GREEN,
        ..red
    };
    assert!(
        renderer
            .set_media_thumbnails(Some(green), Some(red))
            .unwrap()
    );
    render(&mut renderer, [GREEN, GREEN, RED], 3);
    let larger_red = [RED, RED].concat();
    let larger = MediaThumbnail {
        id: 3,
        width: 2,
        rgba: &larger_red,
        ..red
    };
    assert!(
        renderer
            .set_media_thumbnails(Some(larger), Some(red))
            .unwrap()
    );
    render(&mut renderer, [RED, RED, RED], 2);
    assert_eq!(renderer.source_upload_count(), Some(uploads + 4));

    assert!(renderer.set_media_thumbnails(None, None).unwrap());
    render(&mut renderer, [BLUE, BLUE, BLUE], 3);
    assert!(!renderer.set_media_thumbnails(None, None).unwrap());
    assert_eq!(renderer.source_upload_count(), Some(uploads + 4));
}

#[test]
fn media_cover_resolution_tracks_the_bound_texture() {
    let instance = Gpu::instance();
    let adapter = match Gpu::default_adapter(&instance, None) {
        Ok(adapter) => adapter,
        Err(error) => {
            eprintln!("skipping media cover resolution rendering: {error}");
            return;
        }
    };
    let gpu = Gpu::open_on_adapter(instance, adapter, |_, _| Ok(None)).unwrap();
    let mut image = quad(1., MediaThumbnailKind::Current);
    let ImageSource::AuthoredBase(pass) = &mut image.source else {
        panic!("expected authored quad");
    };
    let Some(PassTexture::Asset(fallback)) = pass.textures.get_mut(&1) else {
        panic!("expected authored fallback in slot 1");
    };
    fallback.info.storage = [4, 4];
    fallback.info.logical = [4, 4];
    fallback.info.mip_extents = vec![[4, 4]];
    fallback.mips = vec![MaterialLevel {
        width: 4,
        height: 4,
        bytes: BLUE.repeat(16),
    }];
    pass.pipeline.fragment = "#version 450
        layout(set=0,binding=1,std140) uniform Params { vec4 g_Texture1Resolution; } params;
        layout(set=0,binding=4) uniform texture2D image;
        layout(set=0,binding=5) uniform sampler sampling;
        layout(location=0) in vec2 uv;
        layout(location=0) out vec4 color;
        void main() {
            vec4 resolution = params.g_Texture1Resolution;
            vec2 extent = uv.x < 0.5 ? resolution.xy : resolution.zw;
            color = vec4(extent / 255.0, texture(sampler2D(image, sampling), uv).b, 1.0);
        }"
    .into();
    pass.pipeline.uniform_blocks = vec![UniformBlock {
        stage: Stage::Fragment,
        binding: 1,
        byte_len: 16,
        fields: vec![UniformField {
            name: "g_Texture1Resolution".into(),
            ty: ValueType::Vec4,
            array_len: 1,
            offset: 0,
            material: None,
            value: None,
        }],
    }];
    pass.uniforms = vec![PreparedUniform {
        binding: 1,
        bytes: [4.0_f32; 4]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect(),
        time_offsets: Vec::new(),
        audio_spectrum: Vec::new(),
        host_values: Vec::new(),
        scripted: Vec::new(),
        animated: Vec::new(),
    }];
    pass.program = compiler::compile(&pass.pipeline, CompilerRoute::NagaGlsl).unwrap();

    let scene = scene(vec![image]);
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let output = ImageTarget::new(&gpu, scene.width, scene.height, format).unwrap();
    let mut renderer = SceneRenderer::new(&gpu, &scene, format).unwrap();
    let render = |renderer: &mut SceneRenderer, pixel: [u8; 4]| {
        renderer
            .produce_into(&gpu, Duration::ZERO, &[&output])
            .unwrap();
        let pixels = readback(&gpu, &output, [scene.width, scene.height]).unwrap();
        // The left and right pixels encode the storage and logical sizes, respectively.
        assert_eq!(pixels, pixel.repeat(4));
    };
    render(&mut renderer, [4, 4, 255, 255]);

    let pixels = RED.repeat(64 * 32);
    let cover = MediaThumbnail {
        id: 1,
        width: 64,
        height: 32,
        rgba: &pixels,
    };
    assert!(renderer.set_media_thumbnails(Some(cover), None).unwrap());
    render(&mut renderer, [64, 32, 0, 255]);

    assert!(renderer.set_media_thumbnails(None, None).unwrap());
    render(&mut renderer, [4, 4, 255, 255]);
}
