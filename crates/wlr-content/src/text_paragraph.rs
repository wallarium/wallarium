//! Width/row layout with Unicode opportunities and indivisible shaped clusters.

use std::collections::{BTreeMap, BTreeSet};

use harfrust::ClusterLevel as BufferClusterLevel;
use unicode_linebreak::linebreaks;

use super::{
    BufferFlags, ContentError, Curves, DecodedImage, Direction, FONT_BYTES, Face, GLYPHS, Glyph,
    GlyphId, Limits, Outline, OutlinedGlyph, Point, PxScaleFactor, RASTER_PIXELS, Rect,
    SELECTED_EXPANSION, Script, TEXT_BYTES, TOTAL_CURVES, UnicodeBuffer, check_output, invalid,
    is_space_glyph, point, runs, shape_buffer, unsupported, validate_pixels_per_em,
};

/// Horizontal line alignment and the block's authored horizontal anchor.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TextHorizontalAlign {
    /// Align line starts and anchor the left edge.
    Left,
    /// Center lines and anchor the horizontal center.
    #[default]
    Center,
    /// Align line ends and anchor the right edge.
    Right,
}

/// The block's authored vertical anchor; baselines always run top to bottom.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TextVerticalAlign {
    /// Anchor the logical top edge, before the first ascender.
    Top,
    /// Anchor the logical vertical center.
    #[default]
    Center,
    /// Anchor the logical bottom edge, after the last descender.
    Bottom,
}

/// Explicit layout controls, independent of serialized scene `size` metadata.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TextLayout {
    /// Maximum shaped line advance in pixels, enabled only when present.
    pub max_width: Option<f32>,
    /// Maximum visible rows; omitted rows are reported by `truncated`.
    pub max_rows: Option<usize>,
    /// Nonnegative finite effect padding, conservatively rounded outward.
    pub padding: f32,
    /// Line alignment within the widest visible line and horizontal anchor.
    pub horizontal: TextHorizontalAlign,
    /// Vertical anchor of the metric block.
    pub vertical: TextVerticalAlign,
}

/// A visible line's baseline and shaping result, in logical block coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct TextLineMetrics {
    /// Baseline origin, x right and y down, relative to the logical block top-left.
    pub baseline: [f32; 2],
    /// Shaped horizontal advance; trailing spaces at soft breaks are excluded.
    pub advance: f32,
    /// Number of shaped glyphs in this visible line.
    pub glyph_count: usize,
    /// One indivisible shaped cluster exceeds the requested width.
    pub overflow: bool,
}

/// An owned mask and placement metadata for a metric-based paragraph block.
#[derive(Debug, PartialEq)]
pub struct TextLayoutRaster {
    /// Top-down white RGB and straight coverage alpha, including effect padding.
    pub image: DecodedImage,
    /// Raster top-left relative to the logical block top-left, x right and y down.
    pub image_origin: [i32; 2],
    /// Widest visible advance and font-metric block height, without padding.
    pub logical_size: [f32; 2],
    /// Raster center relative to the authored alignment anchor, x right and y down.
    pub center_offset: [f32; 2],
    /// Visible lines; includes empty lines and their baseline spacing.
    pub lines: Vec<TextLineMetrics>,
    /// True when the requested row limit omits any trailing source content/rows.
    pub truncated: bool,
}

/// Quantizes effect geometry outward without truncating fractional padding.
///
/// # Errors
/// Rejects negative/nonfinite values and borders exceeding the existing 4096
/// pixel output-side cap even for a transparent 1x1 core.
pub fn quantize_text_padding(padding: f32) -> Result<u32, ContentError> {
    if !padding.is_finite() || padding < 0.0 || padding.ceil() > 2047.0 {
        return Err(invalid(
            "text",
            "padding must be finite, nonnegative and fit output bounds",
        ));
    }
    Ok(padding.ceil() as u32)
}

// Re-shaping a line can change contextual forms. Cap the cumulative input and
// output of all probes, separately from the unchanged selected-glyph/outline caps.
const SHAPING_WORK: usize = GLYPHS * 16;

#[derive(Default)]
struct ShapeWork {
    scalars: usize,
    glyphs: usize,
}

struct Positioned {
    id: u16,
    source: Option<char>,
    position: Point,
}

struct Shaped {
    glyphs: Vec<Positioned>,
    advance: f32,
    // Logical byte starts, independent of visual order (including Arabic RTL).
    clusters: Vec<(usize, f32)>,
}

