//! Exact asymmetric pixels plus independent delayed output and rejection controls.
use super::*;
use wlr_content::{BlendMode, DecodedImage, ImageSource, Scene, SceneImage};

const SIZE: [u32; 2] = [4, 2];
const PIXELS: [u8; 32] = [
    255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 17, 31, 57, 255, 255, 255, 0, 255, 255, 0, 255,
    255, 0, 255, 255, 255, 2, 128, 254, 255,
];

fn scene() -> Scene {
    Scene {
        draw_order: None,
        parallax: None,
        camera_zoom: wlr_content::CameraZoom::ONE,
        shake: None,
        width: SIZE[0],
        height: SIZE[1],
        clear_color: [0.; 4],
        images: vec![SceneImage {
            pivot: [0.; 2],
            initially_visible: true,
            parallax_depth: [0.; 2],
            perspective: false,
            source: ImageSource::Texture(DecodedImage {
                width: SIZE[0],
                height: SIZE[1],
                rgba: PIXELS.to_vec(),
            }),
            origin: [2., 1., 0.],
            size: [4., 2.],
            scale: [1.; 3],
            angles: [0.; 3],
            color: [1.; 4],
            blend_mode: BlendMode::Opaque,
            color_blend_mode: None,
            effects: vec![],
            puppet: None,
            mesh: None,
        }],
        particles: vec![],
        particle_atlases: vec![],
        sounds: vec![],
        property_animations: Vec::new(),
        property_modules: vec![],
        bloom: None,
    }
}

#[test]
#[ignore = "requires Vulkan; run explicitly as the shared scene fan-out gate"]
fn one_render_fans_out_exact_pixels_with_independent_output_acknowledgements() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate requires GPU");
    let mut renderer = SceneRenderer::new(&gpu, &scene(), wgpu::TextureFormat::Rgba8Unorm)
        .expect("valid asymmetric oracle scene");
    let mut target = SharedSceneTarget::new(&gpu, &mut renderer, SIZE).expect("shared target");
    let left_image = ImageTarget::new(&gpu, SIZE[0], SIZE[1], wgpu::TextureFormat::Rgba8Unorm)
        .expect("left output");
    let right_image = ImageTarget::new(&gpu, SIZE[0], SIZE[1], wgpu::TextureFormat::Rgba8Unorm)
        .expect("right output");
    let mut left = OutputDemand::new();
    let mut right = OutputDemand::new();

    assert!(
        target.retained().is_none(),
        "unrendered target has no publication"
    );
    let identity = {
        let mut frame = target
            .render(Duration::ZERO, 0)
            .expect("single scene render");
        let publication = frame.publication();
        let presented_left = left.request(publication).expect("left initial demand");
        let timed_out_right = right.request(publication).expect("right initial demand");
        // The fast output does not wait for a sibling's surface callback/acquisition.
        frame
            .copy_to(&[&left_image.texture])
            .expect("fast output copy");
        presented_left.submitted();
        drop(timed_out_right);
        publication
    };
    assert_eq!(
        target.statistics().renders,
        1,
        "one scene render before delayed output"
    );
    {
        let mut frame = target.retained().expect("retain image until slow callback");
        assert_eq!(frame.publication(), identity);
        let presented_right = right
            .request(identity)
            .expect("timed out output remains pending");
        frame
            .copy_to(&[&right_image.texture])
            .expect("delayed output copy");
        presented_right.submitted();
        frame.copy_to(&[]).expect("empty fanout is a no-op");
    }
    assert!(
        left.request(identity).is_none(),
        "fast output remains acknowledged"
    );
    assert!(
        right.request(identity).is_none(),
        "delayed output is now acknowledged"
    );
    assert_eq!(
        target.statistics(),
        Statistics {
            renders: 1,
            copy_submissions: 2,
            copied_outputs: 2
        }
    );
    assert_eq!(
        crate::readback(&gpu, &left_image, SIZE).expect("left readback"),
        PIXELS
    );
    assert_eq!(
        crate::readback(&gpu, &right_image, SIZE).expect("right readback"),
        PIXELS
    );
    {
        let mut frame = target
            .retained()
            .expect("latest image retained for late callback");
        // A recovered surface repaints the retained image. Both copies may be
        // batched without another render; copying is still not a native present ACK.
        left.invalidate();
        let repaint = left.request(identity).expect("recovery needs repaint");
        frame
            .copy_to(&[&left_image.texture, &right_image.texture])
            .expect("batch fan-out");
        drop(repaint);
        assert!(
            left.request(identity).is_some(),
            "copy alone is not present"
        );
    }
    assert_eq!(
        crate::readback(&gpu, &right_image, SIZE).expect("right readback"),
        PIXELS
    );
    assert_eq!(
        crate::readback(&gpu, &left_image, SIZE).expect("recovered left readback"),
        PIXELS
    );
    assert_eq!(
        target.statistics(),
        Statistics {
            renders: 1,
            copy_submissions: 3,
            copied_outputs: 4
        }
    );
    let next = target
        .render(Duration::from_millis(17), 17)
        .expect("next source sample")
        .publication();
    assert_ne!(
        next, identity,
        "new scene render gets a distinct publication"
    );
    right
        .request(next)
        .expect("new render dirties acknowledged output")
        .submitted();
    assert_eq!(target.statistics().renders, 2);
    target
        .renderer_mut()
        .expect("explicit state update starts generation");
    assert!(
        target.retained().is_none(),
        "state changes retire previous publication"
    );
    let changed = target
        .render(Duration::ZERO, 0)
        .expect("render new generation")
        .publication();
    assert_ne!(
        changed.producer, identity.producer,
        "state update starts new generation"
    );
    left.request(changed)
        .expect("new generation requires left present")
        .submitted();
    right
        .request(changed)
        .expect("new generation requires right present")
        .submitted();
    drop(target);
    let mut replacement =
        SharedSceneTarget::new(&gpu, &mut renderer, SIZE).expect("replacement producer");
    let replacement_id = replacement
        .render(Duration::ZERO, 0)
        .expect("replacement render")
        .publication();
    assert_ne!(
        replacement_id, identity,
        "producer lifetime cannot alias old revision one"
    );
}

