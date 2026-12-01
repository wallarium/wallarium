use super::*;

use image::{ExtendedColorType, ImageEncoder};

fn decode(bytes: &[u8]) -> Result<RawImage, ContentError> {
    decode_raw_image(bytes, "fixture.bin", Limits::default(), &mut || Ok(()))
}

// Palette zero is deliberately nonblack: Background disposal must produce
// transparent pixels under the chosen image decoder policy, not palette zero.
const PALETTE: [[u8; 3]; 8] = [
    [37, 41, 43],
    [255, 0, 0],
    [0, 255, 0],
    [0, 0, 255],
    [255, 255, 255],
    [255, 255, 0],
    [255, 0, 255],
    [0, 255, 255],
];

struct GifFrame<'pixels> {
    rect: [u16; 4],
    delay: u16,
    disposal: u8,
    transparent: bool,
    indices: &'pixels [u8],
}

fn frame(indices: &[u8], delay: u16) -> GifFrame<'_> {
    GifFrame {
        rect: [0, 0, indices.len() as u16, 1],
        delay,
        disposal: 1,
        transparent: false,
        indices,
    }
}

fn gif(size: [u16; 2], repeats: Option<u16>, frames: &[GifFrame<'_>]) -> Vec<u8> {
    let mut bytes = b"GIF89a".to_vec();
    for side in size {
        bytes.extend_from_slice(&side.to_le_bytes());
    }
    bytes.extend_from_slice(&[0xf2, 0, 0]);
    for color in PALETTE {
        bytes.extend_from_slice(&color);
    }
    if let Some(repeats) = repeats {
        bytes.extend_from_slice(b"\x21\xff\x0bNETSCAPE2.0\x03\x01");
        bytes.extend_from_slice(&repeats.to_le_bytes());
        bytes.push(0);
    }
    for frame in frames {
        assert_eq!(
            frame.indices.len(),
            usize::from(frame.rect[2]) * usize::from(frame.rect[3]),
            "fixture rectangle and pixels"
        );
        bytes.extend_from_slice(&[
            0x21,
            0xf9,
            4,
            (frame.disposal << 2) | u8::from(frame.transparent),
        ]);
        bytes.extend_from_slice(&frame.delay.to_le_bytes());
        bytes.extend_from_slice(&[0, 0, 0x2c]);
        for coordinate in frame.rect {
            bytes.extend_from_slice(&coordinate.to_le_bytes());
        }
        bytes.extend_from_slice(&[0, 3]);
        // Minimum code size3 gives clear8/end9. Reset before each index, so all
        // fixture codes remain four bits; no production LZW encoder is needed.
        let mut packed = Vec::new();
        for index in frame.indices {
            assert!(*index < 8, "fixture palette index");
            packed.push(8 | (*index << 4));
        }
        packed.push(9);
        for block in packed.chunks(255) {
            bytes.push(block.len() as u8);
            bytes.extend_from_slice(block);
        }
        bytes.push(0);
    }
    bytes.push(0x3b);
    bytes
}

fn opaque(index: usize) -> [u8; 4] {
    let [red, green, blue] = PALETTE[index];
    [red, green, blue, 255]
}

fn pixels(image: &DecodedImage) -> Vec<[u8; 4]> {
    image.rgba.as_chunks::<4>().0.to_vec()
}

#[test]
fn gif_subrect_transparency_keep_background_and_previous_have_independent_pixel_oracles() {
    let frames = [
        GifFrame {
            rect: [0, 0, 3, 2],
            indices: &[1; 6],
            ..frame(&[], 10)
        },
        GifFrame {
            rect: [1, 0, 2, 1],
            indices: &[2, 0],
            transparent: true,
            ..frame(&[], 10)
        },
        GifFrame {
            rect: [0, 1, 1, 1],
            indices: &[3],
            disposal: 2,
            ..frame(&[], 10)
        },
        GifFrame {
            rect: [2, 1, 1, 1],
            indices: &[5],
            disposal: 3,
            ..frame(&[], 10)
        },
        GifFrame {
            rect: [2, 0, 1, 1],
            indices: &[4],
            ..frame(&[], 10)
        },
    ];
    let decoded = decode(&gif([3, 2], Some(0), &frames)).unwrap();
    let RawImage::Animated(animation) = decoded else {
        panic!("GIF must retain its frames")
    };
    let red = opaque(1);
    let green = opaque(2);
    let blue = opaque(3);
    let yellow = opaque(5);
    let white = opaque(4);
    let expected = [
        [red, red, red, red, red, red],
        [red, green, red, red, red, red],
        [red, green, red, blue, red, red],
        [red, green, red, [0; 4], red, yellow],
        [red, green, white, [0; 4], red, red],
    ];
    for (index, (image, expected)) in animation.frames().zip(expected).enumerate() {
        assert_eq!(pixels(image), expected, "composited frame {index}");
    }
    assert_eq!(animation.decoded_bytes(), 5 * 3 * 2 * 4);
}

#[test]
fn gif_sampling_preserves_variable_delays_exact_boundaries_pause_backward_and_large_time() {
    let source = gif(
        [1, 1],
        Some(0),
        &[frame(&[1], 10), frame(&[2], 20), frame(&[3], 5)],
    );
    let decoded = decode(&source).unwrap();
    let RawImage::Animated(animation) = &decoded else {
        panic!("animated GIF expected")
    };
    assert_eq!(animation.cycle_duration(), Duration::from_millis(350));
    assert_eq!(animation.repeat(), AnimationRepeat::Infinite);
    for (millis, index) in [
        (0, 0),
        (99, 0),
        (100, 1),
        (299, 1),
        (300, 2),
        (349, 2),
        (350, 0),
        (450, 1),
        (10, 0),
    ] {
        assert_eq!(
            animation.frame_index(Duration::from_millis(millis)),
            index,
            "active millisecond {millis}"
        );
        assert_eq!(decoded.frame_index(Duration::from_millis(millis)), index);
        assert_eq!(
            pixels(decoded.frame_at(Duration::from_millis(millis))),
            [opaque(index + 1)]
        );
    }
    let paused = Duration::from_millis(200);
    assert!(
        std::ptr::eq(animation.frame_at(paused), animation.frame_at(paused)),
        "paused sample borrows the same retained surface"
    );
    assert_eq!(
        animation.frame_index(Duration::MAX),
        ((Duration::MAX.as_nanos() % 350_000_000) >= 300_000_000) as usize
            + ((Duration::MAX.as_nanos() % 350_000_000) >= 100_000_000) as usize
    );
}

#[test]
fn absent_repeat_is_once_positive_repeat_adds_playthrough_then_freezes_final_frame() {
    for (repeat, total) in [(None, 1), (Some(1), 2), (Some(2), 3)] {
        let decoded = decode(&gif([1, 1], repeat, &[frame(&[1], 10), frame(&[2], 10)])).unwrap();
        let RawImage::Animated(animation) = decoded else {
            panic!("GIF frames retained")
        };
        assert_eq!(
            animation.repeat(),
            AnimationRepeat::Finite(NonZeroU32::new(total).unwrap())
        );
        let end = u64::from(total) * 200;
        if total > 1 {
            assert_eq!(
                animation.frame_index(Duration::from_millis(200)),
                0,
                "next complete playthrough"
            );
        }
        assert_eq!(
            animation.frame_index(Duration::from_millis(end)),
            1,
            "finite exact end keeps final surface"
        );
        assert_eq!(animation.frame_index(Duration::MAX), 1);
    }
}

#[test]
fn zero_delay_floor_is_ten_ms_and_single_frame_remains_nonempty() {
    let decoded = decode(&gif([1, 1], Some(0), &[frame(&[1], 0), frame(&[2], 1)])).unwrap();
    let RawImage::Animated(animation) = decoded else {
        panic!("GIF frames retained")
    };
    assert_eq!(animation.cycle_duration(), Duration::from_millis(20));
    assert_eq!(animation.frame_index(Duration::from_millis(9)), 0);
    assert_eq!(animation.frame_index(Duration::from_millis(10)), 1);
    assert_eq!(animation.frame_index(Duration::from_millis(20)), 0);
    let one = decode(&gif([1, 1], None, &[frame(&[3], 0)])).unwrap();
    assert_eq!(one.frame_count(), 1);
    assert_eq!(pixels(one.frame_at(Duration::MAX)), [opaque(3)]);
}

fn png_bytes() -> Vec<u8> {
    let mut result = Vec::new();
    image::codecs::png::PngEncoder::new(&mut result)
        .write_image(
            &[17, 23, 31, 0, 41, 43, 47, 128],
            2,
            1,
            ExtendedColorType::Rgba8,
        )
        .unwrap();
    result
}

#[test]
fn png_alpha_and_static_sampling_preserve_exact_rgba() {
    let decoded = decode_raw_image(
        &png_bytes(),
        "misleading.gif",
        Limits::default(),
        &mut || Ok(()),
    )
    .unwrap();
    assert!(matches!(decoded, RawImage::Static(_)));
    assert_eq!(decoded.extent(), [2, 1]);
    assert_eq!(decoded.frame_count(), 1);
    assert_eq!(decoded.decoded_bytes(), 8);
    assert_eq!(decoded.frame_index(Duration::MAX), 0);
    assert_eq!(
        decoded.frame_at(Duration::MAX).rgba,
        [17, 23, 31, 0, 41, 43, 47, 128]
    );
}

#[test]
fn jpeg_dimensions_and_encoded_color_survive_decoder() {
    let mut source = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut source, 100)
        .encode(&[81, 121, 161, 81, 121, 161], 2, 1, ExtendedColorType::Rgb8)
        .unwrap();
    let decoded = decode(&source).unwrap();
    assert_eq!(decoded.extent(), [2, 1]);
    for pixel in pixels(decoded.frame_at(Duration::ZERO)) {
        for (actual, expected) in pixel[..3].iter().zip([81u8, 121, 161]) {
            assert!(
                actual.abs_diff(expected) <= 3,
                "JPEG channel {actual} vs {expected}"
            );
        }
        assert_eq!(pixel[3], 255);
    }
}