fn shape<'a>(
    text: &str,
    script_runs: impl Iterator<Item = (&'a str, Script)>,
    face: &Face<'_>,
    factor: f32,
    work: &mut ShapeWork,
) -> Result<Shaped, ContentError> {
    work.scalars = work
        .scalars
        .checked_add(text.chars().count())
        .filter(|count| *count <= SHAPING_WORK)
        .ok_or_else(|| invalid("text", "paragraph shaping input work exceeds budget"))?;
    let mut glyphs = Vec::new();
    let mut clusters = BTreeMap::<usize, f32>::new();
    let mut pen = [0.0f32; 2];
    let mut run_start = 0;
    for (run, script) in script_runs {
        let mut buffer = UnicodeBuffer::new();
        buffer.push_str(run);
        buffer.set_flags(BufferFlags::REMOVE_DEFAULT_IGNORABLES);
        buffer.set_cluster_level(BufferClusterLevel::MonotoneGraphemes);
        buffer.set_script(Some(script.shaping()));
        buffer.set_direction(if script == Script::Arabic {
            Direction::RightToLeft
        } else {
            Direction::LeftToRight
        });
        buffer.guess_segment_properties();
        shape_buffer(face, &mut buffer)?;
        let shaped = buffer;
        work.glyphs = work
            .glyphs
            .checked_add(shaped.glyph_infos().len())
            .filter(|count| *count <= SHAPING_WORK)
            .ok_or_else(|| invalid("text", "paragraph shaping output work exceeds budget"))?;
        for (info, position) in shaped.glyph_infos().iter().zip(shaped.glyph_positions()) {
            let id =
                u16::try_from(info.glyph_id).map_err(|_| invalid("font", "glyph ID overflow"))?;
            // Glyph 0 is the font's own `.notdef` (decision `text/missing-glyph-notdef`): a character the
            // font lacks is drawn with it and its advance, as FreeType draws it
            // for upstream (`CText.cpp` `FT_Load_Char`). No other font stands in.
            let cluster = info.cluster as usize;
            let source = run.get(cluster..).and_then(|tail| tail.chars().next());
            if source.is_none() {
                return Err(invalid(
                    "font",
                    "shaped cluster is not a source scalar boundary",
                ));
            }
            let placed = point(
                pen[0] + position.x_offset as f32 * factor,
                pen[1] - position.y_offset as f32 * factor,
            );
            pen[0] += position.x_advance as f32 * factor;
            pen[1] -= position.y_advance as f32 * factor;
            if [pen[0], pen[1], placed.x, placed.y]
                .iter()
                .any(|v| !v.is_finite() || v.abs() > 65536.0)
            {
                return Err(invalid(
                    "text",
                    "text placement exceeds bounded coordinate profile",
                ));
            }
            if position.y_advance != 0 {
                return Err(unsupported(
                    "font",
                    "vertical glyph advance in horizontal paragraph",
                ));
            }
            *clusters.entry(run_start + cluster).or_default() += position.x_advance as f32 * factor;
            glyphs.push(Positioned {
                id,
                source,
                position: placed,
            });
        }
        run_start += run.len();
    }
    let mut clusters: Vec<_> = clusters.into_iter().collect();
    if let Some(first) = clusters.first_mut() {
        // Removed leading default-ignorable controls travel with the first cluster.
        first.0 = 0;
    } else if !text.is_empty() {
        clusters.push((0, 0.0));
    }
    if clusters
        .iter()
        .any(|(_, width)| *width < 0.0 || !width.is_finite())
    {
        return Err(unsupported(
            "font",
            "negative cluster advance in horizontal paragraph",
        ));
    }
    Ok(Shaped {
        glyphs,
        advance: pen[0],
        clusters,
    })
}

struct Paragraph<'a> {
    text: &'a str,
    runs: Vec<(&'a str, Script)>,
    shaped: Shaped,
    boundaries: Vec<usize>,
    widths: Vec<f32>,
    soft_content: Vec<usize>,
    legal: BTreeSet<usize>,
}

