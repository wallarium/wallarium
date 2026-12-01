use super::*;

fn le(out: &mut Vec<u8>, values: &[u32]) {
    for value in values {
        out.extend_from_slice(&value.to_le_bytes());
    }
}

/// Raw RGBA pages; each pixel stores `[page, x, y, 255]` so crops are checkable.
fn page(extent: [u32; 2], index: u8) -> Vec<u8> {
    let mut rgba = Vec::new();
    for y in 0..extent[1] {
        for x in 0..extent[0] {
            rgba.extend_from_slice(&[index, x as u8, y as u8, 255]);
        }
    }
    rgba
}

struct Sheet {
    container: &'static [u8; 9],
    flags: u32,
    frame: [u32; 2],
    pages: Vec<[u32; 2]>,
    /// `(page, seconds, x, y, width, cross_x, cross_y, height)`.
    frames: Vec<(u32, f32, [f32; 6])>,
}

impl Sheet {
    fn grid(times: &[f32]) -> Self {
        let frames = times
            .iter()
            .enumerate()
            .map(|(index, &time)| {
                let (x, y) = ((index % 2) as f32 * 2., (index / 2) as f32 * 2.);
                (0, time, [x, y, 2., 0., 0., 2.])
            })
            .collect();
        Self {
            container: b"TEXB0002\0",
            flags: 2 | 4,
            frame: [2, 2],
            pages: vec![[4, 4]],
            frames,
        }
    }

    fn bytes(&self) -> Vec<u8> {
        let mut out = b"TEXV0005\0TEXI0001\0".to_vec();
        le(&mut out, &[0, self.flags, self.frame[0], self.frame[1]]);
        le(&mut out, &[self.frame[0], self.frame[1], 0]);
        out.extend_from_slice(self.container);
        le(&mut out, &[self.pages.len() as u32]);
        if self.container == b"TEXB0004\0" {
            le(&mut out, &[u32::MAX, 0]);
        }
        for (index, extent) in self.pages.iter().enumerate() {
            let pixels = page(*extent, index as u8);
            le(
                &mut out,
                &[1, extent[0], extent[1], 0, 0, pixels.len() as u32],
            );
            out.extend_from_slice(&pixels);
        }
        out.extend_from_slice(b"TEXS0002\0");
        le(&mut out, &[self.frames.len() as u32]);
        for (page, time, geometry) in &self.frames {
            le(&mut out, &[*page]);
            out.extend_from_slice(&time.to_le_bytes());
            for value in geometry {
                out.extend_from_slice(&value.to_le_bytes());
            }
        }
        out
    }
}

fn decode(data: &[u8], limits: Limits) -> Result<(RawImage, TextureSampling), ContentError> {
    decode_animated_texture(data, "sheet.tex", limits, &mut || Ok(()))
}

#[test]
fn frame_seconds_list_exactly_the_frames_decoding_retains() {
    // Decision `scene/get-texture-animation`: script frame indices address the renderer's frames, so a
    // zero-duration frame (never shown) is dropped from both.
    let sheet = Sheet::grid(&[0.25, 0.0, 0.5, 0.125]);
    let seconds = spritesheet_frame_seconds(&sheet.bytes(), "sheet.tex", Limits::default())
        .unwrap()
        .unwrap();
    assert_eq!(seconds, [0.25, 0.5, 0.125]);
    let (RawImage::Animated(animation), _) = decode(&sheet.bytes(), Limits::default()).unwrap()
    else {
        panic!("animated sheet");
    };
    assert_eq!(animation.frame_count(), seconds.len());
    let mut plain = Sheet::grid(&[0.25]);
    plain.flags = 2;
    let bytes = plain.bytes();
    // Without the spritesheet flag the TEXS suffix is not read at all.
    let header_only = &bytes[..bytes.len() - (9 + 4 + 32)];
    assert_eq!(
        spritesheet_frame_seconds(header_only, "plain.tex", Limits::default()).unwrap(),
        None
    );
}

#[test]
fn crops_each_frame_into_its_own_canvas_with_authored_nonuniform_timing() {
    let data = Sheet::grid(&[0.04, 0.05, 0.04, 0.04]).bytes();
    let (image, sampling) = decode(&data, Limits::default()).unwrap();
    assert_eq!(sampling.address, crate::TextureAddress::ClampToEdge);
    assert_eq!(image.extent(), [2, 2]);
    assert_eq!(image.frame_count(), 4);
    assert_eq!(image.decoded_bytes(), 4 * 16);
    // Frame 1 is the top-right 2x2 cell of page zero.
    let first = image.frame_at(Duration::from_millis(41));
    assert_eq!(&first.rgba[..8], &[0, 2, 0, 255, 0, 3, 0, 255]);
    assert_eq!(&first.rgba[8..], &[0, 2, 1, 255, 0, 3, 1, 255]);
    // 0.04 + 0.05 = 0.09 s ends frame one; the cycle is 0.17 s.
    assert_eq!(image.frame_index(Duration::from_millis(89)), 1);
    assert_eq!(image.frame_index(Duration::from_millis(91)), 2);
    assert_eq!(image.frame_index(Duration::from_millis(171)), 0);
    let RawImage::Animated(animation) = &image else {
        panic!("expected animation")
    };
    assert_eq!(animation.repeat(), crate::AnimationRepeat::Infinite);
    let cycle = animation.cycle_duration().as_secs_f64();
    assert!((cycle - 0.17).abs() < 1e-6, "{cycle}");
}

