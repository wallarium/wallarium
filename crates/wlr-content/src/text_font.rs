//! Private static font-unit bridge for TrueType glyf and CFF/CFF2 outlines.
//! No host fonts, TrueType instructions or PostScript hints are executed.
use super::{ContentError, Curves, FONT_BYTES, Outlines, invalid, preflight_face};
use harfrust::{
    Advances, Buffer, FontFuncs, GlyphExtents, NominalGlyphs, ShapeOptions, ShaperFont,
};
use skrifa::{
    DrawMemory, Font, GlyphSource, GlyphSourceOrder, OutlineSource, ScalerFont, ScalerSource,
    raw::{FontRef, TableProvider},
};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const OUTLINE_SCRATCH: usize = 8 << 20;
/// Distinct CFF/CFF2 charstring evaluations per face (one rasterization or
/// admission check), shared by shaping extents and outlines. read-fonts caps
/// each evaluation at 1,000,000 charstring operations and subroutine nesting
/// 10 (`ps::charstring`, pinned by `Cargo.lock`); results are cached per glyph.
const CHARSTRING_EVALUATIONS: usize = 512;
/// Cumulative evaluation time per face. An honest glyph takes microseconds;
/// only an adversarial font near the per-evaluation operation cap reaches it.
const CHARSTRING_TIME: Duration = Duration::from_millis(500);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct GlyphId(pub u16);
pub(super) struct Bounds {
    pub x_min: i16,
    pub y_min: i16,
    pub x_max: i16,
    pub y_max: i16,
}
pub(super) struct Face<'font> {
    raw: FontRef<'font>,
    model: Font,
    scaler: Option<ScalerFont>,
    metrics: [i16; 3],
    glyphs: u16,
    upem: u16,
    /// Charstring outline format admitted by `prepare_outlines`; `None` for glyf.
    charstrings: Option<OutlineSource>,
    evaluations: Cell<usize>,
    evaluation_time: Cell<Duration>,
    /// Set when a shaping extents query ran out of the evaluation budget.
    exhausted: Cell<bool>,
    outlines: RefCell<BTreeMap<u16, Curves>>,
    extents: RefCell<BTreeMap<u32, Option<GlyphExtents>>>,
}
impl<'font> Face<'font> {
    pub fn from_slice(bytes: &'font [u8], index: u32) -> Option<Self> {
        if bytes.is_empty() || bytes.len() > FONT_BYTES {
            return None;
        }
        let raw = FontRef::from_index(bytes, index).ok()?;
        let glyphs = raw.maxp().ok()?.num_glyphs();
        let upem = raw.head().ok()?.units_per_em();
        // Retain the former static-TrueType head-table acceptance range.
        if !(16..=16384).contains(&upem) {
            return None;
        }
        let hhea = raw.hhea().ok()?;
        let mut metrics: [i16; 3] = [
            hhea.ascender().to_i16(),
            hhea.descender().to_i16(),
            hhea.line_gap().to_i16(),
        ];
        // Preserve the existing OS/2 USE_TYPO_METRICS(version>=4) and hhea-zero
        // fallback policy instead of adopting a new default line-box selection.
        if let Ok(os2) = raw.os2() {
            let typo = [
                os2.s_typo_ascender(),
                os2.s_typo_descender(),
                os2.s_typo_line_gap(),
            ];
            if os2.version() >= 4 && os2.fs_selection().bits() & 0x80 != 0 {
                metrics = typo;
            } else {
                if metrics[0] == 0 {
                    metrics[0] = if typo[0] != 0 {
                        typo[0]
                    } else {
                        i16::try_from(os2.us_win_ascent()).ok()?
                    };
                }
                if metrics[1] == 0 {
                    metrics[1] = if typo[1] != 0 {
                        typo[1]
                    } else {
                        i16::try_from(os2.us_win_descent()).ok()?.checked_neg()?
                    };
                }
                if hhea.ascender().to_i16() == 0 || hhea.descender().to_i16() == 0 {
                    metrics[2] = if typo[0] != 0 || typo[1] != 0 {
                        typo[2]
                    } else {
                        0
                    };
                }
            }
        }
        // HarfRust requires owned data. There is exactly one additional byte
        // buffer, capped at the FONT_BYTES limit and dropped with
        // this rasterization. Moving Vec into Font/Blob performs no pixel copy.
        let mut owned = Vec::new();
        owned.try_reserve_exact(bytes.len()).ok()?;
        owned.extend_from_slice(bytes);
        let model = Font::new(owned, index)?;
        if model.num_glyphs() != u32::from(glyphs) || model.units_per_em() != upem {
            return None;
        }
        Some(Self {
            raw,
            model,
            scaler: None,
            metrics,
            glyphs,
            upem,
            charstrings: None,
            evaluations: Cell::new(0),
            evaluation_time: Cell::new(Duration::ZERO),
            exhausted: Cell::new(false),
            outlines: RefCell::new(BTreeMap::new()),
            extents: RefCell::new(BTreeMap::new()),
        })
    }
    pub fn table(&self, tag: &[u8; 4]) -> Option<&'font [u8]> {
        self.raw
            .table_data(skrifa::Tag::new(tag))
            .map(|data| data.as_bytes())
    }
    pub fn validated_glyf(&self) -> bool {
        self.raw.glyf().is_ok()
    }
    pub fn number_of_glyphs(&self) -> u16 {
        self.glyphs
    }
    pub fn units_per_em(&self) -> u16 {
        self.upem
    }
    pub fn ascender(&self) -> i16 {
        self.metrics[0]
    }
    pub fn descender(&self) -> i16 {
        self.metrics[1]
    }
    pub fn line_gap(&self) -> i16 {
        self.metrics[2]
    }
    pub fn glyph_index(&self, c: char) -> Option<GlyphId> {
        let id = self.model.charmap().map_unicode(c)?.to_u32();
        let id = u16::try_from(id).ok()?;
        (id < self.glyphs).then_some(GlyphId(id))
    }
    #[cfg(test)]
    pub fn glyph_hor_advance(&self, id: GlyphId) -> Option<u16> {
        if id.0 >= self.glyphs {
            return None;
        }
        let value = self
            .model
            .glyph_metrics()
            .h_advance(skrifa::GlyphId::new(u32::from(id.0)));
        (value.is_finite() && (0. ..=f32::from(u16::MAX)).contains(&value)).then_some(value as u16)
    }
    pub fn prepare_outlines(&mut self) -> Result<Vec<usize>, ContentError> {
        // Mandatory complete admission precedes any shaping/scaler draw.
        let (expansion, source) = match preflight_face(self)? {
            Outlines::Glyf(expansion) => (expansion, OutlineSource::Glyf),
            // No static per-glyph expansion cost: every distinct evaluation
            // is charged to CHARSTRING_EVALUATIONS by this face instead.
            Outlines::Cff => (vec![0; usize::from(self.glyphs)], OutlineSource::Cff),
            Outlines::Cff2 => (vec![0; usize::from(self.glyphs)], OutlineSource::Cff2),
        };
        let glyph_source = match source {
            OutlineSource::Glyf => GlyphSource::Glyf,
            OutlineSource::Cff2 => GlyphSource::Cff2,
            _ => GlyphSource::Cff,
        };
        // Font clone is an explicit cheap shared capability: the shaper and
        // scaler retain the SAME owned immutable bytes, not a second font copy.
        let order = GlyphSourceOrder::new(&[glyph_source]);
        let scaler = ScalerFont::force_unhinted(ScalerSource::new(self.model.clone(), order), None);
        if scaler.outline_source() != Some(source)
            || scaler.is_hinted()
            || scaler.ppem().is_some()
            || scaler.hint_options().is_some()
        {
            return Err(if source == OutlineSource::Glyf {
                invalid("font", "forced font-unit glyf policy mismatch")
            } else {
                invalid("font", "invalid CFF/CFF2 outline table")
            });
        }
        self.charstrings = (source != OutlineSource::Glyf).then_some(source);
        self.scaler = Some(scaler);
        Ok(expansion)
    }
    /// Whether outlines are charstrings, charged per distinct evaluation.
    pub fn has_charstrings(&self) -> bool {
        self.charstrings.is_some()
    }
    /// Runs one charstring evaluation if both the count and the cumulative
    /// time budgets still have room. A single evaluation is not interrupted;
    /// its own cost is bounded by the interpreter caps.
    fn evaluate<T>(&self, run: impl FnOnce() -> T) -> Result<T, ContentError> {
        let next = self.evaluations.get() + 1;
        if next > CHARSTRING_EVALUATIONS {
            return Err(invalid(
                "font",
                "distinct charstring glyph evaluations exceed budget",
            ));
        }
        if self.evaluation_time.get() > CHARSTRING_TIME {
            return Err(invalid("font", "charstring evaluation time exceeds budget"));
        }
        self.evaluations.set(next);
        let started = Instant::now();
        let result = run();
        self.evaluation_time
            .set(self.evaluation_time.get() + started.elapsed());
        Ok(result)
    }
    pub fn outline_glyph(
        &self,
        id: GlyphId,
        builder: &mut Curves,
    ) -> Result<Option<Bounds>, ContentError> {
        if id.0 >= self.glyphs {
            return Err(invalid("font", "outline glyph exceeds accepted table"));
        }
        let scaler = self
            .scaler
            .as_ref()
            .ok_or_else(|| invalid("font", "font was not preflighted before outlining"))?;
        let cached = self.outlines.borrow().get(&id.0).cloned();
        if let Some(cached) = cached {
            // A repeated charstring glyph is not evaluated (or charged) again.
            *builder = cached;
        } else {
            let Some(outline) = scaler.outline(skrifa::GlyphId::new(u32::from(id.0))) else {
                return Ok(None);
            };
            let expected = self.charstrings.unwrap_or(OutlineSource::Glyf);
            if outline.source() != expected {
                return Err(invalid("font", "outline bypasses its format preflight"));
            }
            let required = checked_scratch(outline.required_memory_size())?;
            let mut scratch = Vec::new();
            scratch
                .try_reserve_exact(required)
                .map_err(|_| invalid("font", "outline scratch allocation failed"))?;
            scratch.resize(required, 0);
            let mut draw = || outline.draw(DrawMemory::Buffer(&mut scratch), &mut *builder);
            let drawn = if self.charstrings.is_some() {
                self.evaluate(draw)?
            } else {
                draw()
            };
            drawn.map_err(|e| invalid("font", format!("forced-unhinted outline failed: {e}")))?;
            if self.charstrings.is_some() && !builder.exceeded {
                self.outlines.borrow_mut().insert(id.0, builder.clone());
            }
        }
        let Some(bounds) = builder.bounds else {
            return Ok(None);
        };
        // The old decoder bounded emitted endpoints AND quadratic controls,
        // then truncated each font-unit extremum to i16 before pixel scaling.
        // Header bboxes/tight Bezier extrema would change cropped geometry.
        fn metric(value: f32) -> Result<i16, ContentError> {
            let value = value.trunc();
            if !value.is_finite() || value < f32::from(i16::MIN) || value > f32::from(i16::MAX) {
                return Err(invalid(
                    "font",
                    "outline bounds exceed static font-unit profile",
                ));
            }
            Ok(value as i16)
        }
        Ok(Some(Bounds {
            x_min: metric(bounds.min.x)?,
            y_min: metric(bounds.min.y)?,
            x_max: metric(bounds.max.x)?,
            y_max: metric(bounds.max.y)?,
        }))
    }
}
fn checked_scratch(bytes: usize) -> Result<usize, ContentError> {
    if bytes > OUTLINE_SCRATCH {
        Err(invalid(
            "font",
            "outline scratch exceeds8MiB before allocation",
        ))
    } else {
        Ok(bytes)
    }
}
pub(super) fn shape_buffer(face: &Face<'_>, buffer: &mut Buffer) -> Result<(), ContentError> {
    if face.scaler.is_none() {
        return Err(invalid("font", "font was not preflighted before shaping"));
    }
    if !buffer.allocation_successful() {
        return Err(invalid(
            "text",
            "shaping buffer allocation/work budget failed",
        ));
    }
    let mut shaper = ShaperFont::new(&face.model).with_scale(i32::from(face.upem));
    if face.has_charstrings() {
        // Glyph extents evaluate charstrings; route them through the budget.
        shaper.set_font_funcs(Some(face));
    }
    let result = harfrust::shape(&shaper, buffer, ShapeOptions::default());
    if face.exhausted.get() {
        return Err(invalid(
            "font",
            "charstring glyph extents exceed the evaluation budget",
        ));
    }
    shape_status(result, buffer.allocation_successful())?;
    if buffer.glyph_infos().len() != buffer.glyph_positions().len()
        || buffer
            .glyph_infos()
            .iter()
            .any(|info| info.glyph_id >= u32::from(face.glyphs))
    {
        return Err(invalid(
            "font",
            "shaped glyph data exceeds accepted glyph table",
        ));
    }
    Ok(())
}
/// Default HarfRust queries, except that charstring glyph extents are cached
/// per glyph and charged to the face's evaluation budget.
impl FontFuncs for Face<'_> {
    fn nominal_glyphs(&self, font: &ShaperFont, glyphs: NominalGlyphs<'_>) -> usize {
        font.default_nominal_glyphs(glyphs)
    }
    fn glyph_h_advances(&self, font: &ShaperFont, advances: Advances<'_>) {
        font.default_glyph_h_advances(advances);
    }
    fn glyph_extents(&self, font: &ShaperFont, glyph: harfrust::GlyphId) -> Option<GlyphExtents> {
        if let Some(extents) = self.extents.borrow().get(&glyph.to_u32()) {
            return *extents;
        }
        if self.exhausted.get() {
            return None;
        }
        let Ok(extents) = self.evaluate(|| font.default_glyph_extents(glyph)) else {
            // Reported by shape_buffer after shaping returns.
            self.exhausted.set(true);
            return None;
        };
        self.extents.borrow_mut().insert(glyph.to_u32(), extents);
        extents
    }
}
fn shape_status(
    result: Result<(), harfrust::ShapeError>,
    allocated: bool,
) -> Result<(), ContentError> {
    result.map_err(|e| invalid("text", format!("shaping failed: {e}")))?;
    if !allocated {
        return Err(invalid(
            "text",
            "shaping buffer allocation/work budget failed",
        ));
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    const FONT: &[u8] = include_bytes!("../../../fixtures/fonts/dejavu-sans/DejaVuSans.ttf");
    #[test]
    fn legacy_head_range_and_hhea_zero_fallback_remain_unchanged() {
        fn table_start(tag: &[u8; 4]) -> usize {
            let count = u16::from_be_bytes(FONT[4..6].try_into().unwrap()) as usize;
            let record = (0..count)
                .map(|i| 12 + i * 16)
                .find(|i| &FONT[*i..*i + 4] == tag)
                .unwrap();
            u32::from_be_bytes(FONT[record + 8..record + 12].try_into().unwrap()) as usize
        }
        let mut changed = FONT.to_vec();
        let hhea = table_start(b"hhea");
        let os2 = table_start(b"OS/2");
        changed[hhea + 4..hhea + 8].fill(0);
        changed[hhea + 8..hhea + 10].copy_from_slice(&123i16.to_be_bytes());
        changed[os2..os2 + 2].copy_from_slice(&4u16.to_be_bytes());
        let selection = u16::from_be_bytes(changed[os2 + 62..os2 + 64].try_into().unwrap());
        changed[os2 + 62..os2 + 64].copy_from_slice(&(selection & !0x80).to_be_bytes());
        changed[os2 + 68..os2 + 72].fill(0);
        changed[os2 + 72..os2 + 74].copy_from_slice(&456i16.to_be_bytes());
        let face = Face::from_slice(&changed, 0).unwrap();
        assert_eq!(
            face.ascender(),
            i16::from_be_bytes(FONT[os2 + 74..os2 + 76].try_into().unwrap())
        );
        assert_eq!(
            face.descender(),
            -i16::from_be_bytes(FONT[os2 + 76..os2 + 78].try_into().unwrap())
        );
        assert_eq!(
            face.line_gap(),
            0,
            "zero typo metrics suppress the hhea gap"
        );
        let head = table_start(b"head");
        for upem in [0u16, 15, 16385, u16::MAX] {
            changed[head + 18..head + 20].copy_from_slice(&upem.to_be_bytes());
            assert!(Face::from_slice(&changed, 0).is_none());
        }
    }
    #[test]
    fn forced_font_units_never_enable_a_hinter_and_scratch_is_bounded_before_allocating() {
        let mut face = Face::from_slice(FONT, 0).unwrap();
        face.prepare_outlines().unwrap();
        let scaler = face.scaler.as_ref().unwrap();
        assert_eq!(scaler.ppem(), None);
        assert!(!scaler.is_hinted());
        assert!(scaler.hint_options().is_none());
        assert_eq!(scaler.outline_source(), Some(OutlineSource::Glyf));
        assert_eq!(checked_scratch(OUTLINE_SCRATCH).unwrap(), OUTLINE_SCRATCH);
        assert!(checked_scratch(OUTLINE_SCRATCH + 1).is_err());
        assert!(shape_status(Ok(()), false).is_err());
    }
    #[test]
    fn actual_shaper_error_is_not_consumed_as_a_successful_empty_run() {
        let mut face = Face::from_slice(FONT, 0).unwrap();
        face.prepare_outlines().unwrap();
        let mut buffer = Buffer::new();
        buffer.push_str("A");
        assert!(
            shape_buffer(&face, &mut buffer).is_err(),
            "direction-unset Result must propagate"
        );
    }
    #[test]
    fn instruction_only_mutation_leaves_the_forced_unhinted_mask_exactly_unchanged() {
        let mut changed = FONT.to_vec();
        let count = u16::from_be_bytes(FONT[4..6].try_into().unwrap()) as usize;
        let mut modified = 0;
        for i in 0..count {
            let record = 12 + i * 16;
            if [&b"prep"[..], &b"fpgm"[..]].contains(&&FONT[record..record + 4]) {
                let start =
                    u32::from_be_bytes(FONT[record + 8..record + 12].try_into().unwrap()) as usize;
                let len =
                    u32::from_be_bytes(FONT[record + 12..record + 16].try_into().unwrap()) as usize;
                changed[start..start + len].fill(0xff);
                modified += 1;
            }
        }
        assert!(modified > 0, "fixture contains TrueType programs");
        let baseline =
            super::super::rasterize_text("AБé", FONT, 32., crate::Limits::default()).unwrap();
        let actual =
            super::super::rasterize_text("AБé", &changed, 32., crate::Limits::default()).unwrap();
        assert_eq!(baseline, actual);
    }
}