impl<'a> Paragraph<'a> {
    fn new(
        text: &'a str,
        face: &Face<'_>,
        factor: f32,
        work: &mut ShapeWork,
    ) -> Result<Self, ContentError> {
        let runs = runs(text)?;
        let shaped = shape(text, runs.iter().copied(), face, factor, work)?;
        let mut boundaries: Vec<_> = shaped.clusters.iter().map(|(start, _)| *start).collect();
        boundaries.push(text.len());
        let mut widths = Vec::with_capacity(boundaries.len());
        widths.push(0.0);
        let mut width = 0.0;
        for (_, advance) in &shaped.clusters {
            width += advance;
            widths.push(width);
        }
        let legal = linebreaks(text).map(|(end, _)| end).collect();
        let mut chars = text.char_indices().peekable();
        let mut last_nonspace = 0;
        let mut soft_content = Vec::with_capacity(boundaries.len());
        for (index, end) in boundaries.iter().enumerate() {
            while chars.peek().is_some_and(|(offset, _)| offset < end) {
                let (offset, character) = chars.next().expect("peeked paragraph scalar exists");
                if character != ' ' {
                    last_nonspace = offset + character.len_utf8();
                }
            }
            soft_content.push(if *end == text.len() {
                index
            } else {
                boundaries.binary_search(&last_nonspace).unwrap_or(index)
            });
        }
        Ok(Self {
            text,
            runs,
            shaped,
            boundaries,
            widths,
            soft_content,
            legal,
        })
    }

    fn reshape(
        &self,
        start: usize,
        end: usize,
        face: &Face<'_>,
        factor: f32,
        work: &mut ShapeWork,
    ) -> Result<Shaped, ContentError> {
        let mut run_start = 0;
        let fragments = self.runs.iter().filter_map(|(run, script)| {
            let run_end = run_start + run.len();
            let overlap_start = start.max(run_start);
            let overlap_end = end.min(run_end);
            let fragment = (overlap_start < overlap_end).then(|| {
                (
                    &run[overlap_start - run_start..overlap_end - run_start],
                    *script,
                )
            });
            run_start = run_end;
            fragment
        });
        // Neutral-only fragments inherit the validated run's script/direction;
        // re-detecting from the substring would lose Arabic RTL mirroring.
        shape(&self.text[start..end], fragments, face, factor, work)
    }
}

fn paragraphs<'a>(
    text: &'a str,
    face: &Face<'_>,
    factor: f32,
    work: &mut ShapeWork,
) -> Result<Vec<Paragraph<'a>>, ContentError> {
    let mut result = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((index, character)) = chars.next() {
        if matches!(
            character,
            '\r' | '\n' | '\u{b}' | '\u{c}' | '\u{85}' | '\u{2028}' | '\u{2029}'
        ) {
            let line = &text[start..index];
            result.push(Paragraph::new(line, face, factor, work)?);
            start = index + character.len_utf8();
            if character == '\r' && chars.peek().is_some_and(|(_, next)| *next == '\n') {
                let (index, _) = chars.next().expect("peeked CRLF suffix exists");
                start = index + 1;
            }
        }
    }
    let line = &text[start..];
    result.push(Paragraph::new(line, face, factor, work)?);
    Ok(result)
}

struct PlannedLine {
    shaped: Shaped,
    overflow: bool,
}

struct Candidate {
    end: usize,
    content_end: usize,
    estimate: f32,
}

fn candidates(paragraph: &Paragraph<'_>, start: usize, legal_only: bool) -> Vec<Candidate> {
    let start_index = paragraph
        .boundaries
        .binary_search(&start)
        .expect("line starts at a shaped cluster boundary");
    paragraph
        .boundaries
        .iter()
        .enumerate()
        .skip(start_index + 1)
        .filter(|(_, end)| !legal_only || paragraph.legal.contains(*end))
        .map(|(end_index, end)| {
            // Only complete U+0020 clusters at soft boundaries are discarded.
            // This was precomputed once, avoiding repeated scans of long spaces.
            let content_index = paragraph.soft_content[end_index].max(start_index);
            let estimate = paragraph.widths[content_index] - paragraph.widths[start_index];
            Candidate {
                end: *end,
                content_end: paragraph.boundaries[content_index],
                estimate,
            }
        })
        .collect()
}