#[test]
fn lossless_webp_with_png_name_is_sniffed_and_decoded_exactly() {
    let rgba = [11, 19, 27, 255, 61, 79, 97, 128];
    let mut source = Vec::new();
    image::codecs::webp::WebPEncoder::new_lossless(&mut source)
        .encode(&rgba, 2, 1, ExtendedColorType::Rgba8)
        .unwrap();
    let decoded =
        decode_raw_image(&source, "authored.png", Limits::default(), &mut || Ok(())).unwrap();
    assert_eq!(decoded.extent(), [2, 1]);
    assert_eq!(decoded.frame_at(Duration::ZERO).rgba, rgba);
}

fn invalid_result(result: Result<RawImage, ContentError>, contains: &str) {
    let error = result.unwrap_err();
    assert!(
        matches!(error, ContentError::Invalid { .. }),
        "expected invalid: {error}"
    );
    assert!(
        error.to_string().contains(contains),
        "{error}: expected {contains}"
    );
}

#[test]
fn retained_and_scratch_are_admitted_before_decode_and_scene_budget_also_applies() {
    let source = gif([1, 1], None, &[frame(&[1], 10), frame(&[2], 10)]);
    // Two retained4B canvases plus three4B scratch canvases.
    let tight = Limits {
        decoded_bytes: 19,
        ..Limits::default()
    };
    invalid_result(
        decode_raw_image(&source, "budget.gif", tight, &mut || Ok(())),
        "scratch",
    );
    let exact = Limits {
        decoded_bytes: 20,
        ..tight
    };
    assert_eq!(
        decode_raw_image(&source, "budget.gif", exact, &mut || Ok(()))
            .unwrap()
            .decoded_bytes(),
        8
    );
    let scene = Limits {
        scene_decoded_bytes: 19,
        ..Limits::default()
    };
    invalid_result(
        decode_raw_image(&source, "scene.gif", scene, &mut || Ok(())),
        "scratch",
    );
    let png = png_bytes();
    invalid_result(
        decode_raw_image(
            &png,
            "static.png",
            Limits {
                decoded_bytes: 31,
                ..Limits::default()
            },
            &mut || Ok(()),
        ),
        "scratch",
    );
}

