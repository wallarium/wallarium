use super::*;

const FONT: &[u8] = include_bytes!("../../../fixtures/fonts/dejavu-sans/DejaVuSans.ttf");

fn render(text: &str, layout: TextLayout) -> TextLayoutRaster {
    rasterize_text_layout(text, FONT, 32.0, layout, Limits::default()).unwrap()
}

fn face_advance(character: char) -> f32 {
    let face = Face::from_slice(FONT, 0).unwrap();
    let glyph = face.glyph_index(character).unwrap();
    face.glyph_hor_advance(glyph).unwrap() as f32 * 32.0 / face.units_per_em() as f32
}

#[test]
fn actual_width_wrap_uses_font_metrics_and_preserves_first_line_mask() {
    let width = face_advance('A').max(face_advance('B')) + 0.1;
    let config = TextLayout {
        max_width: Some(width),
        horizontal: TextHorizontalAlign::Left,
        ..TextLayout::default()
    };
    let output = render("A B", config);
    assert_eq!(output.lines.len(), 2);
    assert_eq!(output.lines[0].advance, face_advance('A'));
    assert_eq!(output.lines[1].advance, face_advance('B'));
    assert!(output.lines.iter().all(|line| !line.overflow));
    let face = Face::from_slice(FONT, 0).unwrap();
    let factor = 32.0 / face.units_per_em() as f32;
    let ascent = face.ascender() as f32 * factor;
    let spacing = (i32::from(face.ascender()) - i32::from(face.descender())
        + i32::from(face.line_gap())) as f32
        * factor;
    assert_eq!(output.lines[0].baseline, [0.0, ascent]);
    assert_eq!(output.lines[1].baseline, [0.0, ascent + spacing]);
    let single = render("A", config);
    assert_eq!(output.image_origin, single.image_origin);
    for y in 0..single.image.height {
        for x in 0..single.image.width.min(output.image.width) {
            let first = ((y * output.image.width + x) * 4) as usize;
            let second = ((y * single.image.width + x) * 4) as usize;
            assert_eq!(
                &output.image.rgba[first..first + 4],
                &single.image.rgba[second..second + 4],
                "unchanged first line at {x},{y}"
            );
        }
    }
}

#[test]
fn unicode_legal_breaks_and_emergency_breaks_respect_shaped_clusters() {
    let hyphen = render(
        "A-Б",
        TextLayout {
            max_width: Some(face_advance('A') + face_advance('-') + 0.1),
            ..TextLayout::default()
        },
    );
    assert_eq!(
        hyphen.lines.len(),
        2,
        "UAX14 permits breaking after a hyphen"
    );
    assert_eq!(hyphen.lines[0].glyph_count, 2);
    let mut face = Face::from_slice(FONT, 0).unwrap();
    face.prepare_outlines().unwrap();
    let paragraph = Paragraph::new(
        "A\u{a0}Б",
        &face,
        32.0 / face.units_per_em() as f32,
        &mut ShapeWork::default(),
    )
    .unwrap();
    assert_eq!(
        paragraph.legal.into_iter().collect::<Vec<_>>(),
        [5],
        "NBSP is not an ordinary word boundary"
    );
    for (text, glyph_count) in [("AB", 1), ("e\u{301}e\u{301}", 1), ("لالا", 1)] {
        let output = render(
            text,
            TextLayout {
                max_width: Some(0.1),
                ..TextLayout::default()
            },
        );
        assert_eq!(
            output.lines.len(),
            2,
            "two indivisible shaped clusters: {text:?}"
        );
        assert!(
            output
                .lines
                .iter()
                .all(|line| line.overflow && line.glyph_count == glyph_count),
            "overflow must preserve the cluster, including its mark/ligature: {text:?}"
        );
        assert!(
            output
                .image
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[3] != 0)
        );
    }
    let whole_word = render(
        "ABCDEFG",
        TextLayout {
            max_width: Some(face_advance('W') * 1.5),
            ..TextLayout::default()
        },
    );
    assert!(
        whole_word.lines.len() > 1,
        "ordinary long words must wrap rather than reject the wallpaper"
    );
    assert_eq!(
        whole_word
            .lines
            .iter()
            .map(|line| line.glyph_count)
            .sum::<usize>(),
        7
    );
    assert!(whole_word.lines.iter().all(|line| !line.overflow));
}

