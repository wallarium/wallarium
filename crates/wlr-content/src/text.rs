//! Bounded single-line Unicode shaping and deterministic outline-mask rasterization.

use harfrust::{Buffer as UnicodeBuffer, BufferFlags, Direction};

#[path = "text_font.rs"]
mod font;
#[path = "text_raster.rs"]
mod raster;
use crate::{ContentError, DecodedImage, Limits, invalid, unsupported};
use font::{Face, GlyphId, shape_buffer};
use raster::{Glyph, Outline, OutlineCurve, OutlinedGlyph, Point, PxScaleFactor, Rect, point};

#[path = "text_paragraph.rs"]
mod paragraph;
pub use paragraph::{
    TextHorizontalAlign, TextLayout, TextLayoutRaster, TextLineMetrics, TextVerticalAlign,
    quantize_text_padding, rasterize_text_layout,
};

const TEXT_BYTES: usize = 16 << 10;
/// One font file. CJK TrueType fonts (SimHei 9.3 MiB, Microsoft YaHei 15+ MiB) exceed 8 MiB.
pub(crate) const FONT_BYTES: usize = 24 << 20;
const GLYPHS: usize = 4096;
const GLYPH_CURVES: usize = 8192;
const TOTAL_CURVES: usize = 65536;
const RASTER_PIXELS: u64 = 8 << 20;

/// Raster ink bounds relative to the original baseline and its shaped advance.
#[derive(Debug, PartialEq)]
pub struct TextRaster {
    /// Top-down white RGB with straight coverage alpha; empty ink has a 1x1 core.
    pub image: DecodedImage,
    /// Image top-left relative to baseline origin, x right and y down, in pixels.
    pub ink_origin: [i32; 2],
    /// Shaped pen displacement from the original baseline, x right and y down.
    pub advance: [f32; 2],
    /// Number of shaped glyphs, including invisible whitespace glyphs.
    pub glyph_count: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Script {
    Latin,
    Cyrillic,
    Arabic,
    /// CJK ideographs; horizontal left-to-right, no contextual shaping.
    Han,
    Hiragana,
    Katakana,
    Hangul,
}

impl Script {
    fn shaping(self) -> harfrust::Script {
        match self {
            Self::Latin => harfrust::Script::LATIN,
            Self::Cyrillic => harfrust::Script::CYRILLIC,
            Self::Arabic => harfrust::Script::ARABIC,
            Self::Han => harfrust::Script::HAN,
            Self::Hiragana => harfrust::Script::HIRAGANA,
            Self::Katakana => harfrust::Script::KATAKANA,
            Self::Hangul => harfrust::Script::HANGUL,
        }
    }
}

// This explicit first profile is not paragraph bidi. Segment the supported LTR
// scripts, and reject direction mixtures rather than guessing the whole string.
fn runs(text: &str) -> Result<Vec<(&str, Script)>, ContentError> {
    let mut result = Vec::new();
    let mut start = 0;
    let mut script = None;
    let mut arabic = false;
    let mut ltr = false;
    let mut digits = false;
    for (index, character) in text.char_indices() {
        let next = match character {
            ' '..='~' if !character.is_ascii_alphabetic() => None,
            '\u{00a0}' | '\u{0300}'..='\u{036f}' | '\u{200c}' | '\u{200d}' => None,
            'A'..='Z' | 'a'..='z' | 'ª' | 'º' | '\u{00c0}'..='\u{024f}' => Some(Script::Latin),
            // Common punctuation and spaces are neutral (decision `text/common-punctuation-neutral`).
            '\u{00a1}'..='\u{00bf}'
            | '\u{2000}'..='\u{200b}'
            | '\u{2010}'..='\u{2027}'
            | '\u{202f}'..='\u{205f}' => None,
            '\u{0400}'..='\u{052f}' => Some(Script::Cyrillic),
            '\u{0600}'..='\u{06ff}' => Some(Script::Arabic),
            // CJK punctuation and fullwidth forms are script-neutral like ASCII punctuation.
            '\u{3000}'..='\u{303f}' | '\u{ff00}'..='\u{ffef}' => None,
            '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' => {
                Some(Script::Han)
            }
            '\u{3040}'..='\u{309f}' => Some(Script::Hiragana),
            '\u{30a0}'..='\u{30ff}' => Some(Script::Katakana),
            '\u{1100}'..='\u{11ff}' | '\u{3130}'..='\u{318f}' | '\u{ac00}'..='\u{d7af}' => {
                Some(Script::Hangul)
            }
            _ => {
                return Err(unsupported(
                    "text",
                    "scalar outside single-line Latin/Cyrillic/Arabic/CJK profile",
                ));
            }
        };
        digits |= character.is_numeric();
        if let Some(next) = next {
            arabic |= next == Script::Arabic;
            ltr |= next != Script::Arabic;
            if script.is_some_and(|previous| previous != next) {
                result.push((&text[start..index], script.expect("previous script exists")));
                start = index;
            }
            script = Some(next);
        }
    }
    if arabic && (ltr || digits) {
        return Err(unsupported(
            "text",
            "Arabic mixed-direction or numeric paragraph requires bidi layout",
        ));
    }
    result.push((&text[start..], script.unwrap_or(Script::Latin)));
    Ok(result)
}

fn is_space_glyph(face: &Face<'_>, source: Option<char>, id: GlyphId) -> bool {
    source.is_some_and(|character| match character {
        ' ' | '\u{200b}' => face.glyph_index(character) == Some(id),
        '\u{00a0}' | '\u{2000}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => {
            // HarfBuzz-style shaping can use the regular space glyph for these spaces.
            face.glyph_index(character) == Some(id) || face.glyph_index(' ') == Some(id)
        }
        _ => false,
    })
}

