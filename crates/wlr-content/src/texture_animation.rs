//! Validated atlas metadata; no pixel ownership, path access, or playback workers.
//!
//! TEXS2/3 uniform author timing only. A validated first sidecar sequence may
//! supply the cycle (including TEXS2 zero-time sheets); no guessed frame rate.

use std::{mem::size_of, time::Duration};

use serde_json::Value;

use crate::{
    ContentError, Limits, invalid,
    texture_sheet::{FrameRecord, FrameTable},
    unsupported,
};

const MAX_FRAMES: usize = 4096;
const MAX_METADATA: usize = 1 << 20;
const MAX_SIDECAR: usize = 64 << 10;
const MAX_JSON_DEPTH: usize = 16;
const MAX_CYCLE_SECONDS: f64 = 86_400.;

/// The authored source of a validated uniform animation period.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimingSource {
    /// Equal positive TEXS frame durations, converted once as a complete cycle.
    TexsUniform,
    /// The first explicitly validated sidecar spritesheet sequence.
    SidecarSequence,
}

/// One validated affine atlas region, in physical page pixel coordinates.
#[derive(Debug, PartialEq)]
pub struct AtlasFrame {
    page: u32,
    origin: [f32; 2],
    basis_x: [f32; 2],
    basis_y: [f32; 2],
}

impl AtlasFrame {
    /// Index into the caller-owned atlas pages.
    pub fn page_index(&self) -> u32 {
        self.page
    }
    /// Top-left authored origin, before the two local UV basis vectors.
    pub fn origin(&self) -> [f32; 2] {
        self.origin
    }
    /// Pixel displacement for local UV `(1, 0)`.
    pub fn basis_x(&self) -> [f32; 2] {
        self.basis_x
    }
    /// Pixel displacement for local UV `(0, 1)`.
    pub fn basis_y(&self) -> [f32; 2] {
        self.basis_y
    }
}

/// Immutable validated regions and one positive uniform cycle.
///
/// Owns metadata only. The Scene owns and budgets decoded pages once; particles
/// pass their own pause-aware age rather than a shared global animation phase.
#[derive(Debug, PartialEq)]
pub struct AtlasMetadata {
    frames: Vec<AtlasFrame>,
    logical_extent: [u32; 2],
    cycle: Duration,
    timing_source: TimingSource,
    metadata_charge: usize,
}

impl AtlasMetadata {
    /// All authored regions in their original order, without pixel copies.
    pub fn frames(&self) -> &[AtlasFrame] {
        &self.frames
    }
    /// Number of validated regions (always in `1..=4096`).
    pub fn frame_count(&self) -> usize {
        self.frames.len()
    }
    /// Logical per-frame extent, not the physical atlas extent.
    pub fn logical_extent(&self) -> [u32; 2] {
        self.logical_extent
    }
    /// One positive complete cycle, converted once to nanoseconds.
    pub fn cycle_duration(&self) -> Duration {
        self.cycle
    }
    /// Explicit author timing origin; zero TEX times are never repaired by FPS.
    pub fn timing_source(&self) -> TimingSource {
        self.timing_source
    }
    /// Retained struct and frame payload charge, excluding allocator overhead.
    ///
    /// Sidecar input/DOM scratch and caller-owned pixels are separate budgets.
    pub fn metadata_charge(&self) -> usize {
        self.metadata_charge
    }
    /// Borrows the frame selected by one particle's active age.
    ///
    /// Half-open rational intervals avoid flooring each individual duration.
    /// Exact cycle boundaries select frame zero. Construction bounds the product
    /// below `86400 * 1e9 * 4096`, so this `u128` multiplication cannot overflow.
    pub fn frame_at(&self, age: Duration) -> &AtlasFrame {
        let position = age.as_nanos() % self.cycle.as_nanos();
        let index = position * self.frames.len() as u128 / self.cycle.as_nanos();
        &self.frames[index as usize]
    }
}