#[test]
fn neutral_emergency_line_retains_arabic_run_direction_and_mirroring() {
    let mut face = Face::from_slice(FONT, 0).unwrap();
    face.prepare_outlines().unwrap();
    let reference = |direction| {
        // Explicit direction using the SAME shaper, independently of paragraph/
        // run helpers. This control is not an independent shaping oracle.
        let mut buffer = UnicodeBuffer::new();
        buffer.push_str("(");
        buffer.set_script(Some(harfrust::Script::ARABIC));
        buffer.set_direction(direction);
        shape_buffer(&face, &mut buffer).unwrap();
        let shaped = buffer;
        assert_eq!(shaped.glyph_infos().len(), 1);
        shaped.glyph_infos()[0].glyph_id
    };
    let rtl = reference(Direction::RightToLeft);
    let ltr = reference(Direction::LeftToRight);
    assert_eq!(rtl, u32::from(face.glyph_index(')').unwrap().0));
    assert_eq!(ltr, u32::from(face.glyph_index('(').unwrap().0));
    assert_ne!(
        rtl, ltr,
        "fixture must distinguish mirrored RTL from LTR punctuation"
    );
    let factor = 32.0 / face.units_per_em() as f32;
    let layout = TextLayout {
        max_width: Some(0.1),
        ..TextLayout::default()
    };
    for (text, neutral_row) in [("ب(", 1), ("(ب", 0)] {
        let mut work = ShapeWork::default();
        let paragraph = Paragraph::new(text, &face, factor, &mut work).unwrap();
        let (lines, truncated) = plan(vec![paragraph], layout, &face, factor, &mut work).unwrap();
        assert!(!truncated);
        assert_eq!(
            lines.len(),
            2,
            "emergency breaks isolate neutral cluster: {text:?}"
        );
        let line = &lines[neutral_row];
        assert!(line.overflow);
        assert_eq!(line.shaped.glyphs.len(), 1);
        assert_eq!(
            u32::from(line.shaped.glyphs[0].id),
            rtl,
            "neutral fragment must retain paragraph RTL mirroring: {text:?}"
        );
        assert_ne!(u32::from(line.shaped.glyphs[0].id), ltr);
    }
}

#[test]
fn hard_breaks_empty_rows_and_row_truncation_are_explicit() {
    let expected = render("A\nB", TextLayout::default());
    for separator in [
        "\r\n", "\r", "\u{b}", "\u{c}", "\u{85}", "\u{2028}", "\u{2029}",
    ] {
        assert_eq!(
            render(&format!("A{separator}B"), TextLayout::default()),
            expected,
            "hard separator {separator:?}"
        );
    }
    let blank = render("A\n\nB", TextLayout::default());
    assert_eq!(blank.lines.len(), 3);
    assert_eq!(blank.lines[1].glyph_count, 0);
    assert_eq!(blank.lines[1].advance, 0.0);
    let gap = blank.lines[1].baseline[1] - blank.lines[0].baseline[1];
    assert!((blank.lines[2].baseline[1] - blank.lines[0].baseline[1] - 2.0 * gap).abs() < 0.0001);
    let config = TextLayout {
        max_rows: Some(1),
        ..TextLayout::default()
    };
    let truncated = render("A\nB", config);
    let single = render("A", config);
    assert!(truncated.truncated);
    assert!(!single.truncated);
    assert_eq!(
        truncated.image, single.image,
        "row limit introduces no ellipsis glyph"
    );
    assert_eq!(truncated.lines, single.lines);
    assert!(
        render("A\n", config).truncated,
        "trailing blank row is still a row"
    );
    assert!(
        !render(
            "A\nB",
            TextLayout {
                max_rows: Some(2),
                ..config
            }
        )
        .truncated
    );
    let soft = render(
        "A B C",
        TextLayout {
            max_width: Some(face_advance('W')),
            ..config
        },
    );
    assert!(soft.truncated);
    assert_eq!(soft.lines.len(), 1);
}

#[test]
fn alignment_uses_the_same_metric_block_and_reports_raster_center() {
    let left = render(
        "A\nWW",
        TextLayout {
            horizontal: TextHorizontalAlign::Left,
            vertical: TextVerticalAlign::Top,
            ..TextLayout::default()
        },
    );
    let center = render("A\nWW", TextLayout::default());
    let right = render(
        "A\nWW",
        TextLayout {
            horizontal: TextHorizontalAlign::Right,
            vertical: TextVerticalAlign::Bottom,
            ..TextLayout::default()
        },
    );
    for index in 0..2 {
        let extra = left.logical_size[0] - left.lines[index].advance;
        assert_eq!(left.lines[index].baseline[0], 0.0);
        assert_eq!(center.lines[index].baseline[0], extra * 0.5);
        assert_eq!(right.lines[index].baseline[0], extra);
        assert_eq!(
            left.lines[index].baseline[1],
            right.lines[index].baseline[1]
        );
    }
    let top = render(
        "A",
        TextLayout {
            vertical: TextVerticalAlign::Top,
            ..TextLayout::default()
        },
    );
    let middle = render("A", TextLayout::default());
    let bottom = render(
        "A",
        TextLayout {
            vertical: TextVerticalAlign::Bottom,
            ..TextLayout::default()
        },
    );
    assert_eq!(top.image, middle.image);
    assert_eq!(middle.image, bottom.image);
    assert_eq!(
        top.center_offset[1] - middle.center_offset[1],
        top.logical_size[1] * 0.5
    );
    assert_eq!(
        top.center_offset[1] - bottom.center_offset[1],
        top.logical_size[1]
    );
}