fn fit(
    paragraph: &Paragraph<'_>,
    start: usize,
    width: f32,
    legal_only: bool,
    face: &Face<'_>,
    factor: f32,
    work: &mut ShapeWork,
) -> Result<Option<(usize, PlannedLine)>, ContentError> {
    let choices = candidates(paragraph, start, legal_only);
    if choices.is_empty() {
        return Ok(None);
    }
    let mut index = choices
        .iter()
        .rposition(|candidate| candidate.estimate <= width)
        .unwrap_or(0);
    let mut shaped;
    loop {
        let choice = &choices[index];
        shaped = paragraph.reshape(start, choice.content_end, face, factor, work)?;
        if shaped.advance <= width {
            break;
        }
        if index == 0 {
            if legal_only {
                return Ok(None);
            }
            // No whole cluster fits: preserve it, report overflow, never crop.
            return Ok(Some((
                choice.end,
                PlannedLine {
                    shaped,
                    overflow: true,
                },
            )));
        }
        index -= 1;
    }
    while let Some(next) = choices.get(index + 1) {
        let probe = paragraph.reshape(start, next.content_end, face, factor, work)?;
        if probe.advance > width {
            break;
        }
        shaped = probe;
        index += 1;
    }
    Ok(Some((
        choices[index].end,
        PlannedLine {
            shaped,
            overflow: false,
        },
    )))
}

fn plan(
    paragraphs: Vec<Paragraph<'_>>,
    layout: TextLayout,
    face: &Face<'_>,
    factor: f32,
    work: &mut ShapeWork,
) -> Result<(Vec<PlannedLine>, bool), ContentError> {
    let mut lines = Vec::new();
    let count = paragraphs.len();
    let row_limit = layout.max_rows.unwrap_or(GLYPHS);
    for (index, paragraph) in paragraphs.into_iter().enumerate() {
        if lines.len() == row_limit {
            if layout.max_rows.is_none() {
                return Err(invalid("text", "paragraph line budget exceeded"));
            }
            return Ok((lines, true));
        }
        let Some(width) = layout.max_width else {
            lines.push(PlannedLine {
                shaped: paragraph.shaped,
                overflow: false,
            });
            continue;
        };
        if paragraph.text.is_empty() {
            lines.push(PlannedLine {
                shaped: paragraph.shaped,
                overflow: false,
            });
            continue;
        }
        let mut start = 0;
        while start < paragraph.text.len() {
            if lines.len() == row_limit {
                if layout.max_rows.is_none() {
                    return Err(invalid("text", "paragraph line budget exceeded"));
                }
                return Ok((lines, true));
            }
            let result = fit(&paragraph, start, width, true, face, factor, work)?;
            let (end, line) =
                match result {
                    Some(line) => line,
                    None => fit(&paragraph, start, width, false, face, factor, work)?.ok_or_else(
                        || invalid("text", "paragraph has no advancing cluster boundary"),
                    )?,
                };
            start = end;
            lines.push(line);
        }
        if lines.len() == row_limit && index + 1 < count {
            if layout.max_rows.is_none() {
                return Err(invalid("text", "paragraph line budget exceeded"));
            }
            return Ok((lines, true));
        }
    }
    Ok((lines, false))
}

#[derive(Default)]
struct OutlineWork {
    curves: usize,
    pixels: u64,
    expanded: usize,
    glyphs: usize,
}

struct RasterFont<'a, 'font> {
    face: &'a Face<'font>,
    expansion: &'a [usize],
    factor: f32,
    limits: Limits,
}