#[test]
#[ignore = "requires Vulkan; run explicitly as the shared scene fan-out gate"]
fn incompatible_outputs_are_rejected_before_any_copy_submission() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate requires GPU");
    let mut renderer = SceneRenderer::new(&gpu, &scene(), wgpu::TextureFormat::Rgba8Unorm)
        .expect("valid oracle scene");
    let good = ImageTarget::new(&gpu, SIZE[0], SIZE[1], wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let bad_size =
        ImageTarget::new(&gpu, SIZE[0] * 2, SIZE[1], wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let bad_format =
        ImageTarget::new(&gpu, SIZE[0], SIZE[1], wgpu::TextureFormat::Bgra8Unorm).unwrap();
    let bad_srgb =
        ImageTarget::new(&gpu, SIZE[0], SIZE[1], wgpu::TextureFormat::Rgba8UnormSrgb).unwrap();
    let bad_usage = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("shared-scene-negative-no-copy-dst"),
        size: good.texture.size(),
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: good.texture.format(),
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let mut target = SharedSceneTarget::new(&gpu, &mut renderer, SIZE).expect("shared target");
    {
        let mut frame = target.render(Duration::ZERO, 0).expect("one source render");
        for bad in [
            &bad_size.texture,
            &bad_format.texture,
            &bad_srgb.texture,
            &bad_usage,
        ] {
            assert!(
                frame.copy_to(&[&good.texture, bad]).is_err(),
                "invalid sibling cannot submit partial batch"
            );
        }
    }
    assert_eq!(
        target.statistics(),
        Statistics {
            renders: 1,
            copy_submissions: 0,
            copied_outputs: 0
        }
    );
    assert_eq!(
        crate::readback(&gpu, &good, SIZE).expect("untouched texture readback"),
        vec![0; PIXELS.len()]
    );
    drop(target);
    assert!(SharedSceneTarget::new(&gpu, &mut renderer, [0, 2]).is_err());
    assert!(SharedSceneTarget::new(&gpu, &mut renderer, [8193, 2]).is_err());
    assert!(SharedSceneTarget::new(&gpu, &mut renderer, [u32::MAX; 2]).is_err());
    assert!(
        SceneRenderer::new(&gpu, &scene(), wgpu::TextureFormat::Rgba8UnormSrgb).is_err(),
        "scene admission rejects implicit sRGB encoding"
    );
    // Exercise both entry guards even if an internal caller changes the format.
    renderer.output_format = wgpu::TextureFormat::Rgba8UnormSrgb;
    assert!(
        SharedSceneTarget::new(&gpu, &mut renderer, SIZE).is_err(),
        "public fan-out cannot reinterpret sRGB as encoded UNORM"
    );
    assert!(renderer.capture(&gpu, SIZE, Duration::ZERO, 0).is_err());
}