#[derive(Clone, Default)]
struct Curves {
    curves: Vec<OutlineCurve>,
    last: Point,
    first: Point,
    exceeded: bool,
    bounds: Option<Rect>,
}

impl Curves {
    fn include(&mut self, p: Point) {
        if !p.x.is_finite() || !p.y.is_finite() {
            self.exceeded = true;
            return;
        }
        self.bounds = Some(match self.bounds {
            None => Rect { min: p, max: p },
            Some(previous) => Rect {
                min: point(previous.min.x.min(p.x), previous.min.y.min(p.y)),
                max: point(previous.max.x.max(p.x), previous.max.y.max(p.y)),
            },
        });
    }

    fn push(&mut self, curve: OutlineCurve) {
        if self.curves.len() < GLYPH_CURVES {
            self.curves.push(curve);
        } else {
            self.exceeded = true;
        }
    }
}

impl skrifa::PathSink for Curves {
    fn move_to(&mut self, x: f32, y: f32) {
        self.last = point(x, y);
        self.include(self.last);
        self.first = self.last;
    }
    fn line_to(&mut self, x: f32, y: f32) {
        let next = point(x, y);
        self.include(next);
        self.push(OutlineCurve::Line(self.last, next));
        self.last = next;
    }
    fn quad_to(&mut self, x: f32, y: f32, x1: f32, y1: f32) {
        let next = point(x1, y1);
        self.include(point(x, y));
        self.include(next);
        self.push(OutlineCurve::Quad(self.last, point(x, y), next));
        self.last = next;
    }
    fn curve_to(&mut self, x: f32, y: f32, x1: f32, y1: f32, x2: f32, y2: f32) {
        let next = point(x2, y2);
        self.include(point(x, y));
        self.include(point(x1, y1));
        self.include(next);
        self.push(OutlineCurve::Cubic(
            self.last,
            point(x, y),
            point(x1, y1),
            next,
        ));
        self.last = next;
    }
    fn close(&mut self) {
        if self.last != self.first {
            self.push(OutlineCurve::Line(self.last, self.first));
        }
        self.last = self.first;
    }
}

/// Shapes font bytes into a bounded single-line white coverage mask without a GPU.
///
/// `size_px` is pixels per em. Positions and outlines use the same font-unit scale;
/// no implicit points/DPI conversion or ambient font fallback occurs. Latin and
/// Cyrillic runs are segmented; Arabic is supported without mixed-direction or
/// numeric paragraphs; Han, Kana and Hangul are left-to-right runs. Other
/// scripts, controls and newlines explicitly fail.
/// Static TrueType glyf/loca and CFF/CFF2 outlines are accepted; variable fonts fail.
/// Font face zero and default OpenType features are selected.
/// Empty and space-only strings return transparent 1x1 ink with shaped advance.
///
/// # Errors
/// Rejects invalid fonts, missing glyphs, unsupported layout, invalid sizes and
/// text/font/glyph/outline/raster/output budgets before allocating output pixels.
/// `limits.decoded_bytes` may carry the caller's remaining aggregate scene budget.
pub fn rasterize_text(
    text: &str,
    font_bytes: &[u8],
    size_px: f32,
    limits: Limits,
) -> Result<TextRaster, ContentError> {
    rasterize_text_padded(text, font_bytes, size_px, 0, limits)
}

/// Admits a font only when the rasterizer would accept its face and outlines.
///
/// # Errors
/// Returns the same budget, format and unsupported-outline errors as rasterization.
pub(crate) fn check_font(font_bytes: &[u8]) -> Result<(), ContentError> {
    if font_bytes.is_empty() || font_bytes.len() > FONT_BYTES {
        return Err(invalid("font", "font byte budget exceeded"));
    }
    let mut face =
        Face::from_slice(font_bytes, 0).ok_or_else(|| invalid("font", "invalid OpenType face"))?;
    face.prepare_outlines().map(drop)
}

fn validate_pixels_per_em(size_px: f32) -> Result<(), ContentError> {
    if !(1.0..=1024.0).contains(&size_px) {
        return Err(invalid(
            "text",
            "size must be finite in 1..1024 pixels per em",
        ));
    }
    Ok(())
}