/// Parses an exact TEXS2/3 suffix against already validated physical page extents.
///
/// The caller supplies authorized bytes and a cancellation/deadline checkpoint.
/// No paths, pixels, format conversion or resource sharing are introduced here.
/// Sidecars are capped at 64 KiB/depth 16 in addition to the caller's JSON budget.
/// Multiple sequences and nonuniform raw TEX timings remain explicit refusals.
/// This first profile admits orthogonal regions with integral logical axis lengths;
/// both cross terms and full page-corner bounds remain explicitly validated.
///
/// # Errors
/// Rejects malformed geometry, page references, timing, sidecars and byte budgets;
/// propagates every checkpoint error without converting it to a valid animation.
pub fn parse_texs_metadata(
    suffix: &[u8],
    page_extents: &[[u32; 2]],
    sidecar: Option<&[u8]>,
    asset: &str,
    limits: Limits,
    checkpoint: &mut impl FnMut() -> Result<(), ContentError>,
) -> Result<AtlasMetadata, ContentError> {
    checkpoint()?;
    if suffix.len() > limits.asset_bytes {
        return Err(invalid(asset, "atlas metadata exceeds asset budget"));
    }
    if page_extents.is_empty() || page_extents.len() > MAX_FRAMES {
        return Err(invalid(asset, "atlas page count outside 1..4096"));
    }
    for extent in page_extents {
        checkpoint()?;
        if extent.iter().any(|&n| n == 0 || n > limits.texture_side) {
            return Err(invalid(asset, "atlas physical page extent"));
        }
    }
    let (table, mut reader) = FrameTable::read(suffix, asset, MAX_FRAMES)?;
    if table.version == 1 {
        return Err(unsupported(asset, "atlas metadata other than TEXS2/3"));
    }
    let FrameTable { count, canvas, .. } = table;
    let metadata_charge = count
        .checked_mul(size_of::<AtlasFrame>())
        .and_then(|bytes| bytes.checked_add(size_of::<AtlasMetadata>()))
        .ok_or_else(|| invalid(asset, "atlas metadata charge overflow"))?;
    if metadata_charge > MAX_METADATA
        || metadata_charge > limits.decoded_bytes
        || metadata_charge > limits.scene_decoded_bytes
    {
        return Err(invalid(asset, "atlas metadata charge exceeds budget"));
    }
    checkpoint()?;
    let mut frames = Vec::new();
    frames
        .try_reserve_exact(count)
        .map_err(|_| invalid(asset, "atlas metadata allocation"))?;
    let mut raw_duration = None;
    let mut logical_extent = canvas;
    for _ in 0..count {
        checkpoint()?;
        let FrameRecord {
            page,
            seconds: duration,
            origin,
            axis_x,
            axis_y,
        } = table.record(&mut reader)?;
        if !duration.is_finite() || duration < 0. {
            return Err(invalid(
                asset,
                "atlas frame duration must be finite nonnegative",
            ));
        }
        if let Some(first) = raw_duration {
            if duration != first {
                return Err(unsupported(asset, "nonuniform TEXS atlas timing"));
            }
        } else {
            raw_duration = Some(duration);
        }
        let frame = AtlasFrame {
            page,
            origin,
            basis_x: axis_x,
            basis_y: axis_y,
        };
        let extent = frame_extent(&frame, asset, limits)?;
        if let Some(expected) = logical_extent {
            let matches = match canvas {
                Some(canvas) => fits_canvas(&frame, canvas),
                None => extent == expected,
            };
            if !matches {
                return Err(invalid(
                    asset,
                    "atlas frame extent disagrees with logical canvas",
                ));
            }
        } else {
            logical_extent = Some(extent);
        }
        let physical = page_extents
            .get(page as usize)
            .ok_or_else(|| invalid(asset, "atlas frame page index"))?;
        validate_corners(&frame, *physical, asset)?;
        frames.push(frame);
    }
    checkpoint()?;
    let logical_extent = logical_extent.ok_or_else(|| invalid(asset, "empty atlas"))?;
    // An override does not make malformed/overflowing raw timing acceptable.
    let raw_seconds = f64::from(raw_duration.unwrap_or(0.)) * count as f64;
    let raw_cycle = if raw_seconds == 0. {
        None
    } else {
        Some(cycle_duration(raw_seconds, count, asset)?)
    };
    let authored_cycle = sidecar
        .map(|bytes| sidecar_cycle(bytes, count, logical_extent, asset, limits, checkpoint))
        .transpose()?
        .flatten();
    let (cycle, timing_source) = if let Some(cycle) = authored_cycle {
        (cycle, TimingSource::SidecarSequence)
    } else {
        let cycle = raw_cycle
            .ok_or_else(|| unsupported(asset, "zero TEXS cycle without authored sidecar timing"))?;
        (cycle, TimingSource::TexsUniform)
    };
    checkpoint()?;
    Ok(AtlasMetadata {
        frames,
        logical_extent,
        cycle,
        timing_source,
        metadata_charge,
    })
}

