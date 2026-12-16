use super::*;
use wlr_content::{RawImage, TextureAddress, TextureFilter, TextureSampling};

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
    assert_eq!(source.decoded_bytes(), 12);
    assert_eq!(
        reservation(&source).unwrap(),
        4,
        "one GPU canvas, all three CPU frames retained"
    );
    let mut first = RetainedFrames::new(&source);
    let mut second = RetainedFrames::new(&source);
    let mut uploads = Vec::new();
    for (millis, changed, rgba) in [
        (0, false, [255, 0, 0, 255]),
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
        let before = uploads.len();
        assert_eq!(
            first.upload_if_changed(Duration::from_millis(millis), |frame| {
                uploads.push(<[u8; 4]>::try_from(frame.rgba.as_slice()).unwrap());
            }),
            changed,
            "active ms={millis}"
        );
        assert_eq!(uploads.len(), before + usize::from(changed));
        if changed {
            assert_eq!(uploads.last(), Some(&rgba), "active ms={millis}");
        }
    }
    // Reconnect/new output starts upload0, then selects the requested nonzero
    // timestamp before its first draw; it cannot inherit first's upload index.
    assert!(
        second.upload_if_changed(Duration::from_millis(300), |frame| {
            assert_eq!(frame.rgba, [0, 0, 255, 255]);
        })
    );
    assert_eq!(first.uploaded, 0);
    assert_eq!(second.uploaded, 2);
    assert!(first.is_animated());
}

#[test]
fn script_clock_pins_the_frame_until_released_to_the_scene_clock() {
    // Decision `scene/get-texture-animation`: a detached ITextureAnimation position replaces the scene
    // time for frame selection; None follows the scene clock again.
    fn retained(timed: &mut TimedSource) -> &mut RetainedFrames {
        match timed {
            TimedSource::Retained(frames) => frames,
            TimedSource::Video(_) => unreachable!("built from retained frames"),
        }
    }
    let mut timed = TimedSource::new(&animated(true));
    timed.set_clock(Some(Duration::from_millis(150))).unwrap();
    for scene in [0, 320, 999] {
        let source = retained(&mut timed);
        source.upload_if_changed(Duration::from_millis(scene), |frame| {
            assert_eq!(frame.rgba, [0, 255, 0, 255], "pinned at scene ms={scene}");
        });
        assert_eq!(source.uploaded, 1);
    }
    timed.set_clock(None).unwrap();
    assert!(
        retained(&mut timed).upload_if_changed(Duration::from_millis(320), |frame| {
            assert_eq!(frame.rgba, [0, 0, 255, 255]);
        })
    );
}

#[test]
fn finite_gif_holds_final_canvas_and_static_sources_never_upload_again() {
    let mut source = RetainedFrames::new(&animated(false));
    let mut writes = 0;
    assert!(
        source.upload_if_changed(Duration::from_millis(350), |frame| {
            writes += 1;
            assert_eq!(frame.rgba, [0, 0, 255, 255]);
        })
    );
    assert!(!source.upload_if_changed(Duration::MAX, |_| {
        writes += 1;
    }));
    assert_eq!(writes, 1);
    assert!(source.upload_if_changed(Duration::ZERO, |frame| assert_eq!(
        frame.rgba,
        [255, 0, 0, 255]
    )));
    let mut source = RetainedFrames::new(&still(1, 1, vec![19, 37, 83, 255]));
    assert!(!source.is_animated());
    for time in [Duration::ZERO, Duration::MAX, Duration::from_secs(1)] {
        assert!(!source.upload_if_changed(time, |_| panic!("static source reupload")));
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
        assert!(reservation(&source).is_err());
    }
    let repeat = still(2, 1, vec![255, 0, 0, 255, 0, 255, 0, 255]);
    let clamp = repeat.with_sampling(sampling(
        TextureAddress::ClampToEdge,
        TextureFilter::Nearest,
    ));
    assert!(
        std::ptr::eq(
            repeat.frame_at(Duration::ZERO),
            clamp.frame_at(Duration::ZERO)
        ),
        "same immutable Arc pixels"
    );
    assert_eq!(reservation(&repeat).unwrap(), 8);
    assert_eq!(
        reservation(&clamp).unwrap(),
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
fn source_upload_counter_is_checked_sticky_and_noop_selection_does_not_submit() {
    use std::sync::atomic::{AtomicBool, AtomicU64};
    let counter = crate::SourceUploadCounter::default();
    assert_eq!(counter.snapshot(), Some(0));
    let mut source = RetainedFrames::new(&animated(true));
    // Initial source upload is counted by ImageTarget::write_source; this
    // callback is a driver-free injection at the changed-frame boundary.
    counter.record();
    assert!(!source.upload_if_changed(Duration::ZERO, |_| counter.record()));
    assert_eq!(counter.snapshot(), Some(1));
    assert!(source.upload_if_changed(Duration::from_millis(100), |_| counter.record()));
    assert_eq!(counter.snapshot(), Some(2));
    assert!(!source.upload_if_changed(Duration::from_millis(150), |_| counter.record()));
    assert_eq!(counter.snapshot(), Some(2));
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