/// Adds transparent geometry around shaped ink without changing glyph placement.
///
/// `padding` is a symmetric whole-pixel border for effects, not a wrapping width
/// or an inset into an authored text rectangle. The baseline-relative origin
/// moves outward by the border while advance and glyph count remain unchanged.
/// Zero padding produces exactly [`rasterize_text`]'s original cropped mask.
/// Empty ink retains its transparent 1x1 core, expanded by the same border.
///
/// # Errors
/// Returns all shaping/font errors from [`rasterize_text`] and rejects padding
/// whose expanded output exceeds the existing dimension or RGBA budgets.
pub fn rasterize_text_padded(
    text: &str,
    font_bytes: &[u8],
    size_px: f32,
    padding: u32,
    limits: Limits,
) -> Result<TextRaster, ContentError> {
    let border = padding
        .checked_mul(2)
        .and_then(|border| border.checked_add(1))
        .ok_or_else(|| invalid("text", "text padding overflow"))?;
    // Reject impossible geometry before parsing or outlining the font.
    check_output(border, border, limits)?;
    if text.len() > TEXT_BYTES || text.chars().count() > GLYPHS {
        return Err(invalid("text", "text byte/scalar budget exceeded"));
    }
    if font_bytes.is_empty() || font_bytes.len() > FONT_BYTES {
        return Err(invalid("font", "font byte budget exceeded"));
    }
    validate_pixels_per_em(size_px)?;
    let runs = runs(text)?;
    let mut face =
        Face::from_slice(font_bytes, 0).ok_or_else(|| invalid("font", "invalid OpenType face"))?;
    // Validate the complete expansion graph before shaping can inspect outlines.
    let expansion_costs = face.prepare_outlines()?;
    let factor = size_px / face.units_per_em() as f32;
    if !factor.is_finite() || factor <= 0.0 {
        return Err(invalid("font", "invalid units per em"));
    }
    let scale = PxScaleFactor {
        horizontal: factor,
        vertical: factor,
    };
    let mut outlined = Vec::new();
    let mut pen = [0f32; 2];
    let mut glyph_count = 0usize;
    let mut curves = 0usize;
    let mut raster_pixels = 0u64;
    let mut expanded_work = 0usize;
    let mut ink: Option<Rect> = None;
    for (run, script) in runs {
        let mut buffer = UnicodeBuffer::new();
        buffer.push_str(run);
        // Keep shaping effects of join controls, then remove their invisible
        // placeholders so missing visible outlines cannot masquerade as spaces.
        buffer.set_flags(BufferFlags::REMOVE_DEFAULT_IGNORABLES);
        buffer.set_script(Some(script.shaping()));
        buffer.set_direction(if script == Script::Arabic {
            Direction::RightToLeft
        } else {
            Direction::LeftToRight
        });
        buffer.guess_segment_properties();
        shape_buffer(&face, &mut buffer)?;
        let shaped = buffer;
        glyph_count += shaped.glyph_infos().len();
        if glyph_count > GLYPHS {
            return Err(invalid("text", "shaped glyph budget exceeded"));
        }
        for (info, position) in shaped.glyph_infos().iter().zip(shaped.glyph_positions()) {
            let id =
                u16::try_from(info.glyph_id).map_err(|_| invalid("font", "glyph ID overflow"))?;
            // Glyph 0 is the font's own `.notdef` (decision `text/missing-glyph-notdef`): a character the
            // font lacks is drawn with it and its advance, as FreeType draws it
            // for upstream (`CText.cpp` `FT_Load_Char`). No other font stands in.
            let glyph = Glyph {
                // OutlinedGlyph uses the explicit factor below, not font-height PxScale.
                position: point(
                    pen[0] + position.x_offset as f32 * factor,
                    pen[1] - position.y_offset as f32 * factor,
                ),
            };
            pen[0] += position.x_advance as f32 * factor;
            pen[1] -= position.y_advance as f32 * factor;
            if [pen[0], pen[1], glyph.position.x, glyph.position.y]
                .iter()
                .any(|value| !value.is_finite() || value.abs() > 65536.0)
            {
                return Err(invalid(
                    "text",
                    "text placement exceeds bounded coordinate profile",
                ));
            }
            expanded_work = expanded_work
                .checked_add(*expansion_costs.get(usize::from(id)).ok_or_else(|| {
                    invalid("font", "shaped glyph index exceeds font glyph count")
                })?)
                .filter(|work| *work <= SELECTED_EXPANSION)
                .ok_or_else(|| invalid("font", "selected glyph expansion work exceeds budget"))?;
            let mut builder = Curves::default();
            let bounds = face.outline_glyph(GlyphId(id), &mut builder)?;
            curves += builder.curves.len();
            if builder.exceeded || curves > TOTAL_CURVES {
                return Err(invalid("font", "glyph outline complexity budget exceeded"));
            }
            if let Some(bounds) =
                bounds.filter(|bounds| bounds.x_min < bounds.x_max && bounds.y_min < bounds.y_max)
            {
                let outline = Outline {
                    bounds: Rect {
                        min: point(bounds.x_min as f32, bounds.y_max as f32),
                        max: point(bounds.x_max as f32, bounds.y_min as f32),
                    },
                    curves: builder.curves,
                };
                let glyph = OutlinedGlyph::new(glyph, outline, scale);
                let bounds = glyph.px_bounds();
                let width = (bounds.max.x - bounds.min.x) as u32;
                let height = (bounds.max.y - bounds.min.y) as u32;
                check_output(width, height, limits)?;
                raster_pixels += u64::from(width) * u64::from(height);
                if raster_pixels > RASTER_PIXELS {
                    return Err(invalid(
                        "text",
                        "aggregate glyph raster work exceeds 8 Mi pixels",
                    ));
                }
                ink = Some(match ink {
                    None => bounds,
                    Some(previous) => Rect {
                        min: point(
                            previous.min.x.min(bounds.min.x),
                            previous.min.y.min(bounds.min.y),
                        ),
                        max: point(
                            previous.max.x.max(bounds.max.x),
                            previous.max.y.max(bounds.max.y),
                        ),
                    },
                });
                outlined.push(glyph);
            } else {
                let source = run
                    .get(info.cluster as usize..)
                    .and_then(|tail| tail.chars().next());
                // An empty `.notdef` draws nothing but still advances (decision `text/missing-glyph-notdef`).
                if id != 0 && !is_space_glyph(&face, source, GlyphId(id)) {
                    return Err(unsupported(
                        "font",
                        "visible glyph has no valid scalable outline",
                    ));
                }
            }
        }
    }
    let bounds = ink.unwrap_or(Rect {
        min: point(0.0, 0.0),
        max: point(1.0, 1.0),
    });
    let bounds = Rect {
        min: point(bounds.min.x - padding as f32, bounds.min.y - padding as f32),
        max: point(bounds.max.x + padding as f32, bounds.max.y + padding as f32),
    };
    let width = (bounds.max.x - bounds.min.x) as u32;
    let height = (bounds.max.y - bounds.min.y) as u32;
    let bytes = check_output(width, height, limits)?;
    let mut rgba = vec![255u8; bytes];
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel[3] = 0;
    }
    for glyph in outlined {
        let min = glyph.px_bounds().min;
        let offset = [(min.x - bounds.min.x) as u32, (min.y - bounds.min.y) as u32];
        glyph.draw(|x, y, coverage| {
            let index =
                (((y + offset[1]) as usize * width as usize) + (x + offset[0]) as usize) * 4 + 3;
            let alpha = (coverage.clamp(0.0, 1.0) * 255.0).round() as u32;
            let old = u32::from(rgba[index]);
            rgba[index] = (old + ((255 - old) * alpha + 127) / 255) as u8;
        });
    }
    Ok(TextRaster {
        image: DecodedImage {
            width,
            height,
            rgba,
        },
        ink_origin: [bounds.min.x as i32, bounds.min.y as i32],
        advance: pen,
        glyph_count,
    })
}

