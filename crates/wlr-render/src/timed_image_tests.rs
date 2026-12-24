use super::*;
use crate::{SceneRenderer, readback};
use wlr_content::DecodedImage;

fn sampling(address: TextureAddress, filter: TextureFilter) -> TextureSampling {
    TextureSampling {
        address,
        mag: filter,
        min: filter,
        mip: filter,
    }
}
fn still(width: u32, height: u32, rgba: Vec<u8>) -> RawImageSource {
    RawImageSource::new(
        RawImage::Static(DecodedImage {
            width,
            height,
            rgba,
        }),
        sampling(TextureAddress::Repeat, TextureFilter::Linear),
    )
}

// First-party literal GIF: three 1x1 full canvases, red/green/blue, delays
// 100/200/50ms. Four-bit LZW clear8/index/end9 needs no external encoder.
fn gif(infinite: bool) -> Vec<u8> {
    let mut data = b"GIF89a\x01\0\x01\0\xf2\0\0".to_vec();
    for rgb in [
        [0, 0, 0],
        [255, 0, 0],
        [0, 255, 0],
        [0, 0, 255],
        [255, 255, 255],
        [255, 255, 0],
        [255, 0, 255],
        [0, 255, 255],
    ] {
        data.extend(rgb);
    }
    if infinite {
        data.extend_from_slice(b"\x21\xff\x0bNETSCAPE2.0\x03\x01\0\0\0");
    }
    for (index, delay) in [(1u8, 10u16), (2, 20), (3, 5)] {
        data.extend_from_slice(&[0x21, 0xf9, 4, 4]);
        data.extend_from_slice(&delay.to_le_bytes());
        data.extend_from_slice(b"\0\0\x2c\0\0\0\0\x01\0\x01\0\0\x03\x02");
        data.extend_from_slice(&[8 | (index << 4), 9, 0]);
    }
    data.push(0x3b);
    data
}
fn animated(infinite: bool) -> RawImageSource {
    RawImageSource::new(
        wlr_content::decode_raw_image(
            &gif(infinite),
            "renamed-input.bin",
            wlr_content::Limits::default(),
            &mut || Ok(()),
        )
        .unwrap(),
        sampling(TextureAddress::Repeat, TextureFilter::Linear),
    )
}

#[test]
fn gif_upload_selection_uses_active_time_exact_boundaries_pause_seek_repeat_and_per_output_state() {
    let source = animated(true);
    assert_eq!(source.frame_count(), 3);
    assert_eq!(
        reservation(&source, true).unwrap(),
        4,
        "one GPU canvas; the frames stay compressed on the CPU"
    );
    let mut first = RetainedFrames::new(&source);
    let mut second = RetainedFrames::new(&source);
    for (millis, changed, rgba) in [
        (0, true, [255, 0, 0, 255]),
        (99, false, [255, 0, 0, 255]),
        (100, true, [0, 255, 0, 255]),
        (200, false, [0, 255, 0, 255]),
        (300, true, [0, 0, 255, 255]),
        (349, false, [0, 0, 255, 255]),
        (350, true, [255, 0, 0, 255]),
        (450, true, [0, 255, 0, 255]),
        (10, true, [255, 0, 0, 255]),
        (10, false, [255, 0, 0, 255]),
    ] {
        let time = Duration::from_millis(millis);
        assert_eq!(first.select(time).is_some(), changed, "active ms={millis}");
        assert_eq!(shown(&first), rgba, "active ms={millis}");
    }
    // A new output selects the requested nonzero timestamp before its first
    // draw; it cannot inherit the first one's frame.
    assert_eq!(second.select(Duration::from_millis(300)), Some(2));
    assert_eq!(first.shown, Some(0));
    assert!(first.is_animated());
}

/// Pixels of the 1x1 frame the canvas holds.
fn shown(frames: &RetainedFrames) -> [u8; 4] {
    let RawImage::Animated(store) = frames.source.image() else {
        panic!("animated source");
    };
    store.rgba(frames.shown.unwrap()).rgba.try_into().unwrap()
}

#[test]
fn script_clock_pins_the_frame_until_released_to_the_scene_clock() {
    // Decision `scene/get-texture-animation`: a detached ITextureAnimation position replaces the scene
    // time for frame selection; None follows the scene clock again.
    let mut frames = RetainedFrames::new(&animated(true));
    frames.clock = Some(Duration::from_millis(150));
    for scene in [0, 320, 999] {
        frames.select(Duration::from_millis(scene));
        assert_eq!(frames.shown, Some(1), "pinned at scene ms={scene}");
    }
    frames.clock = None;
    assert_eq!(frames.select(Duration::from_millis(320)), Some(2));
}

