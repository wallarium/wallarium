//! Spritesheet (`IsGif`) TEX as timed full-canvas frames for texture slot zero.
//!
//! Upstream binds page `frameNumber` and moves `g_Texture0Translation/Rotation`
//! over it (`CPass::resolveTextureAnimationState`). Here every frame is cropped
//! once into its own canvas, so the existing raw animated source and its
//! active-clock upload path present it; the shader then samples the identity
//! transform. Only axis-aligned integral frames are admitted.

use std::time::Duration;

use super::{Header, MipEntry, decode_level, decompress_mip, read_header, read_mip, rgba_len};
use crate::assets::Reader;
use crate::raw_image::DecodedAnimation;
use crate::{ContentError, DecodedImage, Limits, RawImage, TextureSampling, invalid, unsupported};

/// Same retained-surface bound as imported GIF/WebP and the renderer profile.
const MAX_FRAMES: usize = 512;
/// One frame-table record: page index, time and six geometry fields.
const FRAME_RECORD: usize = 32;

/// One validated crop rectangle with its authored display time.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Frame {
    page: usize,
    origin: [u32; 2],
    seconds: f32,
}

/// Decodes a spritesheet TEX into timed, full-canvas RGBA frames.
///
/// Pages and the frame table are validated, and the retained frames plus the
/// largest temporary page are admitted against `limits.decoded_bytes`, before
/// any page is decompressed. Pages are decoded one at a time and dropped after
/// their frames are cropped. Zero-duration frames are never shown by upstream's
/// subtraction walk and are dropped; when every duration is zero upstream shows
/// frame zero forever (`fmod(t, 0)` is NaN), so the result is static.
///
/// # Errors
/// Rejects malformed headers/tables, rotated or fractional frames, frames outside
/// their page, budgets, and propagates every checkpoint error.
pub(crate) fn decode_animated_texture(
    data: &[u8],
    asset: &str,
    limits: Limits,
    checkpoint: &mut impl FnMut() -> Result<(), ContentError>,
) -> Result<(RawImage, TextureSampling), ContentError> {
    let _trace = crate::load_trace::span(crate::load_trace::Phase::TextureDecode);
    checkpoint()?;
    if data.len() > limits.asset_bytes {
        return Err(invalid(asset, "texture exceeds byte limit"));
    }
    let mut reader = Reader::new(data, asset);
    let header = read_header(&mut reader, asset, limits)?;
    if !header.is_gif() {
        return Err(invalid(asset, "texture is not a spritesheet"));
    }
    let pages = read_pages(&mut reader, &header, asset, limits)?;
    checkpoint()?;
    let extents: Vec<[u32; 2]> = pages.iter().map(|page| page.extent).collect();
    let (extent, frames) = read_frames(&data[reader.pos..], &extents, asset, limits)?;
    let canvas = rgba_len(extent[0], extent[1], asset, limits)?;
    let shown: Vec<Frame> = frames.iter().copied().filter(|f| f.seconds > 0.).collect();
    let shown = if shown.is_empty() {
        vec![frames[0]]
    } else {
        shown
    };
    let retained = canvas
        .checked_mul(shown.len())
        .ok_or_else(|| invalid(asset, "spritesheet frame bytes overflow"))?;
    let largest_page = extents
        .iter()
        .map(|page| rgba_len(page[0], page[1], asset, limits))
        .try_fold(0usize, |max, len| len.map(|len| max.max(len)))?;
    if retained
        .checked_add(largest_page)
        .is_none_or(|peak| peak > limits.decoded_bytes)
    {
        return Err(invalid(
            asset,
            format!(
                "spritesheet frames exceed decoded byte limit (frames: {retained}, page: {largest_page}, cap: {})",
                limits.decoded_bytes
            ),
        ));
    }
    let mut cropped: Vec<Option<DecodedImage>> = Vec::new();
    cropped
        .try_reserve_exact(shown.len())
        .map_err(|_| invalid(asset, "spritesheet frame table allocation"))?;
    cropped.resize_with(shown.len(), || None);
    for (index, page) in pages.into_iter().enumerate() {
        if !shown.iter().any(|frame| frame.page == index) {
            continue;
        }
        checkpoint()?;
        let pixels = decompress_mip(page.payload, page.compression, page.declared_len, asset)?;
        let image = decode_level(
            pixels,
            page.extent[0],
            page.extent[1],
            header.format,
            header.flags,
            header.embedded,
            asset,
            limits,
        )?;
        checkpoint()?;
        for (slot, frame) in cropped.iter_mut().zip(&shown) {
            if frame.page == index {
                *slot = Some(crop(&image, frame.origin, extent));
            }
        }
    }
    checkpoint()?;
    let mut images = cropped
        .into_iter()
        .map(|image| image.ok_or_else(|| invalid(asset, "spritesheet frame page was not decoded")));
    let image = if shown.len() == 1 {
        RawImage::Static(images.next().expect("shown holds at least one frame")?)
    } else {
        let timed = images
            .zip(&shown)
            .map(|(image, frame)| {
                let duration = Duration::try_from_secs_f32(frame.seconds)
                    .map_err(|_| invalid(asset, "spritesheet frame time overflow"))?;
                image.map(|image| (image, duration))
            })
            .collect::<Result<Vec<_>, _>>()?;
        RawImage::Animated(DecodedAnimation::repeating(timed, asset)?)
    };
    Ok((image, header.sampling()))
}