#[test]
fn encoded_and_dimensions_refuse_before_codec_or_large_allocations() {
    let source = gif([1, 1], None, &[frame(&[1], 10)]);
    invalid_result(
        decode_raw_image(
            &source,
            "encoded.gif",
            Limits {
                asset_bytes: source.len() - 1,
                ..Limits::default()
            },
            &mut || Ok(()),
        ),
        "encoded",
    );
    let mut huge = source;
    huge[6..8].copy_from_slice(&u16::MAX.to_le_bytes());
    invalid_result(decode(&huge), "dimensions");
    let mut zero = png_bytes();
    zero[16..20].copy_from_slice(&0u32.to_be_bytes());
    invalid_result(decode(&zero), "dimensions");
}

#[test]
fn gif_rejects_empty_outside_canvas_count_duration_and_unknown_disposal() {
    invalid_result(decode(&gif([1, 1], None, &[])), "no image frames");
    let outside = gif(
        [1, 1],
        None,
        &[GifFrame {
            rect: [1, 0, 1, 1],
            ..frame(&[1], 10)
        }],
    );
    invalid_result(decode(&outside), "outside canvas");
    let frames: Vec<_> = (0..513).map(|_| frame(&[1], 10)).collect();
    invalid_result(decode(&gif([1, 1], None, &frames)), "512");
    let frames: Vec<_> = (0..133).map(|_| frame(&[1], u16::MAX)).collect();
    invalid_result(decode(&gif([1, 1], None, &frames)), "one day");
    let unknown = gif(
        [1, 1],
        None,
        &[GifFrame {
            disposal: 7,
            ..frame(&[1], 10)
        }],
    );
    assert!(matches!(
        decode(&unknown),
        Err(ContentError::Unsupported { .. })
    ));
}