fn outline(
    font: &RasterFont<'_, '_>,
    glyph: Positioned,
    baseline: [f32; 2],
    work: &mut OutlineWork,
) -> Result<Option<OutlinedGlyph>, ContentError> {
    let RasterFont {
        face,
        expansion,
        factor,
        limits,
    } = *font;
    work.glyphs += 1;
    if work.glyphs > GLYPHS {
        return Err(invalid("text", "shaped glyph budget exceeded"));
    }
    work.expanded = work
        .expanded
        .checked_add(
            *expansion
                .get(usize::from(glyph.id))
                .ok_or_else(|| invalid("font", "shaped glyph index exceeds font glyph count"))?,
        )
        .filter(|work| *work <= SELECTED_EXPANSION)
        .ok_or_else(|| invalid("font", "selected glyph expansion work exceeds budget"))?;
    let mut builder = Curves::default();
    let bounds = face.outline_glyph(GlyphId(glyph.id), &mut builder)?;
    work.curves += builder.curves.len();
    if builder.exceeded || work.curves > TOTAL_CURVES {
        return Err(invalid("font", "glyph outline complexity budget exceeded"));
    }
    let Some(bounds) = bounds.filter(|b| b.x_min < b.x_max && b.y_min < b.y_max) else {
        // An empty `.notdef` draws nothing but still advances (decision `text/missing-glyph-notdef`).
        if glyph.id != 0 && !is_space_glyph(face, glyph.source, GlyphId(glyph.id)) {
            return Err(unsupported(
                "font",
                "visible glyph has no valid scalable outline",
            ));
        }
        return Ok(None);
    };
    let position = point(
        glyph.position.x + baseline[0],
        glyph.position.y + baseline[1],
    );
    if [position.x, position.y]
        .iter()
        .any(|v| !v.is_finite() || v.abs() > 65536.0)
    {
        return Err(invalid(
            "text",
            "text placement exceeds bounded coordinate profile",
        ));
    }
    let outlined = OutlinedGlyph::new(
        Glyph { position },
        Outline {
            bounds: Rect {
                min: point(bounds.x_min as f32, bounds.y_max as f32),
                max: point(bounds.x_max as f32, bounds.y_min as f32),
            },
            curves: builder.curves,
        },
        PxScaleFactor {
            horizontal: factor,
            vertical: factor,
        },
    );
    let bounds = outlined.px_bounds();
    let width = (bounds.max.x - bounds.min.x) as u32;
    let height = (bounds.max.y - bounds.min.y) as u32;
    check_output(width, height, limits)?;
    work.pixels += u64::from(width) * u64::from(height);
    if work.pixels > RASTER_PIXELS {
        return Err(invalid(
            "text",
            "aggregate glyph raster work exceeds 8 Mi pixels",
        ));
    }
    Ok(Some(outlined))
}