/// Shown frame durations (seconds, in order) of a spritesheet TEX, without
/// decompressing any page: exactly the frames [`decode_animated_texture`]
/// retains, so a script position addresses the frame the renderer shows.
/// `None` when the texture is not a spritesheet.
///
/// # Errors
/// The same header, page table and frame table checks as decoding.
pub(crate) fn spritesheet_frame_seconds(
    data: &[u8],
    asset: &str,
    limits: Limits,
) -> Result<Option<Vec<f32>>, ContentError> {
    if data.len() > limits.asset_bytes {
        return Err(invalid(asset, "texture exceeds byte limit"));
    }
    let mut reader = Reader::new(data, asset);
    let header = read_header(&mut reader, asset, limits)?;
    if !header.is_gif() {
        return Ok(None);
    }
    let pages = read_pages(&mut reader, &header, asset, limits)?;
    let extents: Vec<[u32; 2]> = pages.iter().map(|page| page.extent).collect();
    let (_, frames) = read_frames(&data[reader.pos..], &extents, asset, limits)?;
    let shown: Vec<f32> = frames
        .iter()
        .map(|frame| frame.seconds)
        .filter(|seconds| *seconds > 0.)
        .collect();
    Ok(Some(shown))
}

/// Reads every page's mip table; only mip zero is retained (frames are 1-mip).
fn read_pages<'source>(
    reader: &mut Reader<'source>,
    header: &Header,
    asset: &str,
    limits: Limits,
) -> Result<Vec<MipEntry<'source>>, ContentError> {
    let mut pages = Vec::new();
    for _ in 0..header.images {
        let count = reader.u32()?;
        if count == 0 || count > 16 {
            return Err(invalid(asset, "mip count outside 1..16"));
        }
        let first = read_mip(reader, header.version, asset, limits)?;
        for _ in 1..count {
            read_mip(reader, header.version, asset, limits)?;
        }
        pages.push(first);
    }
    Ok(pages)
}

fn read_f32(reader: &mut Reader<'_>) -> Result<f32, ContentError> {
    let bytes = reader.take(4)?;
    Ok(f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// Parses the exact TEXS0001..0003 suffix (`TextureParser::parseAnimations`).
fn read_frames(
    suffix: &[u8],
    pages: &[[u32; 2]],
    asset: &str,
    limits: Limits,
) -> Result<([u32; 2], Vec<Frame>), ContentError> {
    let mut reader = Reader::new(suffix, asset);
    let version = match reader.take(9)? {
        b"TEXS0001\0" => 1,
        b"TEXS0002\0" => 2,
        b"TEXS0003\0" => 3,
        _ => return Err(unsupported(asset, "spritesheet table other than TEXS1..3")),
    };
    let count = reader.u32()? as usize;
    if !(1..=MAX_FRAMES).contains(&count) {
        return Err(unsupported(
            asset,
            format!("spritesheet with {count} frames (supported 1..{MAX_FRAMES})"),
        ));
    }
    let canvas = if version == 3 {
        Some([reader.u32()?, reader.u32()?])
    } else {
        None
    };
    if suffix.len() - reader.pos != count * FRAME_RECORD {
        return Err(invalid(
            asset,
            "spritesheet frame table length or trailing bytes",
        ));
    }
    let mut extent = canvas;
    let mut frames = Vec::with_capacity(count);
    for _ in 0..count {
        let page = reader.u32()? as usize;
        let seconds = read_f32(&mut reader)?;
        // TEXS0001 stores integers; record order is x, y, width1, width2,
        // height2, height1 (the two cross terms are unknown in TEXS0001).
        let mut geometry = [0f32; 6];
        for value in &mut geometry {
            *value = if version == 1 {
                reader.u32()? as f32
            } else {
                read_f32(&mut reader)?
            };
        }
        if version == 1 {
            geometry[3] = 0.;
            geometry[4] = 0.;
        }
        let [x, y, width, cross_x, cross_y, height] = geometry;
        if !seconds.is_finite() || seconds < 0. {
            return Err(invalid(
                asset,
                "spritesheet frame time must be finite nonnegative",
            ));
        }
        if cross_x != 0. || cross_y != 0. {
            return Err(unsupported(asset, "rotated spritesheet frame"));
        }
        let integral = |value: f32| value.is_finite() && value >= 0. && value.fract() == 0.;
        if ![x, y, width, height].into_iter().all(integral) || width < 1. || height < 1. {
            return Err(unsupported(asset, "fractional or empty spritesheet frame"));
        }
        let frame_extent = [width as u32, height as u32];
        rgba_len(frame_extent[0], frame_extent[1], asset, limits)?;
        if *extent.get_or_insert(frame_extent) != frame_extent {
            return Err(unsupported(asset, "spritesheet frames of different sizes"));
        }
        let page_extent = pages
            .get(page)
            .ok_or_else(|| invalid(asset, "spritesheet frame page index"))?;
        let origin = [x as u32, y as u32];
        for axis in 0..2 {
            if u64::from(origin[axis]) + u64::from(frame_extent[axis])
                > u64::from(page_extent[axis])
            {
                return Err(invalid(asset, "spritesheet frame outside its page"));
            }
        }
        frames.push(Frame {
            page,
            origin,
            seconds,
        });
    }
    let extent = extent.ok_or_else(|| invalid(asset, "empty spritesheet"))?;
    Ok((extent, frames))
}

/// Copies one in-bounds rectangle; bounds are validated by `read_frames`.
fn crop(page: &DecodedImage, origin: [u32; 2], extent: [u32; 2]) -> DecodedImage {
    let row = extent[0] as usize * 4;
    let stride = page.width as usize * 4;
    let mut rgba = Vec::with_capacity(row * extent[1] as usize);
    for y in 0..extent[1] as usize {
        let start = (origin[1] as usize + y) * stride + origin[0] as usize * 4;
        rgba.extend_from_slice(&page.rgba[start..start + row]);
    }
    DecodedImage {
        width: extent[0],
        height: extent[1],
        rgba,
    }
}

#[cfg(test)]
#[path = "texture_gif_tests.rs"]
mod tests;