fn frame_extent(frame: &AtlasFrame, asset: &str, limits: Limits) -> Result<[u32; 2], ContentError> {
    let mut extent = [0; 2];
    for (out, axis) in extent.iter_mut().zip([frame.basis_x, frame.basis_y]) {
        let squared = f64::from(axis[0]).powi(2) + f64::from(axis[1]).powi(2);
        let length = squared.sqrt();
        // Authored grids need not divide the page (leaves1: 512/6 x 512/5 px
        // cells); the logical extent only feeds the sprite aspect, so it is the
        // rounded cell size. Sampling keeps the exact float basis.
        if !length.is_finite() || length < 1. || length > f64::from(limits.texture_side) {
            return Err(invalid(
                asset,
                "atlas basis must have a finite extent within the texture side",
            ));
        }
        *out = length.round() as u32;
    }
    let dot = f64::from(frame.basis_x[0]) * f64::from(frame.basis_y[0])
        + f64::from(frame.basis_x[1]) * f64::from(frame.basis_y[1]);
    if dot != 0. {
        return Err(unsupported(asset, "nonorthogonal atlas frame basis"));
    }
    Ok(extent)
}

/// A TEXS0003 canvas stores the integer part of a fractional grid cell
/// (rosepetals: 102.5 px cells, canvas 102), so it matches a frame whose exact
/// extent truncates or rounds to it.
fn fits_canvas(frame: &AtlasFrame, canvas: [u32; 2]) -> bool {
    [frame.basis_x, frame.basis_y]
        .iter()
        .zip(canvas)
        .all(|(axis, expected)| {
            is_cell_side(f64::from(axis[0]).hypot(f64::from(axis[1])), expected)
        })
}

/// Whether an exact cell side is the one a table stores as `stored`.
fn is_cell_side(side: f64, stored: u32) -> bool {
    side.floor() == f64::from(stored) || side.round() == f64::from(stored)
}

fn validate_corners(
    frame: &AtlasFrame,
    physical: [u32; 2],
    asset: &str,
) -> Result<(), ContentError> {
    for x in [0., 1.] {
        for y in [0., 1.] {
            for (axis, &bound) in physical.iter().enumerate() {
                let value = f64::from(frame.origin[axis])
                    + x * f64::from(frame.basis_x[axis])
                    + y * f64::from(frame.basis_y[axis]);
                // Authored grids may overshoot the page (leaves1 has a sixth
                // 102.4 px row on a 512 px page): such frames sample through the
                // TEX address mode, exactly as on the GPU in WE. Only corners
                // farther than one page outside are rejected as nonsense.
                let bound = f64::from(bound);
                if !value.is_finite() || value < -bound || value > 2. * bound {
                    return Err(invalid(asset, "atlas affine corner outside physical page"));
                }
            }
        }
    }
    Ok(())
}