fn check_output(width: u32, height: u32, limits: Limits) -> Result<usize, ContentError> {
    let bytes = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| {
            invalid(
                "text",
                "text output exceeds dimension or remaining RGBA budget",
            )
        })?;
    if width == 0
        || height == 0
        || width > limits.texture_side.min(4096)
        || height > limits.texture_side.min(4096)
        || bytes > limits.decoded_bytes.min(64 << 20) as u64
    {
        return Err(invalid(
            "text",
            "text output exceeds dimension or remaining RGBA budget",
        ));
    }
    usize::try_from(bytes).map_err(|_| invalid("text", "text byte count overflow"))
}

// This is a graph/length preflight, not a second outline decoder. TrueType
// instructions are never executed; Fontations draws forced-unhinted font units.
const FONT_GLYPHS: usize = 32768;
const COMPONENTS: usize = 65536;
const GLYPH_EXPANSION: usize = 65536;
const SELECTED_EXPANSION: usize = 131072;
const COMPOSITE_HEIGHT: usize = 16;

enum GlyphWork {
    Simple(usize),
    Composite(Vec<usize>),
}

fn word(bytes: &[u8], offset: usize) -> Result<u16, ContentError> {
    let value = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| invalid("font", "truncated TrueType outline table"))?;
    Ok(u16::from_be_bytes([value[0], value[1]]))
}

fn long_word(bytes: &[u8], offset: usize) -> Result<u32, ContentError> {
    let value = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| invalid("font", "truncated TrueType location table"))?;
    Ok(u32::from_be_bytes([value[0], value[1], value[2], value[3]]))
}

/// Outline format admitted by [`preflight_face`].
enum Outlines {
    /// Complete expanded point cost per glyph.
    Glyf(Vec<usize>),
    /// Charstrings; work is charged per distinct evaluation by the face.
    Cff,
    Cff2,
}

fn preflight_face(face: &Face<'_>) -> Result<Outlines, ContentError> {
    let table = |tag| face.table(tag);
    if [b"fvar", b"VARC"].iter().any(|tag| table(tag).is_some()) {
        return Err(unsupported(
            "font",
            "variable fonts are outside the bounded static outline profile",
        ));
    }
    match [b"glyf", b"CFF ", b"CFF2"].map(|tag| table(tag).is_some()) {
        [_, false, false] => {}
        [false, true, false] => return Ok(Outlines::Cff),
        [false, false, true] => return Ok(Outlines::Cff2),
        _ => {
            return Err(unsupported(
                "font",
                "font declares more than one outline format",
            ));
        }
    }
    let glyf = table(b"glyf")
        .filter(|_| face.validated_glyf())
        .ok_or_else(|| unsupported("font", "font requires validated TrueType glyf outlines"))?;
    let loca = table(b"loca").ok_or_else(|| invalid("font", "missing TrueType loca table"))?;
    let head = table(b"head").ok_or_else(|| invalid("font", "missing TrueType head table"))?;
    let long = match word(head, 50)? {
        0 => false,
        1 => true,
        _ => return Err(invalid("font", "unsupported TrueType location format")),
    };
    preflight_glyf(glyf, loca, long, usize::from(face.number_of_glyphs())).map(Outlines::Glyf)
}

