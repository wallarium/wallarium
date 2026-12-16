//! Independent literal oracle; no second FFmpeg filter constructs expectations.
use std::time::Duration;
use wlr_content::{CpuYuv420FrameView, Yuv420Color, Yuv420Format};
use wlr_render::{FrameRenderer, Gpu};

const UV: [[u8; 2]; 4] = [[84, 184], [168, 72], [128, 128], [96, 160]];
const EXPECTED: [[[u8; 3]; 4]; 2] = [
    [
        [230, 121, 50],
        [43, 160, 217],
        [140, 140, 140],
        [194, 130, 77],
    ],
    [
        [207, 96, 21],
        [2, 135, 193],
        [115, 115, 115],
        [169, 106, 50],
    ],
];
fn palette_index(x: usize, y: usize) -> usize {
    if y < 2 { x / 2 } else { 3 - x / 2 }
}
#[test]
fn nv12_oracle_rejects_wrong_transfer_and_interpolated_chroma() {
    let correct = EXPECTED[0][0];
    for wrong in [[229_u8, 107, 35], [140, 140, 136]] {
        assert!(correct.iter().zip(wrong).any(|(&a, b)| a.abs_diff(b) >= 8));
    }
    assert_ne!(palette_index(1, 0), palette_index(2, 0));
    assert_ne!(palette_index(0, 0), palette_index(0, 2));
}
#[test]
#[ignore = "requires Vulkan; fixed 64-pixel two-frame NV12 oracle"]
fn nv12_conversion_preserves_420_edges_transfer_and_reupload() {
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let uv: Vec<u8> = (0..2)
        .flat_map(|y| (0..4).flat_map(move |x| UV[palette_index(2 * x, 2 * y)]))
        .collect();
    for (index, luma) in [126_u8, 103].into_iter().enumerate() {
        let y = [luma; 32];
        renderer
            .upload_yuv420(
                &gpu,
                CpuYuv420FrameView {
                    y: &y,
                    uv: &uv,
                    width: 8,
                    height: 4,
                    y_stride: 8,
                    uv_stride: 8,
                    timestamp: Duration::from_millis(20 * index as u64),
                    format: Yuv420Format::Nv12,
                    color: Yuv420Color::BT709_LIMITED,
                },
            )
            .unwrap();
        let rgba = renderer.capture(&gpu, [8, 4]).unwrap();
        assert_eq!(rgba.len(), 128);
        for row in 0..4 {
            for col in 0..8 {
                let pixel = &rgba[(row * 8 + col) * 4..][..4];
                let expected = EXPECTED[index][palette_index(col, row)];
                for channel in 0..3 {
                    assert!(
                        pixel[channel].abs_diff(expected[channel]) <= 3,
                        "frame {index}, ({col},{row}), channel {channel}: {pixel:?} != {expected:?}"
                    );
                }
                assert_eq!(pixel[3], 255);
            }
        }
    }
}

#[test]
#[ignore = "requires Vulkan; signed LUT toe and out-of-gamut fixed literals"]
fn nv12_negative_and_out_of_gamut_keep_native_clipping_order() {
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    for (codes, expected) in [
        ([0, 0, 255], [214, 0, 0]),
        ([255, 255, 0], [65, 255, 255]),
        ([16, 128, 128], [0, 0, 0]),
        ([235, 128, 128], [255, 255, 255]),
        ([15, 128, 128], [0, 0, 0]),
        ([236, 128, 128], [255, 255, 255]),
        ([16, 127, 129], [5, 0, 0]),
        ([64, 0, 0], [0, 162, 0]),
    ] {
        let y = [codes[0]; 4];
        let uv = [codes[1], codes[2]];
        renderer
            .upload_yuv420(
                &gpu,
                CpuYuv420FrameView {
                    y: &y,
                    uv: &uv,
                    width: 2,
                    height: 2,
                    y_stride: 2,
                    uv_stride: 2,
                    timestamp: Duration::ZERO,
                    format: Yuv420Format::Nv12,
                    color: Yuv420Color::BT709_LIMITED,
                },
            )
            .unwrap();
        let rgba = renderer.capture(&gpu, [2, 2]).unwrap();
        for pixel in rgba.as_chunks::<4>().0 {
            for c in 0..3 {
                assert!(
                    pixel[c].abs_diff(expected[c]) <= 3,
                    "{codes:?}: {pixel:?} != {expected:?}"
                );
            }
            assert_eq!(pixel[3], 255);
        }
    }
}