/// Shapes and rasterizes a bounded horizontal paragraph without a GPU or font fallback.
///
/// Width limits use shaped advances. UAX #14 Unicode15 opportunities are filtered
/// through monotone-grapheme shaping clusters, then each chosen line is re-shaped.
/// Emergency breaks preserve entire clusters; one cluster wider than the limit is
/// retained on a separate line and reported as overflow. LF, CRLF, CR, VT, FF, NEL,
/// line separator and paragraph separator force new baselines. The existing
/// Latin/Cyrillic/Arabic directional profile applies independently per paragraph.
/// Row limits omit subsequent rows and report truncation; no ellipsis is invented.
/// Baseline distance is `(ascender - descender + line_gap) * pixels_per_em / upem`.
/// Full metric rectangles, overhangs and effect padding are retained without clip.
///
/// This is the port's declared layout policy; original-WE numeric equivalence,
/// serialized `size`, letter spacing and justification are not inferred here.
/// Use [`super::rasterize_text`] for the existing exact cropped single-line contract.
///
/// # Errors
/// Rejects invalid controls, fonts, unsupported scripts/direction mixtures,
/// missing glyphs, invalid metrics and all existing text/font/selected-outline/
/// raster/output limits. Aggregate line-probe shaping input and output are capped
/// separately at65536 scalars/glyphs; no per-line budget reset is permitted.
pub fn rasterize_text_layout(
    text: &str,
    font_bytes: &[u8],
    size_px: f32,
    layout: TextLayout,
    limits: Limits,
) -> Result<TextLayoutRaster, ContentError> {
    if text.len() > TEXT_BYTES || text.chars().count() > GLYPHS {
        return Err(invalid("text", "text byte/scalar budget exceeded"));
    }
    if font_bytes.is_empty() || font_bytes.len() > FONT_BYTES {
        return Err(invalid("font", "font byte budget exceeded"));
    }
    validate_pixels_per_em(size_px)?;
    if layout
        .max_width
        .is_some_and(|w| !w.is_finite() || w <= 0.0 || w > 65536.0)
        || layout
            .max_rows
            .is_some_and(|rows| rows == 0 || rows > GLYPHS)
    {
        return Err(invalid("text", "invalid paragraph width or row limit"));
    }
    let padding = quantize_text_padding(layout.padding)?;
    check_output(padding * 2 + 1, padding * 2 + 1, limits)?;
    let mut face =
        Face::from_slice(font_bytes, 0).ok_or_else(|| invalid("font", "invalid OpenType face"))?;
    let expansion = face.prepare_outlines()?;
    let factor = size_px / face.units_per_em() as f32;
    let ascent = face.ascender() as f32 * factor;
    let descent = face.descender() as f32 * factor;
    let line_height = ascent - descent + face.line_gap() as f32 * factor;
    if !factor.is_finite() || factor <= 0.0 || ascent < 0.0 || descent > 0.0 || line_height <= 0.0 {
        return Err(invalid("font", "invalid horizontal paragraph font metrics"));
    }
    let mut shaping = ShapeWork::default();
    let paragraphs = paragraphs(text, &face, factor, &mut shaping)?;
    let (planned, truncated) = plan(paragraphs, layout, &face, factor, &mut shaping)?;
    let logical_width = planned
        .iter()
        .map(|line| line.shaped.advance)
        .fold(0.0f32, f32::max);
    let logical_height = ascent - descent + (planned.len().saturating_sub(1) as f32) * line_height;
    if !logical_height.is_finite() || logical_height > 65536.0 {
        return Err(invalid(
            "text",
            "paragraph height exceeds bounded coordinate profile",
        ));
    }
    let mut ink = Rect {
        min: point(0.0, 0.0),
        max: point(
            logical_width.ceil().max(1.0),
            logical_height.ceil().max(1.0),
        ),
    };
    check_output(ink.max.x as u32, ink.max.y as u32, limits)?;
    let mut outlined = Vec::new();
    let mut lines = Vec::with_capacity(planned.len());
    let mut work = OutlineWork::default();
    let font = RasterFont {
        face: &face,
        expansion: &expansion,
        factor,
        limits,
    };
    for (index, line) in planned.into_iter().enumerate() {
        let left = match layout.horizontal {
            TextHorizontalAlign::Left => 0.0,
            TextHorizontalAlign::Center => (logical_width - line.shaped.advance) * 0.5,
            TextHorizontalAlign::Right => logical_width - line.shaped.advance,
        };
        let baseline = [left, ascent + index as f32 * line_height];
        lines.push(TextLineMetrics {
            baseline,
            advance: line.shaped.advance,
            glyph_count: line.shaped.glyphs.len(),
            overflow: line.overflow,
        });
        for glyph in line.shaped.glyphs {
            if let Some(glyph) = outline(&font, glyph, baseline, &mut work)? {
                let bounds = glyph.px_bounds();
                ink.min.x = ink.min.x.min(bounds.min.x);
                ink.min.y = ink.min.y.min(bounds.min.y);
                ink.max.x = ink.max.x.max(bounds.max.x);
                ink.max.y = ink.max.y.max(bounds.max.y);
                outlined.push(glyph);
            }
        }
    }
    let min = point(
        ink.min.x.floor() - padding as f32,
        ink.min.y.floor() - padding as f32,
    );
    let max = point(
        ink.max.x.ceil() + padding as f32,
        ink.max.y.ceil() + padding as f32,
    );
    let width = (max.x - min.x) as u32;
    let height = (max.y - min.y) as u32;
    let bytes = check_output(width, height, limits)?;
    let mut rgba = vec![255; bytes];
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel[3] = 0;
    }
    for glyph in outlined {
        let offset = glyph.px_bounds().min;
        let left = (offset.x - min.x) as u32;
        let top = (offset.y - min.y) as u32;
        glyph.draw(|x, y, coverage| {
            let index = (((y + top) as usize * width as usize) + (x + left) as usize) * 4 + 3;
            let alpha = (coverage.clamp(0.0, 1.0) * 255.0).round() as u32;
            let old = u32::from(rgba[index]);
            rgba[index] = (old + ((255 - old) * alpha + 127) / 255) as u8;
        });
    }
    let anchor_x = match layout.horizontal {
        TextHorizontalAlign::Left => 0.0,
        TextHorizontalAlign::Center => logical_width * 0.5,
        TextHorizontalAlign::Right => logical_width,
    };
    let anchor_y = match layout.vertical {
        TextVerticalAlign::Top => 0.0,
        TextVerticalAlign::Center => logical_height * 0.5,
        TextVerticalAlign::Bottom => logical_height,
    };
    Ok(TextLayoutRaster {
        image: DecodedImage {
            width,
            height,
            rgba,
        },
        image_origin: [min.x as i32, min.y as i32],
        logical_size: [logical_width, logical_height],
        center_offset: [
            min.x + width as f32 * 0.5 - anchor_x,
            min.y + height as f32 * 0.5 - anchor_y,
        ],
        lines,
        truncated,
    })
}

#[cfg(test)]
#[path = "text_paragraph_tests.rs"]
mod tests;