fn preflight_glyf(
    glyf: &[u8],
    loca: &[u8],
    long: bool,
    glyphs: usize,
) -> Result<Vec<usize>, ContentError> {
    if glyphs == 0 || glyphs > FONT_GLYPHS {
        return Err(invalid("font", "font glyph count exceeds preflight budget"));
    }
    let mut offsets = Vec::with_capacity(glyphs + 1);
    for index in 0..=glyphs {
        let offset = if long {
            long_word(loca, index * 4)? as usize
        } else {
            usize::from(word(loca, index * 2)?) * 2
        };
        if offset > glyf.len() || offsets.last().is_some_and(|previous| *previous > offset) {
            return Err(invalid(
                "font",
                "invalid or descending TrueType glyph locations",
            ));
        }
        offsets.push(offset);
    }
    let mut nodes = Vec::with_capacity(glyphs);
    let mut components = 0usize;
    for range in offsets.windows(2) {
        let bytes = &glyf[range[0]..range[1]];
        if bytes.is_empty() {
            nodes.push(GlyphWork::Simple(0));
            continue;
        }
        if bytes.len() < 10 {
            return Err(invalid("font", "truncated TrueType glyph header"));
        }
        let contours = word(bytes, 0)? as i16;
        if contours >= 0 {
            let contours = contours as usize;
            if contours > GLYPH_CURVES {
                return Err(invalid("font", "simple glyph contour budget exceeded"));
            }
            let mut points = 0usize;
            for index in 0..contours {
                let next = usize::from(word(bytes, 10 + index * 2)?) + 1;
                if next <= points || next > GLYPH_CURVES {
                    return Err(invalid("font", "simple glyph point budget/order exceeded"));
                }
                points = next;
            }
            // Reject impossible instruction lengths before the library scans flags.
            let cursor = 10 + contours * 2;
            let instructions = usize::from(word(bytes, cursor)?);
            if cursor + 2 + instructions > bytes.len() {
                return Err(invalid("font", "truncated simple glyph instructions"));
            }
            nodes.push(GlyphWork::Simple(points));
        } else if contours == -1 {
            let mut children = Vec::new();
            let mut cursor = 10usize;
            loop {
                let flags = word(bytes, cursor)?;
                // Match ttf-parser's supported composite argument interpretation.
                if flags & 0x0002 == 0 {
                    return Err(unsupported(
                        "font",
                        "composite point attachment is outside the bounded outline profile",
                    ));
                }
                let child = usize::from(word(bytes, cursor + 2)?);
                if child >= glyphs {
                    return Err(invalid("font", "composite glyph index out of range"));
                }
                components += 1;
                if components > COMPONENTS || children.len() >= 64 {
                    return Err(invalid("font", "composite record budget exceeded"));
                }
                children.push(child);
                let transforms = [0x0008, 0x0040, 0x0080]
                    .iter()
                    .filter(|flag| flags & **flag != 0)
                    .count();
                if transforms > 1 {
                    return Err(invalid("font", "conflicting composite transforms"));
                }
                cursor += 4 + if flags & 1 != 0 { 4 } else { 2 };
                cursor += if flags & 0x0008 != 0 {
                    2
                } else if flags & 0x0040 != 0 {
                    4
                } else if flags & 0x0080 != 0 {
                    8
                } else {
                    0
                };
                if cursor > bytes.len() {
                    return Err(invalid("font", "truncated composite arguments"));
                }
                if flags & 0x0020 == 0 {
                    if flags & 0x0100 != 0 {
                        let instructions = usize::from(word(bytes, cursor)?);
                        if cursor + 2 + instructions > bytes.len() {
                            return Err(invalid("font", "truncated composite instructions"));
                        }
                    }
                    break;
                }
            }
            nodes.push(GlyphWork::Composite(children));
        } else {
            return Err(invalid("font", "invalid negative TrueType contour count"));
        }
    }
    let mut state = vec![0u8; glyphs];
    let mut memo = vec![(0usize, 0usize); glyphs];
    for index in 0..glyphs {
        expansion(index, &nodes, &mut state, &mut memo, 0)?;
    }
    Ok(memo.into_iter().map(|(cost, _)| cost).collect())
}

fn expansion(
    index: usize,
    nodes: &[GlyphWork],
    state: &mut [u8],
    memo: &mut [(usize, usize)],
    depth: usize,
) -> Result<(usize, usize), ContentError> {
    if depth > COMPOSITE_HEIGHT {
        return Err(invalid("font", "composite depth exceeds 16"));
    }
    if state[index] == 1 {
        return Err(invalid("font", "composite glyph cycle"));
    }
    if state[index] == 2 {
        return Ok(memo[index]);
    }
    state[index] = 1;
    let (mut cost, mut height) = (1usize, 0usize);
    match &nodes[index] {
        GlyphWork::Simple(points) => cost += points,
        GlyphWork::Composite(children) => {
            for child in children {
                let (child_cost, child_height) = expansion(*child, nodes, state, memo, depth + 1)?;
                cost = cost
                    .checked_add(child_cost)
                    .filter(|cost| *cost <= GLYPH_EXPANSION)
                    .ok_or_else(|| invalid("font", "composite expanded work exceeds budget"))?;
                height = height.max(child_height + 1);
                // Cached subtrees still contribute their complete height.
                if height > COMPOSITE_HEIGHT {
                    return Err(invalid("font", "composite depth exceeds 16"));
                }
            }
        }
    }
    memo[index] = (cost, height);
    state[index] = 2;
    Ok((cost, height))
}