#[test]
fn finite_gif_holds_final_canvas_and_static_sources_never_upload_again() {
    let mut source = RetainedFrames::new(&animated(false));
    assert_eq!(source.select(Duration::from_millis(350)), Some(2));
    assert_eq!(source.select(Duration::MAX), None);
    assert_eq!(source.select(Duration::ZERO), Some(0));
    let mut source = RetainedFrames::new(&still(1, 1, vec![19, 37, 83, 255]));
    assert!(!source.is_animated());
    for time in [Duration::ZERO, Duration::MAX, Duration::from_secs(1)] {
        assert_eq!(
            source.select(time),
            None,
            "a still picture is uploaded once"
        );
    }
}

#[test]
fn public_malformed_canvases_refuse_before_gpu_and_shared_pixels_keep_binding_policies_independent()
{
    for source in [
        still(0, 1, vec![]),
        still(8193, 1, vec![]),
        still(8192, 8192, vec![]),
        still(3, 2, vec![0; 23]),
        still(3, 2, vec![0; 25]),
    ] {
        assert!(reservation(&source, true).is_err());
    }
    let repeat = still(2, 1, vec![255, 0, 0, 255, 0, 255, 0, 255]);
    let clamp = repeat.with_sampling(sampling(
        TextureAddress::ClampToEdge,
        TextureFilter::Nearest,
    ));
    assert!(
        std::ptr::eq(repeat.image(), clamp.image()),
        "same immutable Arc pixels"
    );
    assert_eq!(reservation(&repeat, true).unwrap(), 8);
    assert_eq!(
        reservation(&clamp, true).unwrap(),
        8,
        "each GPU usage reserves its own canvas"
    );
    let a = authored::sampler_descriptor(repeat.sampling());
    let b = authored::sampler_descriptor(clamp.sampling());
    assert_eq!(a.address_mode_u, wgpu::AddressMode::Repeat);
    assert_eq!(a.address_mode_v, wgpu::AddressMode::Repeat);
    assert_eq!(a.mag_filter, wgpu::FilterMode::Linear);
    assert_eq!(a.min_filter, wgpu::FilterMode::Linear);
    assert_eq!(b.address_mode_u, wgpu::AddressMode::ClampToEdge);
    assert_eq!(b.mag_filter, wgpu::FilterMode::Nearest);
    assert_eq!(b.min_filter, wgpu::FilterMode::Nearest);
    // Independent literal samples of that red/green row. UV1.25 distinguishes
    // repeat(red) from clamp(green); UV0.5 distinguishes linearhalf from nearest.
    assert_eq!(sample_row(1.25, true, false), [255, 0, 0, 255]);
    assert_eq!(sample_row(1.25, false, false), [0, 255, 0, 255]);
    assert_eq!(sample_row(0.5, false, true), [128, 128, 0, 255]);
    assert_eq!(sample_row(0.5, false, false), [0, 255, 0, 255]);
}

fn sample_row(u: f64, repeat: bool, linear: bool) -> [u8; 4] {
    let colors = [[255., 0., 0., 255.], [0., 255., 0., 255.]];
    let coordinate = if repeat {
        u - u.floor()
    } else {
        u.clamp(0., 1.)
    };
    let fetch = |index: i32| {
        colors[if repeat {
            index.rem_euclid(2)
        } else {
            index.clamp(0, 1)
        } as usize]
    };
    if !linear {
        return fetch((coordinate * 2.).floor() as i32).map(|v| v as u8);
    }
    let position = coordinate * 2. - 0.5;
    let left = position.floor() as i32;
    let fraction = position - position.floor();
    let a = fetch(left);
    let b = fetch(left + 1);
    std::array::from_fn(|c| (a[c] * (1. - fraction) + b[c] * fraction).round() as u8)
}

#[test]
fn source_upload_counter_is_checked_and_sticky() {
    use std::sync::atomic::{AtomicBool, AtomicU64};
    let counter = crate::SourceUploadCounter::default();
    assert_eq!(counter.snapshot(), Some(0));
    counter.record();
    assert_eq!(counter.snapshot(), Some(1));
    let near_overflow = crate::SourceUploadCounter {
        value: AtomicU64::new(u64::MAX - 1),
        overflow: AtomicBool::new(false),
    };
    near_overflow.record();
    assert_eq!(near_overflow.snapshot(), Some(u64::MAX));
    near_overflow.record();
    assert_eq!(near_overflow.snapshot(), None);
    near_overflow.record();
    assert_eq!(
        near_overflow.snapshot(),
        None,
        "overflow cannot become a measurable zero"
    );
}

