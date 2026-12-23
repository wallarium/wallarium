use std::time::Duration;
use wlr_content::{AlphaMode, ColorSpace, CpuFrameView, PixelFormat};
use wlr_render::{FrameRenderer, Gpu};

#[cfg(target_os = "linux")]
#[path = "frame/udmabuf.rs"]
mod udmabuf;

fn frame(
    pixels: &[u8],
    width: u32,
    height: u32,
    stride: usize,
    format: PixelFormat,
    alpha: AlphaMode,
) -> CpuFrameView<'_> {
    CpuFrameView {
        pixels,
        width,
        height,
        stride,
        timestamp: Duration::from_millis(123),
        format,
        alpha,
        color: ColorSpace::Srgb,
    }
}

#[cfg(target_os = "linux")]
#[test]
fn web_gpu_texture_copies_opaque_bgra_into_the_canvas() {
    let instance = Gpu::instance();
    if pollster::block_on(instance.enumerate_adapters(Gpu::BACKENDS)).is_empty() {
        return;
    }
    let gpu = Gpu::new(instance, None).expect("initialize the available adapter");
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Bgra8Unorm).unwrap();
    let extent = [2, 2];
    renderer
        .upload(
            &gpu,
            frame(&[0; 16], 2, 2, 8, PixelFormat::Bgra8, AlphaMode::Opaque),
        )
        .unwrap();
    let prior = renderer.publication().unwrap();

    let size = wgpu::Extent3d {
        width: 2,
        height: 2,
        depth_or_array_layers: 1,
    };
    let slot = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("Web canvas test slot"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Bgra8Unorm,
        usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let write_slot = |pixels: &[u8]| {
        gpu.queue.write_texture(
            slot.as_image_copy(),
            pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(8),
                rows_per_image: Some(2),
            },
            size,
        );
    };
    write_slot(&[
        13, 49, 201, 0, 175, 17, 3, 128, 57, 91, 23, 32, 99, 21, 43, 255,
    ]);
    assert_eq!(
        renderer.present_web_texture(&gpu, &slot, extent).unwrap(),
        16
    );
    assert_ne!(renderer.publication().unwrap(), prior);
    // Recycling the slot must not affect the canvas already queued for capture.
    write_slot(&[0; 16]);
    assert_eq!(
        renderer.capture(&gpu, extent).unwrap(),
        [
            201, 49, 13, 255, 3, 17, 175, 255, 23, 91, 57, 255, 43, 21, 99, 255
        ]
    );
}

#[test]
#[ignore = "requires Vulkan; independent CPU media frame contract oracle"]
fn padding_channel_order_alpha_reupload_and_resize_survive_gpu() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    assert!(
        renderer.capture(&gpu, [2, 2]).is_err(),
        "no empty success before upload"
    );
    assert!(FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8UnormSrgb).is_err());
    // Odd byte pitch, sentinel padding, no last-row padding. BGRA channel order.
    let pixels = [
        0, 0, 255, 255, 0, 255, 0, 255, 219, 255, 0, 0, 255, 57, 31, 17, 255,
    ];
    renderer
        .upload(
            &gpu,
            frame(&pixels, 2, 2, 9, PixelFormat::Bgra8, AlphaMode::Opaque),
        )
        .unwrap();
    assert_eq!(
        renderer.capture(&gpu, [2, 2]).unwrap(),
        [
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 17, 31, 57, 255
        ]
    );
    // Same texture extent and format with new content must replace old pixels.
    let replacement = [9, 19, 29, 0].repeat(4);
    renderer
        .upload(
            &gpu,
            frame(&replacement, 2, 2, 8, PixelFormat::Bgra8, AlphaMode::Opaque),
        )
        .unwrap();
    assert_eq!(
        renderer.capture(&gpu, [2, 2]).unwrap(),
        [29, 19, 9, 255].repeat(4)
    );
    // Extent/format replacement and explicit alpha conventions all end opaque on black.
    for (alpha, stored, expected) in [
        (AlphaMode::Opaque, [200, 100, 50, 128], [200, 100, 50, 255]),
        (AlphaMode::Straight, [200, 100, 50, 128], [100, 50, 25, 255]),
        (
            AlphaMode::Premultiplied,
            [100, 50, 25, 128],
            [100, 50, 25, 255],
        ),
    ] {
        renderer
            .upload(&gpu, frame(&stored, 1, 1, 4, PixelFormat::Rgba8, alpha))
            .unwrap();
        let got = renderer.capture(&gpu, [1, 1]).unwrap();
        for (got, want) in got.into_iter().zip(expected) {
            assert!(
                u8::abs_diff(got, want) <= 1,
                "alpha {alpha:?}: {got} != {want}"
            );
        }
    }
    let invalid = [0; 3];
    assert!(
        renderer
            .upload(
                &gpu,
                frame(&invalid, 1, 1, 4, PixelFormat::Rgba8, AlphaMode::Opaque)
            )
            .is_err()
    );
    assert_eq!(
        renderer.capture(&gpu, [1, 1]).unwrap(),
        [100, 50, 25, 255],
        "invalid upload preserves prior valid frame"
    );
}