#[cfg(test)]
#[path = "text_layout_tests.rs"]
mod layout_tests;

#[cfg(test)]
#[path = "text_cff_tests.rs"]
mod cff_tests;

#[cfg(test)]
mod tests {
    use super::*;
    const FONT: &[u8] = include_bytes!("../../../fixtures/fonts/dejavu-sans/DejaVuSans.ttf");

    #[test]
    fn cjk_scripts_are_left_to_right_runs_and_punctuation_is_neutral() {
        let scripts = |text| -> Vec<_> {
            runs(text)
                .unwrap()
                .into_iter()
                .map(|(run, script)| (run, script.shaping()))
                .collect()
        };
        assert_eq!(
            scripts("星期日 12:00"),
            [("星期日 12:00", harfrust::Script::HAN)]
        );
        assert_eq!(
            scripts("Mon 月曜日、ひらがなカナ한국"),
            [
                ("Mon ", harfrust::Script::LATIN),
                ("月曜日、", harfrust::Script::HAN),
                ("ひらがな", harfrust::Script::HIRAGANA),
                ("カナ", harfrust::Script::KATAKANA),
                ("한국", harfrust::Script::HANGUL),
            ]
        );
        // A font without the glyph draws its own `.notdef` (decision `text/missing-glyph-notdef`):
        // no implicit fallback, so two missing ideographs are the same box.
        assert_eq!(
            rasterize_text("星", FONT, 32.0, Limits::default())
                .unwrap()
                .image,
            rasterize_text("漢", FONT, 32.0, Limits::default())
                .unwrap()
                .image
        );
        assert!(runs("\u{0e01}").is_err(), "Thai stays outside the profile");
    }

    #[test]
    fn common_typographic_punctuation_is_script_neutral() {
        let title = "Don’t Stop — Live «Edit» … ¡Sí! · 1–2";
        let shaped_runs = runs(title).unwrap();
        assert!(matches!(shaped_runs.as_slice(), [(run, Script::Latin)] if *run == title));
        assert!(rasterize_text(title, FONT, 32.0, Limits::default()).is_ok());
        assert!(matches!(
            runs("«Песня» — … ·").unwrap().as_slice(),
            [(_, Script::Cyrillic)]
        ));
        for scalar in [
            '\u{200e}', '\u{200f}', '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}', '\u{202e}',
            '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
        ] {
            assert!(runs(&format!("{scalar}x")).is_err(), "admitted {scalar:?}");
        }
        assert!(runs("🎵").is_err());
    }

    fn graph_font(children: &[Option<Vec<u16>>]) -> (Vec<u8>, Vec<u8>) {
        let mut glyf = Vec::new();
        let mut loca = Vec::new();
        for children in children {
            loca.extend_from_slice(&(glyf.len() as u32).to_be_bytes());
            glyf.extend_from_slice(&if children.is_some() { -1i16 } else { 0i16 }.to_be_bytes());
            glyf.extend_from_slice(&[0; 8]);
            if let Some(children) = children {
                for (index, child) in children.iter().enumerate() {
                    let flags = if index + 1 < children.len() {
                        0x0022u16
                    } else {
                        0x0002u16
                    };
                    glyf.extend_from_slice(&flags.to_be_bytes());
                    glyf.extend_from_slice(&child.to_be_bytes());
                    glyf.extend_from_slice(&[0, 0]);
                }
            } else {
                glyf.extend_from_slice(&[0, 0]); // zero instruction bytes
            }
        }
        loca.extend_from_slice(&(glyf.len() as u32).to_be_bytes());
        (glyf, loca)
    }

    #[test]
    fn tiny_composite_bomb_cycle_and_cached_depth_fail_before_outline_traversal() {
        let mut bomb = vec![None];
        for index in 1..31 {
            bomb.push(Some(vec![index - 1, index - 1]));
        }
        let (glyf, loca) = graph_font(&bomb);
        assert!(
            glyf.len() < 1024,
            "exponential expansion is encoded in a tiny input"
        );
        let error = preflight_glyf(&glyf, &loca, true, bomb.len()).unwrap_err();
        assert!(
            error.to_string().contains("expanded work"),
            "reject arithmetic cost: {error}"
        );
        let (glyf, loca) = graph_font(&[Some(vec![0])]);
        assert!(
            preflight_glyf(&glyf, &loca, true, 1)
                .unwrap_err()
                .to_string()
                .contains("cycle")
        );
        let mut chain = vec![None];
        for index in 1..=16 {
            chain.push(Some(vec![index - 1]));
        }
        let (glyf, loca) = graph_font(&chain);
        assert!(preflight_glyf(&glyf, &loca, true, chain.len()).is_ok());
        chain.push(Some(vec![16]));
        let (glyf, loca) = graph_font(&chain);
        assert!(
            preflight_glyf(&glyf, &loca, true, chain.len())
                .unwrap_err()
                .to_string()
                .contains("depth"),
            "memoized children must retain their full subtree height"
        );
    }