fn cycle_duration(seconds: f64, count: usize, asset: &str) -> Result<Duration, ContentError> {
    if !seconds.is_finite() || seconds <= 0. || seconds > MAX_CYCLE_SECONDS {
        return Err(invalid(asset, "atlas cycle outside positive one-day bound"));
    }
    let duration = Duration::try_from_secs_f64(seconds)
        .map_err(|_| invalid(asset, "atlas cycle duration overflow"))?;
    if duration.as_nanos() < count as u128 {
        return Err(invalid(
            asset,
            "atlas cycle has fewer nanoseconds than frames",
        ));
    }
    Ok(duration)
}

fn sidecar_cycle(
    bytes: &[u8],
    count: usize,
    extent: [u32; 2],
    asset: &str,
    limits: Limits,
    checkpoint: &mut impl FnMut() -> Result<(), ContentError>,
) -> Result<Option<Duration>, ContentError> {
    if bytes.len() > limits.json_bytes || bytes.len() > MAX_SIDECAR {
        return Err(invalid(asset, "atlas sidecar exceeds JSON byte budget"));
    }
    let mut depth = 0usize;
    let mut string = false;
    let mut escaped = false;
    for (index, &byte) in bytes.iter().enumerate() {
        if index % 4096 == 0 {
            checkpoint()?;
        }
        if string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                string = false;
            }
        } else {
            match byte {
                b'"' => string = true,
                b'{' | b'[' => {
                    depth += 1;
                    if depth > MAX_JSON_DEPTH {
                        return Err(invalid(asset, "atlas sidecar JSON depth"));
                    }
                }
                b'}' | b']' => {
                    depth = depth
                        .checked_sub(1)
                        .ok_or_else(|| invalid(asset, "atlas sidecar JSON nesting"))?;
                }
                _ => {}
            }
        }
    }
    checkpoint()?;
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|error| invalid(asset, format!("atlas sidecar JSON: {error}")))?;
    let object = value
        .as_object()
        .ok_or_else(|| invalid(asset, "atlas sidecar object"))?;
    let Some(sequences) = object.get("spritesheetsequences") else {
        return Ok(None);
    };
    let sequences = sequences
        .as_array()
        .ok_or_else(|| invalid(asset, "atlas sidecar sequence array"))?;
    if sequences.is_empty() {
        return Ok(None);
    }
    if sequences.len() != 1 {
        return Err(unsupported(
            asset,
            "atlas sidecar requires exactly one sequence",
        ));
    }
    let sequence = sequences[0]
        .as_object()
        .ok_or_else(|| invalid(asset, "atlas sidecar sequence object"))?;
    if sequence.get("frames").and_then(Value::as_u64) != Some(count as u64) {
        return Err(invalid(asset, "atlas sidecar frame count mismatch"));
    }
    for (key, expected) in [("width", extent[0]), ("height", extent[1])] {
        // The logical extent is a whole number; sidecars store the exact float
        // cell (204.8 for 1024/5, where the table says 204).
        if sequence
            .get(key)
            .and_then(Value::as_f64)
            .is_none_or(|value| !is_cell_side(value, expected))
        {
            return Err(invalid(asset, "atlas sidecar extent mismatch"));
        }
    }
    let seconds = sequence
        .get("duration")
        .and_then(Value::as_f64)
        .ok_or_else(|| invalid(asset, "atlas sidecar duration number"))?;
    let cycle = cycle_duration(seconds, count, asset)?;
    checkpoint()?;
    Ok(Some(cycle))
}

#[cfg(test)]
mod tests {
    use super::*;