#[test]
#[ignore = "requires Vulkan; independent center-fill crop geometry"]
fn cpu_frame_center_fill_crops_both_axes_without_stretching() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    // 4x2 top red, bottom green; blue edge columns. Square fill crops the edges.
    let pixels = [
        0, 0, 255, 255, 255, 0, 0, 255, 255, 0, 0, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 255, 0,
        255, 0, 255, 0, 255, 0, 0, 255, 255,
    ];
    renderer
        .upload(
            &gpu,
            frame(&pixels, 4, 2, 16, PixelFormat::Rgba8, AlphaMode::Opaque),
        )
        .unwrap();
    assert_eq!(
        renderer.capture(&gpu, [2, 2]).unwrap(),
        [
            255, 0, 0, 255, 255, 0, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255
        ]
    );
    // Portrait source to square output: top and bottom blue rows cropped.
    let portrait = [
        0, 0, 255, 255, 0, 0, 255, 255, 255, 0, 0, 255, 0, 255, 0, 255, 255, 0, 0, 255, 0, 255, 0,
        255, 0, 0, 255, 255, 0, 0, 255, 255,
    ];
    renderer
        .upload(
            &gpu,
            frame(&portrait, 2, 4, 8, PixelFormat::Rgba8, AlphaMode::Opaque),
        )
        .unwrap();
    assert_eq!(
        renderer.capture(&gpu, [2, 2]).unwrap(),
        [
            255, 0, 0, 255, 0, 255, 0, 255, 255, 0, 0, 255, 0, 255, 0, 255
        ]
    );
}

#[test]
#[ignore = "requires Vulkan; alpha must be premultiplied before linear sampling"]
fn straight_and_premultiplied_transparent_neighbors_filter_identically() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    for (format, straight, premultiplied) in [
        (
            PixelFormat::Rgba8,
            [255, 0, 0, 255, 0, 0, 255, 0],
            [255, 0, 0, 255, 0, 0, 0, 0],
        ),
        (
            PixelFormat::Bgra8,
            [0, 0, 255, 255, 255, 0, 0, 0],
            [0, 0, 255, 255, 0, 0, 0, 0],
        ),
    ] {
        renderer
            .upload(&gpu, frame(&straight, 2, 1, 8, format, AlphaMode::Straight))
            .unwrap();
        let actual = renderer.capture(&gpu, [1, 1]).unwrap();
        renderer
            .upload(
                &gpu,
                frame(&premultiplied, 2, 1, 8, format, AlphaMode::Premultiplied),
            )
            .unwrap();
        let expected = renderer.capture(&gpu, [1, 1]).unwrap();
        assert_eq!(actual, expected, "equivalent alpha inputs {format:?}");
        // Half of 255 lies between two codes and the GPU may round it either way.
        assert!(
            matches!(actual[..], [127 | 128, 0, 0, 255]),
            "transparent blue must not leak through filtering: {actual:?}"
        );
    }
}
