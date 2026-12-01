use super::*;

const FONT: &[u8] = include_bytes!("../../../fixtures/fonts/dejavu-sans/DejaVuSans.ttf");

#[test]
fn transparent_geometry_preserves_every_original_pixel_and_baseline_placement() {
    for text in ["AБ", "e\u{301}", "لا", " A ", "", "   "] {
        let original = rasterize_text(text, FONT, 32.0, Limits::default()).unwrap();
        let padded = rasterize_text_padded(text, FONT, 32.0, 7, Limits::default()).unwrap();
        assert_eq!(padded.image.width, original.image.width + 14, "{text:?}");
        assert_eq!(padded.image.height, original.image.height + 14, "{text:?}");
        assert_eq!(padded.advance, original.advance, "{text:?}");
        assert_eq!(padded.glyph_count, original.glyph_count, "{text:?}");
        assert_eq!(
            padded.ink_origin,
            [original.ink_origin[0] - 7, original.ink_origin[1] - 7],
            "baseline origin {text:?}"
        );
        for (index, pixel) in padded.image.rgba.as_chunks::<4>().0.iter().enumerate() {
            let x = index % padded.image.width as usize;
            let y = index / padded.image.width as usize;
            let inside = x >= 7
                && y >= 7
                && x < original.image.width as usize + 7
                && y < original.image.height as usize + 7;
            if inside {
                let old = ((y - 7) * original.image.width as usize + x - 7) * 4;
                assert_eq!(
                    pixel,
                    &original.image.rgba[old..old + 4],
                    "{text:?} {x},{y}"
                );
                // Pixel coordinates in baseline space must be unchanged.
                assert_eq!(
                    [
                        x as i32 + padded.ink_origin[0],
                        y as i32 + padded.ink_origin[1]
                    ],
                    [
                        x as i32 - 7 + original.ink_origin[0],
                        y as i32 - 7 + original.ink_origin[1]
                    ],
                    "{text:?} {x},{y}"
                );
            } else {
                assert_eq!(pixel, &[255, 255, 255, 0], "border {text:?} {x},{y}");
            }
        }
    }
}

#[test]
fn padding_preserves_shaping_and_does_not_enable_new_layout_or_glyph_fallback() {
    for text in ["A\nБ", "Aلا"] {
        assert!(
            rasterize_text_padded(text, FONT, 32.0, 32, Limits::default()).is_err(),
            "padding must not hide unsupported input {text:?}"
        );
    }
    // A glyph the font lacks is its own `.notdef`, padded like any glyph
    // (decision `text/missing-glyph-notdef`), never another font's glyph.
    let notdef = rasterize_text_padded("漢", FONT, 32.0, 32, Limits::default()).unwrap();
    assert_eq!(
        notdef,
        rasterize_text_padded("星", FONT, 32.0, 32, Limits::default()).unwrap()
    );
    assert_eq!(
        rasterize_text_padded("é", FONT, 32.0, 7, Limits::default()).unwrap(),
        rasterize_text_padded("e\u{301}", FONT, 32.0, 7, Limits::default()).unwrap()
    );
}

#[test]
fn expanded_geometry_uses_existing_side_and_remaining_byte_budgets() {
    let limits = Limits::default();
    for padding in [2048, u32::MAX / 2, u32::MAX] {
        assert!(rasterize_text_padded("", FONT, 32.0, padding, limits).is_err());
    }
    let side_limit = Limits {
        texture_side: 16,
        ..limits
    };
    assert!(rasterize_text_padded("", FONT, 32.0, 8, side_limit).is_err());
    let byte_limit = Limits {
        decoded_bytes: 35,
        ..limits
    };
    assert!(rasterize_text_padded("", FONT, 32.0, 1, byte_limit).is_err());
    let exact_limit = Limits {
        decoded_bytes: 36,
        ..limits
    };
    let exact = rasterize_text_padded("", FONT, 32.0, 1, exact_limit).unwrap();
    assert_eq!(exact.image.rgba.len(), 36);
    let original = rasterize_text("A", FONT, 32.0, limits).unwrap();
    let fits_only_original = Limits {
        decoded_bytes: original.image.rgba.len(),
        ..limits
    };
    assert!(rasterize_text_padded("A", FONT, 32.0, 1, fits_only_original).is_err());
}
