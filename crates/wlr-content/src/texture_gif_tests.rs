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
fn rejects_skewed_fractional_outside_and_mismatched_frames() {
    let cases: [(&str, [f32; 6]); 4] = [
        ("skewed", [0., 0., 2., 1., 0., 2.]),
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

/// Every way a `width`×`height` frame can lie along the axes of a page with the
/// corner of its cell at `at`: four turns, each also mirrored. The numbers are in
/// the order of the file: origin, axis X (x, y), axis Y (x, y).
fn turns([width, height]: [f32; 2], at: [f32; 2]) -> Vec<[f32; 6]> {
    let mut all = Vec::new();
    for turned in [false, true] {
        for x in [width, -width] {
            for y in [height, -height] {
                let [xx, xy, yx, yy] = if turned {
                    [0., x, y, 0.]
                } else {
                    [x, 0., 0., y]
                };
                let origin = [at[0] - (xx + yx).min(0.), at[1] - (xy + yy).min(0.)];
                all.push([origin[0], origin[1], xx, xy, yx, yy]);
            }
        }
    }
    all
}

/// What the engine's vertex shader shows of an RGBA8 page `side` pixels wide:
/// `origin + u * axis_x + v * axis_y` in the middle of every pixel.
fn sampled(page: &[u8], side: u32, [width, height]: [u32; 2], frame: [f32; 6]) -> Vec<u8> {
    let [x, y, xx, xy, yx, yy] = frame;
    let mut out = Vec::new();
    for row in 0..height {
        for column in 0..width {
            let u = (column as f32 + 0.5) / width as f32;
            let v = (row as f32 + 0.5) / height as f32;
            let column = (x + u * xx + v * yx).floor() as u32;
            let row = (y + u * xy + v * yy).floor() as u32;
            let start = ((row * side + column) * 4) as usize;
            out.extend_from_slice(&page[start..start + 4]);
        }
    }
    out
}

/// `data` with its frame table replaced by `frames` of page zero.
fn with_table(data: &[u8], version: u8, canvas: [u32; 2], frames: &[[f32; 6]]) -> Vec<u8> {
    let table = data
        .windows(8)
        .rposition(|bytes| bytes == b"TEXS0002")
        .unwrap();
    let mut out = data[..table].to_vec();
    out.extend_from_slice(format!("TEXS000{version}\0").as_bytes());
    le(&mut out, &[frames.len() as u32]);
    if version == 3 {
        le(&mut out, &canvas);
    }
    for frame in frames {
        le(&mut out, &[0]);
        for value in std::iter::once(&0.1).chain(frame) {
            out.extend_from_slice(&f32::to_le_bytes(*value));
        }
    }
    out
}

#[test]
fn turned_and_mirrored_frames_show_the_pixels_their_axes_name() {
    let mut sheet = Sheet::grid(&[0.1]);
    sheet.pages = vec![[16, 8]];
    let frames = turns([4., 2.], [5., 1.]);
    let page = page([16, 8], 0);
    for version in [2, 3] {
        let data = with_table(&sheet.bytes(), version, [4, 2], &frames);
        let (image, _) = decode(&data, Limits::default()).unwrap();
        assert_eq!(image.extent(), [4, 2], "TEXS{version}");
        for (index, &frame) in frames.iter().enumerate() {
            let time = Duration::from_millis(index as u64 * 100 + 50);
            assert_eq!(
                image.frame_at(time).rgba,
                sampled(&page, 16, [4, 2], frame),
                "TEXS{version} {frame:?}"
            );
        }
    }
}

#[test]
fn a_turned_frame_in_a_compressed_sheet_shows_its_decoded_pixels() {
    let blocks: Vec<u8> = (0..1024u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();
    let mut frames = turns([6., 5.], [9., 6.]);
    frames.extend(turns([6., 5.], [3., 17.]));
    for (name, format, blocks) in [
        ("BC1", 7, &blocks[..512]),
        ("BC2", 6, &blocks[..]),
        ("BC3", 4, &blocks[..]),
    ] {
        let (data, _) = sheet_of(format, 2, blocks, None);
        let data = with_table(&data, 3, [6, 5], &frames);
        let (image, _) = decode(&data, Limits::default()).unwrap_or_else(|e| panic!("{name}: {e}"));
        let page = decode_level(
            blocks.to_vec(),
            32,
            32,
            format,
            2 | 4,
            u32::MAX,
            name,
            Limits::default(),
        )
        .unwrap();
        for (index, &frame) in frames.iter().enumerate() {
            let time = Duration::from_millis(index as u64 * 100 + 50);
            assert_eq!(
                image.frame_at(time).rgba,
                sampled(&page.rgba, 32, [6, 5], frame),
                "{name} {frame:?}"
            );
        }
    }
}

/// A one-page 32×32 sheet of any TEX format whose 6×5 frames start at every
/// offset inside a BC block, both page corners included.
fn sheet_of(
    format: u32,
    flags: u32,
    page: &[u8],
    embedded: Option<u32>,
) -> (Vec<u8>, Vec<[u32; 2]>) {
    let origins = vec![[0, 0], [9, 6], [18, 15], [3, 1], [26, 27], [7, 24]];
    let mut out = b"TEXV0005\0TEXI0001\0".to_vec();
    le(&mut out, &[format, flags | 4, 6, 5, 6, 5, 0]);
    if let Some(embedded) = embedded {
        out.extend_from_slice(b"TEXB0003\0");
        le(&mut out, &[1, embedded]);
    } else {
        out.extend_from_slice(b"TEXB0002\0");
        le(&mut out, &[1]);
    }
    le(&mut out, &[1, 32, 32, 0, 0, page.len() as u32]);
    out.extend_from_slice(page);
    out.extend_from_slice(b"TEXS0002\0");
    le(&mut out, &[origins.len() as u32]);
    for &[x, y] in &origins {
        le(&mut out, &[0]);
        for value in [0.1, x as f32, y as f32, 6., 0., 0., 5.] {
            out.extend_from_slice(&f32::to_le_bytes(value));
        }
    }
    (out, origins)
}

#[test]
fn every_format_shows_the_same_pixels_as_its_decoded_page() {
    use image::ImageEncoder;
    let noise: Vec<u8> = (0..32 * 32 * 4u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(&noise, 32, 32, image::ExtendedColorType::Rgba8)
        .unwrap();
    for (name, format, flags, page, embedded, texels) in [
        ("BC1", 7, 2, &noise[..512], None, TexelLayout::Bc1),
        ("BC2", 6, 2, &noise[..1024], None, TexelLayout::Bc2),
        ("BC3", 4, 2, &noise[..1024], None, TexelLayout::Bc3),
        ("RGBA", 0, 2, &noise[..], None, TexelLayout::Rgba8),
        ("R8", 9, 2, &noise[..1024], None, TexelLayout::Rgba8),
        ("RG88", 8, 2, &noise[..2048], None, TexelLayout::Rgba8),
        ("PNG", 0, 2, &png[..], Some(13), TexelLayout::Rgba8),
    ] {
        let (data, origins) = sheet_of(format, flags, page, embedded);
        let (image, _) = decode(&data, Limits::default()).unwrap_or_else(|e| panic!("{name}: {e}"));
        let RawImage::Animated(frames) = &image else {
            panic!("{name}: animated sheet");
        };
        assert_eq!(frames.texels(), texels, "{name}");
        let decoded = decode_level(
            page.to_vec(),
            32,
            32,
            format,
            flags | 4,
            embedded.unwrap_or(u32::MAX),
            name,
            Limits::default(),
        )
        .unwrap();
        for (index, origin) in origins.into_iter().enumerate() {
            let expected: Vec<u8> = (origin[1]..origin[1] + 5)
                .flat_map(|y| {
                    let start = ((y * 32 + origin[0]) * 4) as usize;
                    decoded.rgba[start..start + 24].iter().copied()
                })
                .collect();
            let time = Duration::from_millis(index as u64 * 100 + 50);
            assert_eq!(image.frame_at(time).rgba, expected, "{name} frame {index}");
        }
    }
}

#[test]
fn pages_expanded_ahead_keep_every_frame_and_are_skipped_when_they_do_not_fit() {
    // Five pages; the frames are listed out of page order and one is not shown.
    let mut sheet = Sheet::grid(&[0.1]);
    sheet.pages = vec![[4, 2]; 5];
    sheet.frames = [3, 0, 4, 2, 0, 1]
        .into_iter()
        .enumerate()
        .map(|(index, page)| {
            let x = (index % 2) as f32 * 2.;
            let seconds = if index == 3 { 0. } else { 0.1 };
            (page, seconds, [x, 0., 2., 0., 0., 2.])
        })
        .collect();
    let data = sheet.bytes();
    let expected: Vec<Vec<u8>> = [(3, 0), (0, 2), (4, 0), (0, 0), (1, 2)]
        .into_iter()
        .map(|(index, x)| crop_rows(&page([4, 2], index), 16, [x, 0], [2, 2], 4))
        .collect();
    let shown = |limits| -> Result<Vec<Vec<u8>>, ContentError> {
        let RawImage::Animated(frames) = decode(&data, limits)?.0 else {
            panic!("animated sheet");
        };
        Ok((0..frames.frame_count())
            .map(|index| frames.rgba(index).rgba)
            .collect())
    };
    assert_eq!(shown(Limits::default()).unwrap(), expected);
    // One page fits with the frames, two do not.
    let RawImage::Animated(frames) = decode(&data, Limits::default()).unwrap().0 else {
        panic!("animated sheet");
    };
    let limits = Limits {
        decoded_bytes: frames.retained_bytes() + 32 + 2 * 16,
        ..Limits::default()
    };
    assert_eq!(shown(limits).unwrap(), expected);
}

#[test]
fn a_broken_page_refuses_the_whole_texture() {
    let (short, _) = sheet_of(4, 2, &[0; 1008], None);
    assert!(decode(&short, Limits::default()).is_err());
    // The second page is expanded while the frames of the first are stored.
    let mut sheet = Sheet::grid(&[0.1, 0.1]);
    sheet.pages = vec![[4, 2]; 2];
    sheet.frames[1].0 = 1;
    let mut data = sheet.bytes();
    let table = data.len() - (9 + 4 + 2 * 32);
    data.splice(table - 32 - 4..table, [0; 4]);
    assert!(decode(&data, Limits::default()).is_err());
}

#[test]
fn budget_counts_compressed_frames_the_page_and_one_expanded_frame() {
    let data = Sheet::grid(&[0.1; 4]).bytes();
    let RawImage::Animated(frames) = decode(&data, Limits::default()).unwrap().0 else {
        panic!("animated sheet");
    };
    // The last frame is stored while the 64-byte page and its 16-byte crop are
    // still held; more workers must not need more.
    let exact = frames.retained_bytes() + 64 + 16;
    for (decoded_bytes, admitted) in [(exact, true), (exact - 1, false)] {
        let limits = Limits {
            decoded_bytes,
            ..Limits::default()
        };
        match decode(&data, limits) {
            Ok(_) => assert!(admitted),
            Err(error) => {
                assert!(!admitted, "{error}");
                assert!(error.to_string().contains("decoded byte limit"), "{error}");
            }
        }
    }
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
    let count_at = bomb.len() - 2 * crate::texture_sheet::RECORD_BYTES - 4;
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

#[test]
fn the_pool_never_refuses_a_sheet_that_fits_in_turn() {
    let pool = frame_pool::test_pool(4);
    // As made by `page`, compressed frames are a little larger than raw ones; a
    // pattern takes less than half, and noise does not compress at all.
    for pixels in ["page", "pattern", "noise"] {
        let mut sheet = Sheet::grid(&[0.1]);
        sheet.pages = vec![[128, 128]; 6];
        sheet.frame = [32, 32];
        sheet.frames = (0..24u32)
            .map(|i| (i / 4, 0.1, [(i % 4 * 32) as f32, 0., 32., 0., 0., 32.]))
            .collect();
        let mut data = sheet.bytes();
        let first = 18 + 28 + 9 + 4;
        let mut noise = noise();
        for page in data[first..].as_chunks_mut::<{ 24 + 128 * 128 * 4 }>().0 {
            for (i, byte) in (0u32..).zip(&mut page[24..]) {
                match pixels {
                    "page" => {}
                    "pattern" => *byte = (i.wrapping_mul(2_654_435_761) >> 13) as u8,
                    _ => *byte = noise.next().unwrap(),
                }
            }
        }
        let decode = |pool, decoded_bytes| {
            let limits = Limits {
                decoded_bytes,
                ..Limits::default()
            };
            decode_on(pool, &data, "sheet.tex", limits, &mut || Ok(()))
        };
        let page = 128 * 128 * 4;
        let mut admitted = 0;
        for limit in (page..8 * page).step_by(4096) {
            let in_turn = decode(None, limit).ok();
            admitted += usize::from(in_turn.is_some());
            assert_eq!(
                decode(Some(&pool), limit).ok(),
                in_turn,
                "{pixels}, limit {limit}"
            );
        }
        assert!(admitted > 0);
    }
}

#[test]
fn more_frames_begin_as_soon_as_the_stored_ones_turn_out_small() {
    let layout = FrameLayout::rgba([64, 64]);
    let level = 64 * 64 * 4;
    // Two frames beside the page of eight, but not eight that do not compress.
    let limit = 8 * level + 6 * level;
    let store = FrameStoreBuilder::new(layout, 8, limit, "sheet.tex").unwrap();
    let round = Round {
        store: &store,
        page_bytes: 8 * level,
        level_bytes: level,
        workers: 4,
        work: Mutex::default(),
        stored: Condvar::new(),
    };
    let frame = Frame {
        page: 0,
        origin: [0; 2],
        turn: Turn::NONE,
        seconds: 1.,
    };
    let mut frames: VecDeque<_> = (0..8).map(|slot| (slot, &frame)).collect();
    let mut begin = |expected: usize| {
        let part = round.next(&mut frames, &mut None);
        assert!(matches!(part, Some(Part::Frame(slot, _)) if slot == expected));
    };
    begin(0);
    begin(1);
    let work = round.work().frames;
    assert_eq!(work, 2);
    assert!(!store.fits(3, round.held(&round.work()) + level));
    round.in_work(0).store(&vec![0; level], [0; 2]);
    // The first one took next to nothing, so another two may be in work.
    begin(2);
    assert_eq!(round.work().frames, 2);
}

/// Bytes that LZ4 takes to a little over half their size.
fn half_noise(bytes: usize) -> Vec<u8> {
    noise()
        .zip(0..bytes)
        .map(|(byte, at)| if at % 64 < 36 { byte } else { 0 })
        .collect()
}

fn noise() -> impl Iterator<Item = u8> {
    std::iter::successors(Some(1_u32), |&state| {
        let state = state ^ state << 13;
        let state = state ^ state >> 17;
        Some(state ^ state << 5)
    })
    .map(|state| (state >> 11) as u8)
}

/// A frame is compressed while others end and new ones take their room. What was
/// in work when it began must not count against it when it ends.
#[test]
fn a_frame_that_ends_late_is_not_charged_for_those_that_ended_before() {
    let layout = FrameLayout::rgba([64, 64]);
    let level = 64 * 64 * 4;
    let pixels = half_noise(level);
    // Four frames of the worst case fit beside the page, no more.
    let bound = lz4_flex::block::get_maximum_output_size(level);
    let limit = level + level + 4 * (level + bound);
    let store = FrameStoreBuilder::new(layout, 12, limit, "sheet.tex").unwrap();
    let round = Round {
        store: &store,
        page_bytes: level,
        level_bytes: level,
        workers: 4,
        work: Mutex::default(),
        stored: Condvar::new(),
    };
    let frame = Frame {
        page: 0,
        origin: [0; 2],
        turn: Turn::NONE,
        seconds: 1.,
    };
    let mut frames: VecDeque<_> = (0..12).map(|slot| (slot, &frame)).collect();
    let mut begin = || {
        let part = round.next(&mut frames, &mut None);
        assert!(matches!(part, Some(Part::Frame(..))));
    };
    for _ in 0..4 {
        begin();
    }
    // The first frame is compressed for a long time.
    let late = store.pack(&pixels, [0; 2]).unwrap();
    for slot in 1..4 {
        round.in_work(slot).store(&pixels, [0; 2]);
    }
    let mut slot = 4;
    while store.fits(2, round.held(&round.work()) + level) {
        begin();
        round.in_work(slot).store(&pixels, [0; 2]);
        slot += 1;
    }
    assert!(slot > 4, "others took the room of those that ended");
    assert!(round.work().refused.is_none());
    let held = round.held(&round.work());
    store.put(0, late, held).unwrap();
}

#[test]
fn a_panicking_job_ends_the_round_and_reaches_the_caller() {
    let (sender, done) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let layout = FrameLayout::rgba([2, 2]);
        let store = FrameStoreBuilder::new(layout, 8, 1 << 20, "sheet.tex").unwrap();
        let round = Round {
            store: &store,
            page_bytes: 64,
            level_bytes: 16,
            // One frame at a time, so the caller waits for the panicking one.
            workers: 1,
            work: Mutex::default(),
            stored: Condvar::new(),
        };
        let frame = Frame {
            page: 0,
            origin: [0; 2],
            turn: Turn::NONE,
            seconds: 1.,
        };
        let mut frames: VecDeque<_> = (0..8).map(|slot| (slot, &frame)).collect();
        let parts = std::iter::from_fn(|| round.next(&mut frames, &mut None));
        let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            frame_pool::test_pool(2).run(parts, |_| {
                let _in_work = round.in_work(0);
                panic!("a job fails");
            });
        }));
        let _ = sender.send((ended.is_err(), round.work().frames));
    });
    let ended = done.recv_timeout(Duration::from_secs(20));
    assert_eq!(ended, Ok((true, 0)), "the caller must not wait for ever");
}