#[test]
fn gif_truncation_and_corrupt_lzw_do_not_become_static_or_partial_success() {
    let source = gif([1, 1], Some(0), &[frame(&[1], 10), frame(&[2], 10)]);
    for end in 0..source.len() {
        assert!(decode(&source[..end]).is_err(), "truncated GIF at {end}");
    }
    let mut corrupt = source;
    // Fixture image data starts with the first clear/index byte, after descriptor,
    // LZW minimum code size and subblock length. All-ones names invalid code15.
    let descriptor = corrupt
        .windows(10)
        .position(|bytes| bytes == [0x2c, 0, 0, 0, 0, 1, 0, 1, 0, 0])
        .unwrap();
    corrupt[descriptor + 12] = 0xff;
    assert!(
        decode(&corrupt).is_err(),
        "invalid LZW must fail the whole animation"
    );
}

#[test]
fn static_container_truncation_and_conflicting_webp_dimensions_are_explicit_errors() {
    let source = png_bytes();
    for end in [0, 8, 16, 24, source.len() - 1] {
        assert!(decode(&source[..end]).is_err(), "truncated PNG at {end}");
    }
    let mut webp = Vec::new();
    image::codecs::webp::WebPEncoder::new_lossless(&mut webp)
        .encode(&[17, 31, 43, 255], 1, 1, ExtendedColorType::Rgba8)
        .unwrap();
    invalid_result(decode(&webp[..webp.len() - 1]), "RIFF length");
    let mut conflicting = b"RIFF\0\0\0\0WEBPVP8X\x0a\0\0\0".to_vec();
    conflicting.extend_from_slice(&[0, 0, 0, 0, 1, 0, 0, 0, 0, 0]); // 2x1
    conflicting.extend_from_slice(&webp[12..]); // VP8L is 1x1
    let riff_length = (conflicting.len() - 8) as u32;
    conflicting[4..8].copy_from_slice(&riff_length.to_le_bytes());
    invalid_result(decode(&conflicting), "dimensions disagree");
    let jpeg = b"\xff\xd8\xff\xc0\0\x08\x08\0\x01\0";
    assert!(decode(jpeg).is_err(), "truncated JPEG dimensions");
}