#[test]
fn texb0004_and_multiple_pages_select_frames_by_page_index() {
    let mut sheet = Sheet::grid(&[0.1, 0.1]);
    sheet.container = b"TEXB0004\0";
    sheet.pages = vec![[2, 2], [4, 2]];
    sheet.frames = vec![
        (1, 0.1, [2., 0., 2., 0., 0., 2.]),
        (0, 0.1, [0., 0., 2., 0., 0., 2.]),
    ];
    let (image, _) = decode(&sheet.bytes(), Limits::default()).unwrap();
    assert_eq!(&image.frame_at(Duration::ZERO).rgba[..4], &[1, 2, 0, 255]);
    assert_eq!(
        &image.frame_at(Duration::from_millis(150)).rgba[..4],
        &[0, 0, 0, 255]
    );
}

#[test]
fn zero_durations_follow_upstream_subtraction_walk() {
    // Upstream never shows a zero-duration frame inside a positive cycle.
    let (image, _) = decode(&Sheet::grid(&[0.1, 0., 0.1]).bytes(), Limits::default()).unwrap();
    assert_eq!(image.frame_count(), 2);
    assert_eq!(
        image.frame_at(Duration::from_millis(150)).rgba[..4],
        [0, 0, 2, 255]
    );
    // All-zero cycles show frame zero forever (fmod by zero is NaN upstream).
    let (image, _) = decode(&Sheet::grid(&[0.; 4]).bytes(), Limits::default()).unwrap();
    assert!(matches!(image, RawImage::Static(_)));
    assert_eq!(
        image.frame_at(Duration::from_secs(5)).rgba[..4],
        [0, 0, 0, 255]
    );
}

#[test]
fn rejects_rotated_fractional_outside_and_mismatched_frames() {
    let cases: [(&str, [f32; 6]); 4] = [
        ("rotated", [0., 0., 2., 1., 0., 2.]),
        ("fractional", [0.5, 0., 2., 0., 0., 2.]),
        ("outside", [3., 0., 2., 0., 0., 2.]),
        ("size", [0., 0., 1., 0., 0., 2.]),
    ];
    for (name, geometry) in cases {
        let mut sheet = Sheet::grid(&[0.1]);
        sheet.frames.push((0, 0.1, geometry));
        assert!(decode(&sheet.bytes(), Limits::default()).is_err(), "{name}");
    }
    let mut sheet = Sheet::grid(&[0.1]);
    sheet.frames[0].0 = 1;
    assert!(
        decode(&sheet.bytes(), Limits::default())
            .unwrap_err()
            .to_string()
            .contains("page index")
    );
    let mut sheet = Sheet::grid(&[0.1]);
    sheet.frames[0].1 = f32::NAN;
    assert!(decode(&sheet.bytes(), Limits::default()).is_err());
}

#[test]
fn admits_frames_plus_largest_page_before_decoding() {
    let data = Sheet::grid(&[0.1; 4]).bytes();
    // Four 16-byte frames plus one 64-byte page.
    let exact = Limits {
        decoded_bytes: 128,
        ..Limits::default()
    };
    assert!(decode(&data, exact).is_ok());
    let tight = Limits {
        decoded_bytes: 127,
        ..Limits::default()
    };
    let error = decode(&data, tight).unwrap_err().to_string();
    assert!(error.contains("decoded byte limit"), "{error}");
}

#[test]
fn rejects_truncation_trailing_bytes_and_frame_count_bombs() {
    let data = Sheet::grid(&[0.1, 0.1]).bytes();
    for len in 0..data.len() {
        assert!(
            decode(&data[..len], Limits::default()).is_err(),
            "truncated {len}"
        );
    }
    let mut trailing = data.clone();
    trailing.push(0);
    assert!(decode(&trailing, Limits::default()).is_err());
    let mut bomb = data;
    let count_at = bomb.len() - 2 * FRAME_RECORD - 4;
    bomb[count_at..count_at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        decode(&bomb, Limits::default()),
        Err(ContentError::Unsupported { .. })
    ));
}

#[test]
fn static_slots_bind_the_first_page_and_still_refuse_without_opt_in() {
    let data = Sheet::grid(&[0.1, 0.1]).bytes();
    let page =
        super::super::decode_material_page(&data, "sheet.tex", Limits::default(), None).unwrap();
    assert_eq!(page.info.storage, [4, 4]);
    assert_eq!(page.info.logical, [4, 4]);
    assert_eq!(page.mips[0].bytes.len(), 64);
    assert!(matches!(
        super::super::decode_texture(&data, "sheet.tex", Limits::default()),
        Err(ContentError::Unsupported { .. })
    ));
    assert!(super::super::is_animated(&data));
    assert!(!super::super::is_animated(&data[..20]));
}

#[test]
fn video_textures_are_explicit_refusals() {
    let mut video = Sheet::grid(&[0.1]);
    video.flags = 2 | 32;
    let error = decode(&video.bytes(), Limits::default()).unwrap_err();
    assert!(matches!(error, ContentError::Unsupported { .. }));
    assert!(error.to_string().contains("video texture"));
}