    #[test]
    fn composite_point_attachment_is_rejected_before_library_interpretation() {
        let (mut glyf, loca) = graph_font(&[None, Some(vec![0, 0])]);
        // Clear ARGS_ARE_XY_VALUES on the first composite record. The pinned
        // parser does not consume its argument bytes, so its next edge would
        // differ from an unconditional argument-skipping preflight.
        let composite = u32::from_be_bytes(loca[4..8].try_into().unwrap()) as usize;
        glyf[composite + 10..composite + 12].copy_from_slice(&0x0020u16.to_be_bytes());
        assert!(matches!(
            preflight_glyf(&glyf, &loca, true, 2),
            Err(ContentError::Unsupported { .. })
        ));
    }

    #[test]
    fn malformed_component_and_location_inputs_fail_in_preflight() {
        let (glyf, loca) = graph_font(&[Some(vec![1])]);
        assert!(preflight_glyf(&glyf, &loca, true, 1).is_err());
        assert!(preflight_glyf(&glyf[..glyf.len() - 1], &loca, true, 1).is_err());
        let (glyf, mut loca) = graph_font(&[None, None]);
        loca[4..8].copy_from_slice(&100u32.to_be_bytes());
        assert!(preflight_glyf(&glyf, &loca, true, 2).is_err());
        assert!(preflight_glyf(&glyf, &loca[..3], true, 2).is_err());
    }

