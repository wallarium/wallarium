use super::*;

const MS: Duration = Duration::from_millis(1);

fn builder(layout: FrameLayout, frames: usize, limit: usize) -> FrameStoreBuilder<'static> {
    FrameStoreBuilder::new(layout, frames, limit, "frames.tex").unwrap()
}

fn animation(frames: FrameStoreBuilder<'_>) -> FrameStore {
    let durations = vec![10 * MS; frames.levels.len()];
    match frames
        .finish(&durations, AnimationRepeat::Infinite)
        .unwrap()
    {
        RawImage::Animated(store) => store,
        RawImage::Static(_) => panic!("several frames are an animation"),
    }
}

/// Bytes LZ4 cannot shorten.
fn noise(length: usize) -> Vec<u8> {
    let mut state = 0x9e37_79b9_u32;
    std::iter::repeat_with(|| {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        (state >> 24) as u8
    })
    .take(length)
    .collect()
}

#[test]
fn frames_larger_than_a_chunk_return_exactly_in_any_order() {
    // 2.25 MiB: two whole chunks and a partial one.
    let layout = FrameLayout::rgba([1024, 576]);
    let bytes = 1024 * 576 * 4;
    let levels = [noise(bytes), vec![7; bytes], noise(bytes)];
    let mut frames = builder(layout, 3, usize::MAX);
    for index in [2, 0, 1] {
        frames.set(index, &levels[index], [0; 2], 0).unwrap();
    }
    let store = animation(frames);
    assert!(
        store
            .frames
            .iter()
            .all(|frame| frame.level.chunks.len() == 3)
    );
    let mut buffer = Vec::new();
    for index in [1, 2, 0, 0] {
        store.expand(index, &mut buffer);
        assert!(buffer == levels[index], "frame {index}");
        assert!(store.rgba(index).rgba == levels[index], "frame {index}");
    }
}

#[test]
fn retained_bytes_are_compressed_frames_and_one_expanded() {
    let layout = FrameLayout::rgba([256, 256]);
    let level = vec![3; 256 * 256 * 4];
    let mut frames = builder(layout, 100, usize::MAX);
    for index in 0..100 {
        frames.set(index, &level, [0; 2], 0).unwrap();
    }
    let store = animation(frames);
    let stored: usize = store
        .frames
        .iter()
        .flat_map(|frame| &frame.level.chunks)
        .map(|chunk| chunk.len())
        .sum();
    assert_eq!(store.retained_bytes(), stored + level.len());
    assert!(store.retained_bytes() < 2 * level.len());
}

#[test]
fn budget_counts_the_store_and_what_the_caller_holds() {
    let layout = FrameLayout::rgba([16, 16]);
    let level = noise(1024);
    let filled = |limit| {
        let mut frames = builder(layout, 2, limit);
        for index in 0..2 {
            frames.set(index, &level, [0; 2], 100)?;
        }
        Ok::<_, ContentError>(frames)
    };
    let exact = animation(filled(usize::MAX).unwrap()).retained_bytes() + 100;
    assert!(filled(exact).is_ok());
    let error = filled(exact - 1).err().unwrap();
    assert!(error.to_string().contains("decoded byte limit"), "{error}");
}

#[test]
fn a_single_frame_is_a_still_picture_whatever_its_duration() {
    let layout = FrameLayout {
        extent: [5, 4],
        storage: [8, 4],
        texels: TexelLayout::Bc1,
    };
    let level = noise(16);
    let expected = {
        let rgba = TexelLayout::Bc1.rgba_level([8, 4], &level).unwrap();
        crop_rows(&rgba, 32, [2, 0], [5, 4], 4)
    };
    for duration in [Duration::ZERO, MS] {
        // The canvas is RGBA8, larger than the blocks.
        let mut frames = builder(layout, 1, 5 * 4 * 4);
        frames.set(0, &level, [2, 0], 0).unwrap();
        let image = frames.finish(&[duration], AnimationRepeat::Infinite);
        let Ok(RawImage::Static(image)) = image else {
            panic!("{image:?}");
        };
        assert_eq!([image.width, image.height], [5, 4]);
        assert_eq!(image.rgba, expected);
    }
    let mut frames = builder(layout, 1, 5 * 4 * 4 - 1);
    assert!(frames.set(0, &level, [2, 0], 0).is_err());
}

#[test]
fn malformed_frames_and_timing_are_refused() {
    let layout = FrameLayout {
        extent: [5, 4],
        storage: [8, 4],
        texels: TexelLayout::Bc1,
    };
    let mut frames = builder(layout, 2, usize::MAX);
    assert!(frames.set(0, &[0; 15], [0; 2], 0).is_err(), "short level");
    assert!(frames.set(0, &[0; 16], [4, 0], 0).is_err(), "outside");
    frames.set(0, &[0; 16], [0; 2], 0).unwrap();
    let result = frames.finish(&[MS; 2], AnimationRepeat::Infinite);
    assert!(result.is_err(), "a frame was never decoded");
    for durations in [[Duration::ZERO, MS], [MAX_CYCLE, MS]] {
        let mut frames = builder(layout, 2, usize::MAX);
        for index in 0..2 {
            frames.set(index, &[0; 16], [0; 2], 0).unwrap();
        }
        let result = frames.finish(&durations, AnimationRepeat::Infinite);
        assert!(result.is_err(), "{durations:?}");
    }
    for count in [0, MAX_FRAMES + 1] {
        assert!(FrameStoreBuilder::new(layout, count, usize::MAX, "frames.tex").is_err());
    }
}

#[test]
fn the_following_frame_ends_with_a_finite_animation() {
    let store = |repeat| {
        let mut frames = builder(FrameLayout::rgba([1, 1]), 3, 1024);
        for index in 0..3 {
            frames.set(index, &[index as u8; 4], [0; 2], 0).unwrap();
        }
        match frames.finish(&[10 * MS, 30 * MS, 5 * MS], repeat).unwrap() {
            RawImage::Animated(store) => store,
            RawImage::Static(_) => panic!("three frames are an animation"),
        }
    };
    let endless = store(AnimationRepeat::Infinite);
    let twice = store(AnimationRepeat::Finite(NonZeroU32::new(2).unwrap()));
    for (millis, endless_next, twice_next) in [
        (0, Some(1), Some(1)),
        (9, Some(1), Some(1)),
        (10, Some(2), Some(2)),
        (44, Some(0), Some(0)),
        (46, Some(1), Some(1)),
        (86, Some(0), None),
        (900, Some(1), None),
    ] {
        let time = millis * MS;
        assert_eq!(endless.following(time), endless_next, "{millis} ms");
        assert_eq!(twice.following(time), twice_next, "{millis} ms");
    }
}