/// A BC sheet whose 6x5 frames start at every offset inside a block.
fn sheet(format: u32, block: usize) -> Vec<u8> {
    const SIDE: u32 = 32;
    let words = |out: &mut Vec<u8>, values: &[u32]| {
        out.extend(values.iter().flat_map(|value| value.to_le_bytes()));
    };
    let page: Vec<u8> = (0..(SIDE / 4 * SIDE / 4) * block as u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();
    let mut out = b"TEXV0005\0TEXI0001\0".to_vec();
    words(&mut out, &[format, 2 | 4, 6, 5, 6, 5, 0]);
    out.extend_from_slice(b"TEXB0002\0");
    words(&mut out, &[1, 1, SIDE, SIDE, 0, 0, page.len() as u32]);
    out.extend(page);
    out.extend_from_slice(b"TEXS0002\0");
    words(&mut out, &[16]);
    for index in 0..16u32 {
        // The last frame touches the far corner of the page.
        let origin = if index == 15 {
            [26, 27]
        } else {
            [index % 4 * 5, index / 4 * 5]
        };
        words(&mut out, &[0]);
        for value in [0.1, origin[0] as f32, origin[1] as f32, 6., 0., 0., 5.] {
            out.extend(f32::to_le_bytes(value));
        }
    }
    out
}

#[test]
fn block_compressed_frames_reach_the_canvas_at_every_offset() {
    let root = tempfile::tempdir().unwrap();
    let write = |name: &str, bytes: &[u8]| {
        let path = root.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    };
    write(
        "shaders/genericimage2.vert",
        include_bytes!("../../wlr-content/src/shader/reference/genericimage2.vert"),
    );
    write(
        "shaders/genericimage2.frag",
        include_bytes!("../../wlr-content/src/shader/reference/genericimage2.frag"),
    );
    write(
        "project.json",
        br#"{"type":"scene","title":"sheet","file":"scene.json"}"#,
    );
    write(
        "models/sheet.json",
        br#"{"material":"materials/sheet.json"}"#,
    );
    write(
        "materials/sheet.json",
        br#"{"passes":[{"shader":"genericimage2","blending":"translucent","textures":["sheet"]}]}"#,
    );
    write(
        "scene.json",
        br#"{"general":{"orthogonalprojection":{"width":6,"height":5}},"objects":[{"image":"models/sheet.json","origin":"3 2.5 0","size":"6 5"}]}"#,
    );
    let with_bc = Gpu::new(Gpu::instance(), None).unwrap();
    let without_bc = authored::tests::gpu_without_bc();
    for (format, block) in [(7, 8), (6, 16), (4, 16)] {
        write("materials/sheet.tex", &sheet(format, block));
        let scene = wlr_content::load_scene(root.path(), None).unwrap();
        let wlr_content::ImageSource::Raw(source) = &scene.images[0].source else {
            panic!("a sheet is an animated source");
        };
        assert_eq!(source.frame_count(), 16);
        for gpu in [&with_bc, &without_bc] {
            // Drivers may round interpolated block colours differently.
            let allowed = if gpu.bc_textures() { 6 } else { 0 };
            let mut renderer =
                SceneRenderer::new(gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
            // Backwards as well: a clock may jump.
            for index in (0..16).chain([3, 12, 0]) {
                let time = Duration::from_millis(index * 100 + 50);
                renderer.capture(gpu, [6, 5], time, 0).unwrap();
                let target = renderer.timed_images[0].0;
                let actual = readback(gpu, &renderer.targets[target], [6, 5]).unwrap();
                let expected = source.frame_at(time);
                let worst = actual
                    .iter()
                    .zip(&expected.rgba)
                    .map(|(a, b)| a.abs_diff(*b))
                    .max();
                assert!(
                    worst <= Some(allowed),
                    "format {format} frame {index}: {worst:?} > {allowed}"
                );
            }
            // A production that fails before its submission loses the copy.
            let time = Duration::from_millis(50);
            let target = renderer.timed_images[0].0;
            let shown = readback(gpu, &renderer.targets[target], [6, 5]).unwrap();
            let mut encoder = gpu.device.create_command_encoder(&Default::default());
            drop(crate::begin_pass(
                &mut encoder,
                &renderer.targets[target].view,
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
            ));
            gpu.queue.submit([encoder.finish()]);
            renderer.production_submitted = false;
            renderer.capture(gpu, [6, 5], time, 0).unwrap();
            assert_eq!(
                readback(gpu, &renderer.targets[target], [6, 5]).unwrap(),
                shown
            );
        }
    }
}