/// Plays one page of four frames, and room for the next page, in every order in
/// which jobs can begin and end. A page that fits when it is read in turn must
/// be stored in all of them, within the budget.
#[test]
fn every_order_of_beginning_and_ending_stores_a_page_that_fits_in_turn() {
    let layout = FrameLayout::rgba([16, 16]);
    let level = 16 * 16 * 4;
    let page = 4 * level;
    let kinds = [
        vec![0; level],
        half_noise(level),
        noise().take(level).collect(),
    ];
    let packed = |pixels: &Vec<u8>| {
        let store = FrameStoreBuilder::new(layout, 2, usize::MAX, "sheet.tex").unwrap();
        let frame = store.pack(pixels, [0; 2]).unwrap();
        store.put(0, frame, 0).unwrap();
        store.stored_bytes()
    };
    for pixels in &kinds {
        let in_turn = 5 * packed(pixels) + level + page + level;
        for limit in (in_turn..in_turn + 2 * page).step_by(97) {
            // Choices taken at every step, the last one changed first.
            let mut choices: Vec<(usize, usize)> = Vec::new();
            loop {
                let store = FrameStoreBuilder::new(layout, 5, limit, "sheet.tex").unwrap();
                store.set(4, pixels, [0; 2], page + level).unwrap();
                let round = Round {
                    store: &store,
                    page_bytes: page,
                    level_bytes: level,
                    workers: 4,
                    work: Mutex::default(),
                    stored: Condvar::new(),
                };
                let (mut in_work, mut begun, mut next) = (Vec::new(), 0, Some(page));
                let mut step = 0;
                loop {
                    let begins = round.begins(&round.work(), 4 - begun, next);
                    let options = in_work.len() + usize::from(begins.is_some());
                    if options == 0 {
                        break;
                    }
                    if step == choices.len() {
                        choices.push((0, options));
                    }
                    let choice = choices[step].0;
                    step += 1;
                    if choice < in_work.len() {
                        let frame: InWork<'_, '_, '_> = in_work.remove(choice);
                        frame.store(pixels, [0; 2]);
                    } else if let Some(Begin::Page) = begins {
                        round.work().ahead = next.take().unwrap();
                    } else {
                        round.work().frames += 1;
                        in_work.push(round.in_work(begun));
                        begun += 1;
                    }
                    let held = round.held(&round.work());
                    assert!(store.fits(0, held), "limit {limit}: {choices:?}");
                }
                assert_eq!(begun, 4, "limit {limit}: {choices:?}");
                assert!(round.work().refused.is_none(), "limit {limit}: {choices:?}");
                while let Some(&(choice, options)) = choices.last() {
                    if choice + 1 < options {
                        choices.last_mut().unwrap().0 += 1;
                        break;
                    }
                    choices.pop();
                }
                if choices.is_empty() {
                    break;
                }
            }
        }
    }
}