    // First-party TEXS bytes, never copied from Steam assets or candidate output.
    // One 8x8 grid of authored 128px regions on page zero.
    fn fixture(version: u8, count: u32, seconds: f32) -> Vec<u8> {
        let mut bytes = if version == 2 {
            b"TEXS0002\0".to_vec()
        } else {
            b"TEXS0003\0".to_vec()
        };
        bytes.extend(count.to_le_bytes());
        if version == 3 {
            bytes.extend(128u32.to_le_bytes());
            bytes.extend(128u32.to_le_bytes());
        }
        for frame in 0..count {
            bytes.extend(0u32.to_le_bytes());
            for value in [
                seconds,
                (frame % 8 * 128) as f32,
                (frame / 8 * 128) as f32,
                128.,
                0.,
                0.,
                128.,
            ] {
                bytes.extend(value.to_le_bytes());
            }
        }
        bytes
    }

    fn sidecar(count: u32, seconds: f64) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({"spritesheetsequences":[{
            "frames":count,"width":128,"height":128,"duration":seconds
        }]}))
        .unwrap()
    }

    fn parse(bytes: &[u8], sidecar: Option<&[u8]>) -> Result<AtlasMetadata, ContentError> {
        parse_texs_metadata(
            bytes,
            &[[1024, 1024]],
            sidecar,
            "authored.tex",
            Limits::default(),
            &mut || Ok(()),
        )
    }

    fn set_float(bytes: &mut [u8], offset: usize, value: f32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    #[test]
    fn atlas_zero_texs2_requires_real_author_cycle_positive_texs3_keeps_source() {
        let zero = fixture(2, 64, 0.);
        assert!(matches!(
            parse(&zero, None),
            Err(ContentError::Unsupported { .. })
        ));
        let authored = sidecar(64, 1.);
        let result = parse(&zero, Some(&authored)).unwrap();
        assert_eq!(result.timing_source(), TimingSource::SidecarSequence);
        assert_eq!(result.cycle_duration(), Duration::from_secs(1));
        assert_eq!(result.logical_extent(), [128, 128]);
        assert_eq!(result.frame_count(), 64);
        let positive = parse(&fixture(3, 64, 1. / 64.), None).unwrap();
        assert_eq!(positive.timing_source(), TimingSource::TexsUniform);
        assert_eq!(positive.cycle_duration(), result.cycle_duration());
        assert_eq!(positive.frames(), result.frames());
    }

    #[test]
    fn atlas_all64_half_open_endpoints_wrap_and_particle_birth_phases() {
        let bytes = fixture(3, 64, 1. / 64.);
        let atlas = parse(&bytes, None).unwrap();
        for index in 0..64u64 {
            let start = index * 15_625_000;
            let frame = atlas.frame_at(Duration::from_nanos(start));
            assert_eq!(
                frame.origin(),
                [(index % 8 * 128) as f32, (index / 8 * 128) as f32]
            );
            assert!(std::ptr::eq(frame, &atlas.frames()[index as usize]));
            assert!(std::ptr::eq(
                atlas.frame_at(Duration::from_nanos(start + 15_624_999)),
                frame
            ));
        }
        assert!(std::ptr::eq(
            atlas.frame_at(Duration::from_secs(1)),
            &atlas.frames()[0]
        ));
        assert!(std::ptr::eq(
            atlas.frame_at(Duration::from_nanos(1_015_625_000)),
            &atlas.frames()[1]
        ));
        let active = Duration::from_millis(500);
        let birth_b = Duration::from_millis(250);
        assert!(std::ptr::eq(atlas.frame_at(active), &atlas.frames()[32]));
        assert!(std::ptr::eq(
            atlas.frame_at(active - birth_b),
            &atlas.frames()[16]
        ));
        assert!(std::ptr::eq(
            atlas.frame_at(active + birth_b),
            &atlas.frames()[48]
        ));
        assert!(std::ptr::eq(
            atlas.frame_at(Duration::ZERO),
            &atlas.frames()[0]
        ));
        assert!(atlas.frames().contains(atlas.frame_at(Duration::MAX)));
    }

    #[test]
    fn atlas_rational_uniform_thirds_do_not_accumulate_floored_frame_durations() {
        let bytes = fixture(2, 3, 0.);
        let author = sidecar(3, 1.);
        let atlas = parse(&bytes, Some(&author)).unwrap();
        for (time, index) in [
            (333_333_333, 0),
            (333_333_334, 1),
            (666_666_666, 1),
            (666_666_667, 2),
            (999_999_999, 2),
            (1_000_000_000, 0),
        ] {
            assert!(std::ptr::eq(
                atlas.frame_at(Duration::from_nanos(time)),
                &atlas.frames()[index]
            ));
        }
    }

    #[test]
    fn atlas_affine_columns_rotation_and_full_corner_validation() {
        let mut bytes = fixture(2, 1, 1.);
        // The file stores the origin, then axis X (x, y), then axis Y (x, y).
        for (offset, value) in [
            (21, 128.),
            (25, 0.),
            (29, 0.),
            (33, 128.),
            (37, -128.),
            (41, 0.),
        ] {
            set_float(&mut bytes, offset, value);
        }
        let atlas = parse(&bytes, None).unwrap();
        let frame = atlas.frame_at(Duration::ZERO);
        assert_eq!(frame.origin(), [128., 0.]);
        assert_eq!(frame.basis_x(), [0., 128.]);
        assert_eq!(frame.basis_y(), [-128., 0.]);
        assert_eq!(atlas.logical_extent(), [128, 128]);
        // Corners may overshoot the page by up to one page (sampled through the
        // address mode); a corner beyond that is rejected.
        let mut diagonal = fixture(2, 1, 1.);
        for (offset, value) in [
            (21, 1900.),
            (25, 96.),
            (29, 96.),
            (33, 128.),
            (37, 128.),
            (41, -96.),
        ] {
            set_float(&mut diagonal, offset, value);
        }
        // Lengths160, dot0; the combined corner(2124,128) exceeds 2 * 1024.
        assert!(parse(&diagonal, None).is_err());
        set_float(&mut diagonal, 21, 810.);
        assert!(
            parse(&diagonal, None).is_ok(),
            "corner (1034,128) overshoots once"
        );
        set_float(&mut bytes, 21, -1000.);
        assert!(parse(&bytes, None).is_err());
    }

    /// A 40x20 picture stored a quarter turn round takes 20x40 pixels of the page.
    #[test]
    fn atlas_turned_oblong_frame_keeps_the_canvas_of_the_picture() {
        for version in [2, 3] {
            let mut bytes = if version == 2 {
                b"TEXS0002\0".to_vec()
            } else {
                b"TEXS0003\0".to_vec()
            };
            bytes.extend(1u32.to_le_bytes());
            if version == 3 {
                bytes.extend([40u32, 20].map(u32::to_le_bytes).concat());
            }
            bytes.extend(0u32.to_le_bytes());
            for value in [1f32, 44., 42., 0., -40., 20., 0.] {
                bytes.extend(value.to_le_bytes());
            }
            let atlas = parse_texs_metadata(
                &bytes,
                &[[128, 64]],
                None,
                "turned.tex",
                Limits::default(),
                &mut || Ok(()),
            )
            .unwrap();
            assert_eq!(atlas.logical_extent(), [40, 20], "TEXS{version}");
            let frame = atlas.frame_at(Duration::ZERO);
            assert_eq!(frame.origin(), [44., 42.]);
            assert_eq!(frame.basis_x(), [0., -40.]);
            assert_eq!(frame.basis_y(), [20., 0.]);
        }
    }

    #[test]
    fn atlas_rejects_nonfinite_degenerate_skew_canvas_and_page_geometry() {
        for (offset, value) in [(21, f32::NAN), (25, f32::INFINITY), (29, 0.), (33, 1.)] {
            let mut bytes = fixture(2, 1, 1.);
            set_float(&mut bytes, offset, value);
            assert!(
                parse(&bytes, None).is_err(),
                "offset={offset} value={value}"
            );
        }
        // A grid cell need not be integral (512/6); its rounded size is logical.
        let mut fractional = fixture(2, 1, 1.);
        set_float(&mut fractional, 29, 127.5);
        assert_eq!(parse(&fractional, None).unwrap().logical_extent()[0], 128);
        let mut page = fixture(2, 1, 1.);
        page[13..17].copy_from_slice(&1u32.to_le_bytes());
        assert!(parse(&page, None).is_err());
        let mut canvas = fixture(3, 1, 1.);
        canvas[13..17].copy_from_slice(&127u32.to_le_bytes());
        assert!(parse(&canvas, None).is_err());
        // The canvas keeps the integer part of a fractional cell (102.5 -> 102).
        let mut truncated = fixture(3, 1, 1.);
        truncated[13..17].copy_from_slice(&102u32.to_le_bytes());
        set_float(&mut truncated, 37, 102.5);
        assert_eq!(
            parse(&truncated, None).unwrap().logical_extent(),
            [102, 128]
        );
        assert!(
            parse_texs_metadata(
                &fixture(2, 1, 1.),
                &[[0, 1024]],
                None,
                "bad",
                Limits::default(),
                &mut || Ok(())
            )
            .is_err()
        );
    }

    #[test]
    fn atlas_binary_exact_eof_count_and_metadata_reservation_are_bounded() {
        let bytes = fixture(2, 2, 0.5);
        for end in 0..bytes.len() {
            assert!(parse(&bytes[..end], None).is_err(), "truncation={end}");
        }
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(parse(&trailing, None).is_err());
        for count in [0, 4097, u32::MAX] {
            let mut bad = bytes.clone();
            bad[9..13].copy_from_slice(&count.to_le_bytes());
            assert!(parse(&bad, None).is_err());
        }
        let atlas = parse(&bytes, None).unwrap();
        assert_eq!(
            atlas.metadata_charge(),
            size_of::<AtlasMetadata>() + 2 * size_of::<AtlasFrame>()
        );
        let limits = Limits {
            decoded_bytes: atlas.metadata_charge() - 1,
            ..Limits::default()
        };
        assert!(
            parse_texs_metadata(&bytes, &[[1024, 1024]], None, "budget", limits, &mut || Ok(
                ()
            ))
            .is_err()
        );
        let limits = Limits {
            scene_decoded_bytes: atlas.metadata_charge() - 1,
            ..Limits::default()
        };
        assert!(
            parse_texs_metadata(&bytes, &[[1024, 1024]], None, "budget", limits, &mut || Ok(
                ()
            ))
            .is_err()
        );
        let limits = Limits {
            asset_bytes: bytes.len() - 1,
            ..Limits::default()
        };
        assert!(
            parse_texs_metadata(&bytes, &[[1024, 1024]], None, "budget", limits, &mut || Ok(
                ()
            ))
            .is_err()
        );
    }

    #[test]
    fn atlas_uniform_duration_validation_and_once_converted_cycle() {
        for value in [-1., f32::NAN, f32::INFINITY, 100_000., f32::MIN_POSITIVE] {
            assert!(
                parse(&fixture(2, 1, value), None).is_err(),
                "duration={value}"
            );
        }
        let mut variable = fixture(2, 2, 0.5);
        set_float(&mut variable, 49, 0.25);
        assert!(matches!(
            parse(&variable, None),
            Err(ContentError::Unsupported { .. })
        ));
        assert!(parse(&fixture(2, 64, f32::MAX), Some(&sidecar(64, 1.))).is_err());
        // Exact one-day bound and conversion are for the complete cycle.
        assert_eq!(
            parse(&fixture(2, 1, 86400.), None)
                .unwrap()
                .cycle_duration(),
            Duration::from_secs(86400)
        );
        assert!(parse(&fixture(2, 2, 86400.), None).is_err());
    }

    #[test]
    fn atlas_present_sidecar_validates_even_when_tex_timing_is_usable() {
        let bytes = fixture(3, 64, 1. / 64.);
        for side in [
            b"{".as_slice(),
            b"null",
            b"[]",
            b"{\"spritesheetsequences\":null}",
            b"{\"spritesheetsequences\":{}}",
            b"{\"spritesheetsequences\":[null]}",
            b"{\"spritesheetsequences\":[{},{}]}",
        ] {
            assert!(parse(&bytes, Some(side)).is_err());
        }
        for side in [b"{}".as_slice(), b"{\"spritesheetsequences\":[]}"] {
            assert_eq!(
                parse(&bytes, Some(side)).unwrap().timing_source(),
                TimingSource::TexsUniform
            );
            assert!(matches!(
                parse(&fixture(2, 64, 0.), Some(side)),
                Err(ContentError::Unsupported { .. })
            ));
        }
        for (key, value) in [
            ("frames", serde_json::json!(63)),
            ("frames", serde_json::json!(64.0)),
            ("width", serde_json::json!(127)),
            ("height", serde_json::json!("128")),
            ("duration", serde_json::json!(0)),
            ("duration", serde_json::json!(-1)),
            ("duration", serde_json::json!(true)),
            ("duration", serde_json::json!(100000)),
        ] {
            let mut author: Value = serde_json::from_slice(&sidecar(64, 1.)).unwrap();
            author["spritesheetsequences"][0][key] = value;
            assert!(
                parse(&bytes, Some(&serde_json::to_vec(&author).unwrap())).is_err(),
                "key={key}"
            );
        }
        for width in [127.6, 128.4, 128.9] {
            let mut author: Value = serde_json::from_slice(&sidecar(64, 1.)).unwrap();
            author["spritesheetsequences"][0]["width"] = serde_json::json!(width);
            let author = serde_json::to_vec(&author).unwrap();
            assert!(parse(&bytes, Some(&author)).is_ok(), "{width}");
        }
        let override_cycle = sidecar(64, 2.);
        assert_eq!(
            parse(&bytes, Some(&override_cycle))
                .unwrap()
                .cycle_duration(),
            Duration::from_secs(2)
        );
    }

    #[test]
    fn atlas_sidecar_depth_bytes_and_escaped_string_preflight() {
        let bytes = fixture(3, 1, 1.);
        let depth = format!("{}0{}", "[".repeat(17), "]".repeat(17));
        assert!(parse(&bytes, Some(depth.as_bytes())).is_err());
        assert!(parse(&bytes, Some(&vec![b' '; MAX_SIDECAR + 1])).is_err());
        let author = sidecar(1, 1.);
        let limits = Limits {
            json_bytes: author.len() - 1,
            ..Limits::default()
        };
        assert!(
            parse_texs_metadata(
                &bytes,
                &[[1024, 1024]],
                Some(&author),
                "json-budget",
                limits,
                &mut || Ok(())
            )
            .is_err()
        );
        let escaped = br#"{"note":"[ { \" \\ ] }","spritesheetsequences":[{"frames":1,"width":128,"height":128,"duration":1}]}"#;
        assert!(parse(&bytes, Some(escaped)).is_ok());
    }

    #[test]
    fn atlas_checkpoint_errors_propagate_before_and_during_metadata_work() {
        let bytes = fixture(2, 64, 0.);
        let author = sidecar(64, 1.);
        for fail_at in [1, 2, 3, 4, 32, 66, 68, 70] {
            let mut calls = 0;
            let result = parse_texs_metadata(
                &bytes,
                &[[1024, 1024]],
                Some(&author),
                "cancel",
                Limits::default(),
                &mut || {
                    calls += 1;
                    if calls == fail_at {
                        Err(invalid("cancel", "author cancellation"))
                    } else {
                        Ok(())
                    }
                },
            );
            assert!(
                matches!(result, Err(ContentError::Invalid { reason, .. }) if reason == "author cancellation"),
                "checkpoint={fail_at} calls={calls}"
            );
            assert_eq!(calls, fail_at);
        }
    }
}