#[test]
fn fractional_padding_rounds_outward_and_keeps_inner_pixels_unchanged() {
    assert_eq!(quantize_text_padding(-0.0).unwrap(), 0);
    for (input, expected) in [(0.0, 0), (0.01, 1), (1.0, 1), (1.01, 2), (32.0, 32)] {
        assert_eq!(quantize_text_padding(input).unwrap(), expected);
    }
    let plain = render("A\nБ", TextLayout::default());
    let padded = render(
        "A\nБ",
        TextLayout {
            padding: 1.01,
            ..TextLayout::default()
        },
    );
    assert_eq!(
        padded,
        render(
            "A\nБ",
            TextLayout {
                padding: 2.0,
                ..TextLayout::default()
            }
        )
    );
    assert_eq!(padded.image.width, plain.image.width + 4);
    assert_eq!(padded.image.height, plain.image.height + 4);
    assert_eq!(
        padded.image_origin,
        [plain.image_origin[0] - 2, plain.image_origin[1] - 2]
    );
    assert_eq!(padded.center_offset, plain.center_offset);
    assert_eq!(padded.lines, plain.lines);
    for y in 0..plain.image.height {
        for x in 0..plain.image.width {
            let source = ((y * plain.image.width + x) * 4) as usize;
            let target = (((y + 2) * padded.image.width + x + 2) * 4) as usize;
            assert_eq!(
                &plain.image.rgba[source..source + 4],
                &padded.image.rgba[target..target + 4]
            );
        }
    }
}

#[test]
fn malformed_controls_fonts_hidden_missing_glyphs_and_global_bounds_fail() {
    for width in [0.0, -1.0, f32::NAN, f32::INFINITY, 65537.0] {
        assert!(
            rasterize_text_layout(
                "A",
                FONT,
                32.0,
                TextLayout {
                    max_width: Some(width),
                    ..TextLayout::default()
                },
                Limits::default()
            )
            .is_err()
        );
    }
    for padding in [-1.0, f32::NAN, f32::INFINITY, 2047.1] {
        assert!(quantize_text_padding(padding).is_err());
    }
    for rows in [0, GLYPHS + 1] {
        assert!(
            rasterize_text_layout(
                "A",
                FONT,
                32.0,
                TextLayout {
                    max_rows: Some(rows),
                    ..TextLayout::default()
                },
                Limits::default()
            )
            .is_err()
        );
    }
    for text in ["A\tB", "Aلا"] {
        assert!(
            rasterize_text_layout(
                text,
                FONT,
                32.0,
                TextLayout {
                    max_rows: Some(1),
                    ..TextLayout::default()
                },
                Limits::default()
            )
            .is_err(),
            "row truncation does not bypass input/font validation: {text:?}"
        );
    }
    assert!(
        rasterize_text_layout("A", &[0, 1], 32.0, TextLayout::default(), Limits::default())
            .is_err()
    );
    assert!(
        rasterize_text_layout(
            &"A".repeat(GLYPHS + 1),
            FONT,
            32.0,
            TextLayout::default(),
            Limits::default()
        )
        .is_err()
    );
    assert!(
        rasterize_text_layout(
            "A\nB",
            FONT,
            32.0,
            TextLayout::default(),
            Limits {
                texture_side: 32,
                ..Limits::default()
            }
        )
        .is_err()
    );
    assert!(
        rasterize_text_layout(
            "A",
            FONT,
            32.0,
            TextLayout {
                padding: 7.0,
                ..TextLayout::default()
            },
            Limits {
                decoded_bytes: 128,
                ..Limits::default()
            }
        )
        .is_err()
    );
    assert!(
        rasterize_text_layout(
            &"\n".repeat(GLYPHS),
            FONT,
            1.0,
            TextLayout::default(),
            Limits::default()
        )
        .is_err(),
        "internal row budget must not masquerade as requested truncation"
    );
}