    #[test]
    fn unicode_combining_shaping_and_dirty_inputs_are_deterministic() {
        let limits = Limits::default();
        let ab = rasterize_text("AБ", FONT, 32.0, limits).unwrap();
        assert_eq!(ab.glyph_count, 2);
        assert!(
            ab.image
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[3] > 0)
        );
        assert_eq!(ab, rasterize_text("AБ", FONT, 32.0, limits).unwrap());
        assert_ne!(
            ab.image,
            rasterize_text("AБ", FONT, 48.0, limits).unwrap().image
        );
        assert_ne!(
            ab.image,
            rasterize_text("AA", FONT, 32.0, limits).unwrap().image
        );
        assert_eq!(
            rasterize_text("é", FONT, 32.0, limits).unwrap(),
            rasterize_text("e\u{301}", FONT, 32.0, limits).unwrap()
        );
        let shaped = rasterize_text("لا", FONT, 32.0, limits).unwrap();
        assert_eq!(
            shaped.glyph_count, 1,
            "lam-alef requires shaping rather than scalar iteration"
        );
        assert!(shaped.advance[0].abs() > 0.0);
        assert!(
            ab.ink_origin[1] < 0,
            "ink above the baseline has negative y"
        );
    }

    #[test]
    fn blank_ink_and_explicit_profile_rejections() {
        let limits = Limits::default();
        for text in ["", "   "] {
            let output = rasterize_text(text, FONT, 32.0, limits).unwrap();
            assert_eq!([output.image.width, output.image.height], [1, 1]);
            assert_eq!(output.image.rgba, [255, 255, 255, 0]);
            assert_eq!(output.ink_origin, [0, 0]);
        }
        for text in ["A\nБ", "Aلا", "لا123"] {
            assert!(
                rasterize_text(text, FONT, 32.0, limits).is_err(),
                "explicit profile/missing glyph: {text}"
            );
        }
    }

    /// summer85.ttf (2866203962) shape: a font whose `.notdef` has no outline.
    #[test]
    fn empty_notdef_draws_nothing_but_keeps_its_advance() {
        let table = |tag: &[u8; 4]| {
            let tables = u16::from_be_bytes(FONT[4..6].try_into().unwrap()) as usize;
            (0..tables)
                .map(|index| 12 + index * 16)
                .find(|offset| &FONT[*offset..*offset + 4] == tag)
                .map(|record| {
                    u32::from_be_bytes(FONT[record + 8..record + 12].try_into().unwrap()) as usize
                })
                .unwrap()
        };
        let long = u16::from_be_bytes(FONT[table(b"head") + 50..][..2].try_into().unwrap()) == 1;
        let loca = table(b"loca");
        let mut bytes = FONT.to_vec();
        // Glyph 0 ends where it starts: an empty `.notdef` outline.
        if long {
            let start = bytes[loca..loca + 4].to_vec();
            bytes[loca + 4..loca + 8].copy_from_slice(&start);
        } else {
            let start = bytes[loca..loca + 2].to_vec();
            bytes[loca + 2..loca + 4].copy_from_slice(&start);
        }
        let face = Face::from_slice(&bytes, 0).unwrap();
        let missing = (0x0400..=0x052f)
            .filter_map(char::from_u32)
            .find(|character| face.glyph_index(*character).is_none())
            .unwrap();
        let limits = Limits::default();
        let alone = rasterize_text(&missing.to_string(), &bytes, 32.0, limits).unwrap();
        assert!(alone.image.rgba.chunks(4).all(|pixel| pixel[3] == 0));
        // Between two inked glyphs it still occupies its advance.
        let framed = rasterize_text(&format!("A{missing}A"), &bytes, 32.0, limits).unwrap();
        let touching = rasterize_text("AA", &bytes, 32.0, limits).unwrap();
        assert!(framed.image.width > touching.image.width);
    }

    #[test]
    fn missing_glyph_draws_the_fonts_own_notdef_without_fallback() {
        let face = Face::from_slice(FONT, 0).unwrap();
        let mut missing = (0x0400..=0x052f)
            .filter_map(char::from_u32)
            .filter(|character| face.glyph_index(*character).is_none());
        let first = missing.next().expect("fixture has uncovered codepoints");
        let second = missing
            .next()
            .expect("fixture has two uncovered codepoints");
        let limits = Limits::default();
        let a = rasterize_text(&first.to_string(), FONT, 32.0, limits).unwrap();
        let b = rasterize_text(&second.to_string(), FONT, 32.0, limits).unwrap();
        // Both are the same glyph 0, not two fallback renderings.
        assert_eq!(a.image.rgba, b.image.rgba);
        assert_eq!(a.ink_origin, b.ink_origin);
        // DejaVu's `.notdef` is a visible box: it has ink and occupies space.
        assert!(a.image.rgba.chunks(4).any(|pixel| pixel[3] > 0));
        // Inside a string it advances like the font says, not like a space.
        let framed = rasterize_text(&format!("A{first}A"), FONT, 32.0, limits).unwrap();
        let spaced = rasterize_text("A A", FONT, 32.0, limits).unwrap();
        assert_ne!(framed.image.rgba, spaced.image.rgba);
    }

    #[test]
    fn non_preflighted_outline_and_variable_formats_are_explicitly_refused() {
        let tables = u16::from_be_bytes(FONT[4..6].try_into().unwrap()) as usize;
        let record = (0..tables)
            .map(|index| 12 + index * 16)
            .find(|offset| &FONT[*offset..*offset + 4] == b"glyf")
            .unwrap();
        // Variation tables are refused before any outline format is chosen.
        for tag in [b"fvar", b"VARC"] {
            let mut bytes = FONT.to_vec();
            bytes[record..record + 4].copy_from_slice(tag);
            let face = Face::from_slice(&bytes, 0).expect("face metadata still parses");
            assert!(
                matches!(preflight_face(&face), Err(ContentError::Unsupported { .. })),
                "declared non-preflighted tables must not reach outline traversal"
            );
        }
        // A glyf font that also declares charstrings has an ambiguous outline
        // source: rename an unrelated table so glyf stays present.
        let other = (0..tables)
            .map(|index| 12 + index * 16)
            .find(|offset| &FONT[*offset..*offset + 4] == b"post")
            .unwrap();
        for tag in [b"CFF ", b"CFF2"] {
            let mut bytes = FONT.to_vec();
            bytes[other..other + 4].copy_from_slice(tag);
            let face = Face::from_slice(&bytes, 0).expect("face metadata still parses");
            assert!(
                matches!(preflight_face(&face), Err(ContentError::Unsupported { .. })),
                "glyf plus charstrings must not pick a source silently"
            );
        }
    }

    #[test]
    fn valid_face_without_visible_outlines_is_not_transparent_success() {
        for remove_table in [false, true] {
            let mut bytes = FONT.to_vec();
            let tables = u16::from_be_bytes(bytes[4..6].try_into().unwrap()) as usize;
            let record = (0..tables)
                .map(|index| 12 + index * 16)
                .find(|offset| &bytes[*offset..*offset + 4] == b"glyf")
                .unwrap();
            if remove_table {
                bytes[record..record + 4].copy_from_slice(b"none");
            } else {
                let start =
                    u32::from_be_bytes(bytes[record + 8..record + 12].try_into().unwrap()) as usize;
                let length = u32::from_be_bytes(bytes[record + 12..record + 16].try_into().unwrap())
                    as usize;
                bytes[start..start + length].fill(0);
            }
            assert!(
                Face::from_slice(&bytes, 0).is_some(),
                "metadata face remains parseable"
            );
            assert!(
                rasterize_text("A", &bytes, 32.0, Limits::default()).is_err(),
                "visible text needs real outlines"
            );
        }
        assert!(
            rasterize_text("\u{200c}\u{200d}", FONT, 32.0, Limits::default()).is_ok(),
            "default-ignorable join controls may legitimately have no ink"
        );
    }

    #[test]
    fn malformed_font_size_and_allocation_budgets_fail() {
        let limits = Limits::default();
        for bytes in [&[][..], &[1, 2, 3][..]] {
            assert!(rasterize_text("A", bytes, 32.0, limits).is_err());
        }
        for size in [0.0, -1.0, f32::NAN, f32::INFINITY, 1025.0] {
            assert!(rasterize_text("A", FONT, size, limits).is_err());
        }
        assert!(rasterize_text(&"A".repeat(TEXT_BYTES + 1), FONT, 32.0, limits).is_err());
        assert!(rasterize_text("A", &vec![0; FONT_BYTES + 1], 32.0, limits).is_err());
        assert!(
            rasterize_text(
                "A",
                FONT,
                32.0,
                Limits {
                    texture_side: 1,
                    ..limits
                }
            )
            .is_err()
        );
        assert!(
            rasterize_text(
                "A",
                FONT,
                32.0,
                Limits {
                    decoded_bytes: 3,
                    ..limits
                }
            )
            .is_err()
        );
        assert!(rasterize_text(&"W".repeat(200), FONT, 512.0, limits).is_err());
    }

    #[test]
    fn single_line_and_paragraph_accept_1024_pixels_per_em() {
        let limits = Limits::default();
        rasterize_text("A", FONT, 1024.0, limits).expect("single line at 1024 px per em");
        rasterize_text_layout("A", FONT, 1024.0, TextLayout::default(), limits)
            .expect("paragraph at 1024 px per em");
    }
}
