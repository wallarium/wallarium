use super::*;
use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};

#[test]
fn png_and_css_colors_round_trip_with_full_typed_snapshot() {
    let mut png = Vec::new();
    PngEncoder::new(&mut png)
        .write_image(&[5, 15, 20, 255], 1, 1, ExtendedColorType::Rgba8)
        .unwrap();
    let snapshot = CefMediaSnapshot {
        enabled: true,
        playback: CefMediaPlayback::Playing,
        properties: CefMediaProperties {
            title: "A \"track\"".into(),
            artist: "Artist".into(),
            sub_title: "Part II".into(),
            album_title: "Album".into(),
            album_artist: "Album artist".into(),
            genres: "Jazz, Funk".into(),
            content_type: "music".into(),
        },
        thumbnail: CefMediaThumbnail::from_png(
            &png,
            [[1, 2, 3], [4, 5, 6], [7, 8, 9], [0, 0, 0], [255, 255, 255]],
        ),
        position: 12.5,
        duration: 90.0,
    };
    let bytes = snapshot.encode(u64::MAX).unwrap();
    let decoded = Snapshot::decode(&bytes, u64::MAX).unwrap();
    assert_eq!(decoded.revision, u64::MAX);
    assert_eq!(decoded.part(Kind::Status), &json!({"enabled":true}));
    assert_eq!(decoded.part(Kind::Playback), &json!({"state":1}));
    assert_eq!(
        decoded.part(Kind::Properties),
        &json!({
            "title":"A \"track\"", "artist":"Artist", "subTitle":"Part II", "albumTitle":"Album",
            "albumArtist":"Album artist", "genres":"Jazz, Funk", "contentType":"music"
        })
    );
    assert_eq!(
        decoded.part(Kind::Timeline),
        &json!({"position":12.5,"duration":90.0})
    );
    let thumbnail = decoded.part(Kind::Thumbnail);
    let url = thumbnail["thumbnail"].as_str().unwrap();
    assert_eq!(
        STANDARD
            .decode(url.strip_prefix(DATA_PREFIX).unwrap())
            .unwrap(),
        png
    );
    for (key, color) in COLORS.into_iter().zip([
        "rgb(1, 2, 3)",
        "rgb(4, 5, 6)",
        "rgb(7, 8, 9)",
        "rgb(0, 0, 0)",
        "rgb(255, 255, 255)",
    ]) {
        assert_eq!(thumbnail[key], color);
    }
    assert!(Snapshot::decode(&bytes, 1).is_err());
}

#[test]
fn maximal_project_cover_and_escaped_metadata_fit_the_wire_budget() {
    // The source produces at most a 256 by 256 RGBA PNG. Vary every channel
    // to avoid making the bound test depend on a highly compressible image.
    let mut seed = 1u32;
    let rgba: Vec<_> = (0..256 * 256 * 4)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        })
        .collect();
    let mut png = Vec::new();
    PngEncoder::new(&mut png)
        .write_image(&rgba, 256, 256, ExtendedColorType::Rgba8)
        .unwrap();
    let text = "\\\"".repeat(MAX_TEXT_BYTES / 2);
    let bytes = CefMediaSnapshot {
        thumbnail: CefMediaThumbnail::from_png(&png, [[255; 3]; 5]),
        properties: CefMediaProperties {
            title: text.clone(),
            artist: text.clone(),
            sub_title: text.clone(),
            album_title: text.clone(),
            album_artist: text.clone(),
            genres: text.clone(),
            content_type: text,
        },
        position: f64::MAX,
        duration: f64::MAX,
        ..Default::default()
    }
    .encode(u64::MAX)
    .unwrap();
    assert!(bytes.len() <= MAX_BYTES);
    let decoded = Snapshot::decode(&bytes, u64::MAX).unwrap();
    assert_eq!(
        STANDARD
            .decode(
                decoded.part(Kind::Thumbnail)["thumbnail"]
                    .as_str()
                    .unwrap()
                    .strip_prefix(DATA_PREFIX)
                    .unwrap()
            )
            .unwrap(),
        png
    );

    png.resize(MAX_PNG_BYTES + 1, 0);
    let bytes = CefMediaSnapshot {
        thumbnail: CefMediaThumbnail::from_png(&png, [[255; 3]; 5]),
        ..Default::default()
    }
    .encode(1)
    .unwrap();
    let decoded = Snapshot::decode(&bytes, 1).unwrap();
    assert_eq!(decoded.part(Kind::Thumbnail)["thumbnail"], "");
    assert_eq!(
        decoded.part(Kind::Thumbnail)["primaryColor"],
        "rgb(0, 0, 0)"
    );
    assert!(Snapshot::decode(&vec![b' '; MAX_BYTES + 1], 1).is_err());
}