#[test]
fn apng_and_animated_webp_refuse_instead_of_returning_first_surface() {
    let png = png_bytes();
    let mut apng = png[..33].to_vec();
    apng.extend_from_slice(&8u32.to_be_bytes());
    apng.extend_from_slice(b"acTL");
    apng.extend_from_slice(&[0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0]);
    apng.extend_from_slice(&png[33..]);
    assert!(
        matches!(decode(&apng), Err(ContentError::Unsupported { feature, .. }) if feature == "animated PNG import")
    );
    let mut webp = b"RIFF\x16\0\0\0WEBPVP8X\x0a\0\0\0".to_vec();
    webp.extend_from_slice(&[2, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert!(
        matches!(decode(&webp), Err(ContentError::Unsupported { feature, .. }) if feature == "animated WebP import")
    );
}

#[test]
fn checkpoint_preserves_original_cancellation_before_and_between_decoded_frames() {
    let source = gif(
        [1, 1],
        None,
        &[frame(&[1], 10), frame(&[2], 10), frame(&[3], 10)],
    );
    for stop in [1, 5] {
        let mut calls = 0;
        let result = decode_raw_image(&source, "cancel.gif", Limits::default(), &mut || {
            calls += 1;
            if calls == stop {
                return Err(ContentError::Cancelled {
                    asset: "host-deadline".into(),
                });
            }
            Ok(())
        });
        assert!(
            matches!(result, Err(ContentError::Cancelled { asset }) if asset == "host-deadline"),
            "checkpoint{stop} error must remain typed cancellation"
        );
        assert_eq!(calls, stop, "no further decode after cancellation");
    }
}

#[test]
fn metadata_preflight_checks_cancellation_across_large_ignored_extension() {
    let source = gif([1, 1], None, &[frame(&[1], 10)]);
    let mut extended = source[..37].to_vec(); // header+eight-entry global palette
    extended.extend_from_slice(&[0x21, 0xfe]);
    for _ in 0..300 {
        extended.push(255);
        extended.extend_from_slice(&[0; 255]);
    }
    extended.push(0);
    extended.extend_from_slice(&source[37..]);
    let mut calls = 0;
    let result = decode_raw_image(&extended, "comment.gif", Limits::default(), &mut || {
        calls += 1;
        if calls == 2 {
            Err(ContentError::Cancelled {
                asset: "metadata".into(),
            })
        } else {
            Ok(())
        }
    });
    assert!(matches!(result, Err(ContentError::Cancelled { asset }) if asset == "metadata"));
}

#[test]
fn observed_scale_metadata_fits_without_copying_any_private_asset() {
    let frames: Vec<_> = (0..20)
        .map(|index| frame(&[1], if index == 0 { 20 } else { 10 }))
        .collect();
    let source = gif([500, 279], Some(0), &frames);
    let metadata = gif_metadata(
        &source,
        "synthetic-scale.gif",
        Limits::default(),
        &mut || Ok(()),
    )
    .unwrap();
    assert_eq!(metadata.retained, 11_160_000);
    assert_eq!(
        metadata.delays.iter().copied().sum::<Duration>(),
        Duration::from_millis(2100)
    );
    assert_eq!(metadata.repeat, AnimationRepeat::Infinite);
}
