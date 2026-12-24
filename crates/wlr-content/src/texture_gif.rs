//! Spritesheet (`IsGif`) TEX as timed full-canvas frames for texture slot zero.
//!
//! Upstream binds page `frameNumber` and moves `g_Texture0Translation/Rotation`
//! over it (`CPass::resolveTextureAnimationState`). Here every frame is cropped
//! once and kept compressed (`FrameStore`): BC1–3 as the blocks that cover it,
//! anything else as RGBA8. The renderer shows each in its own canvas, so the
//! shader samples the identity transform. Only axis-aligned integral frames are
//! admitted.

use std::time::Duration;

use super::{
    Header, MipEntry, bc, decode_level, decompress_mip, read_header, read_mip_with_layout, rgba_len,
};
use crate::assets::Reader;
use crate::frame_store::{FrameLayout, FrameStoreBuilder, MAX_FRAMES, crop_rows};
use crate::{
    AnimationRepeat, ContentError, Limits, RawImage, TexelLayout, TextureSampling, invalid,
    unsupported,
};

/// Side of a BC block in pixels.
const BLOCK: u32 = 4;
/// One frame-table record: page index, time and six geometry fields.
const FRAME_RECORD: usize = 32;

/// One validated crop rectangle with its authored display time.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Frame {
    page: usize,
    origin: [u32; 2],
    seconds: f32,
}

/// Layout pages keep after decompression: BC1–3 blocks, or expanded RGBA8.
fn page_texels(header: &Header) -> TexelLayout {
    match bc::Format::from_tex_id(header.format) {
        Some(format) if header.embedded == u32::MAX => format.layout(),
        _ => TexelLayout::Rgba8,
    }
}

/// Smallest layout that holds every frame: whole blocks around a BC frame, which
/// may start inside a block.
fn frame_layout(extent: [u32; 2], frames: &[Frame], texels: TexelLayout) -> FrameLayout {
    if !texels.is_block_compressed() {
        return FrameLayout::rgba(extent);
    }
    FrameLayout {
        extent,
        storage: std::array::from_fn(|axis| {
            let inside = frames.iter().map(|frame| frame.origin[axis] % BLOCK).max();
            (inside.unwrap_or(0) + extent[axis]).next_multiple_of(BLOCK)
        }),
        texels,
    }
}

/// Copies the blocks around one BC frame. Blocks past the page edge, which only
/// another frame's offset needs, stay zero and are never sampled.
fn crop_blocks(
    page: &[u8],
    page_extent: [u32; 2],
    origin: [u32; 2],
    layout: FrameLayout,
) -> Vec<u8> {
    let block = layout.texels.level_bytes([BLOCK; 2]).unwrap_or(0) as usize;
    let page = PageBlocks {
        bytes: page,
        size: page_extent.map(|side| side.div_ceil(BLOCK) as usize),
    };
    let start = origin.map(|side| (side / BLOCK) as usize);
    let size = layout.storage.map(|side| (side / BLOCK) as usize);
    let inside = [0, 1].map(|axis| size[axis].min(page.size[axis] - start[axis]));
    let stride = page.size[0] * block;
    if inside == size {
        return crop_rows(page.bytes, stride, start, size, block);
    }
    let cropped = crop_rows(page.bytes, stride, start, inside, block);
    let mut out = vec![0; size[0] * size[1] * block];
    for (to, from) in out
        .chunks_exact_mut(size[0] * block)
        .zip(cropped.chunks_exact(inside[0] * block))
    {
        to[..from.len()].copy_from_slice(from);
    }
    out
}

struct PageBlocks<'a> {
    bytes: &'a [u8],
    size: [usize; 2],
}

/// Decodes a spritesheet TEX into timed compressed frames.
///
/// Pages and the frame table are validated before any page is decompressed.
/// Pages are decoded one at a time and dropped after their frames are stored;
/// the compressed frames, one expanded frame and the page in work stay within
/// `limits.decoded_bytes`. Zero-duration frames are never shown by upstream's
/// subtraction walk and are dropped; when every duration is zero upstream shows
/// frame zero forever (`fmod(t, 0)` is NaN), so the result is static.
///
/// # Errors
/// Rejects malformed headers/tables/pages, rotated or fractional frames, frames
/// outside their page, budgets, and propagates every checkpoint error.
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
    let (extent, mut shown) = read_frames(&data[reader.pos..], &extents, asset, limits)?;
    if shown.iter().all(|frame| frame.seconds == 0.) {
        shown.truncate(1);
    } else {
        shown.retain(|frame| frame.seconds > 0.);
    }
    let durations = shown
        .iter()
        .map(|frame| {
            Duration::try_from_secs_f32(frame.seconds)
                .map_err(|_| invalid(asset, "spritesheet frame time overflow"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let texels = page_texels(&header);
    let layout = frame_layout(extent, &shown, texels);
    let mut store = FrameStoreBuilder::new(layout, shown.len(), limits.decoded_bytes, asset)?;
    for (index, page) in pages.into_iter().enumerate() {
        if !shown.iter().any(|frame| frame.page == index) {
            continue;
        }
        checkpoint()?;
        store.admit(page.decoded_len)?;
        let mut pixels = decompress_mip(page.payload, page.compression, page.declared_len, asset)?;
        if !texels.is_block_compressed() {
            pixels = decode_level(
                pixels,
                page.extent[0],
                page.extent[1],
                header.format,
                header.flags,
                header.embedded,
                asset,
                limits,
            )?
            .rgba;
        } else if pixels.len() != page.decoded_len {
            return Err(invalid(
                asset,
                "spritesheet page length disagrees with its extent",
            ));
        }
        for (slot, frame) in shown.iter().enumerate() {
            if frame.page != index {
                continue;
            }
            checkpoint()?;
            let (level, offset) = if texels.is_block_compressed() {
                (
                    crop_blocks(&pixels, page.extent, frame.origin, layout),
                    frame.origin.map(|side| side % BLOCK),
                )
            } else {
                (
                    crop_rows(
                        &pixels,
                        page.extent[0] as usize * 4,
                        frame.origin.map(|side| side as usize),
                        extent.map(|side| side as usize),
                        4,
                    ),
                    [0; 2],
                )
            };
            store.set(slot, &level, offset, page.decoded_len)?;
        }
    }
    checkpoint()?;
    let image = store.finish(&durations, AnimationRepeat::Infinite)?;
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
    let texels = page_texels(header);
    let mut pages = Vec::new();
    for _ in 0..header.images {
        let count = reader.u32()?;
        if count == 0 || count > 16 {
            return Err(invalid(asset, "mip count outside 1..16"));
        }
        let first = read_mip_with_layout(reader, header.version, asset, limits, texels)?;
        for _ in 1..count {
            read_mip_with_layout(reader, header.version, asset, limits, texels)?;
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

#[cfg(test)]
#[path = "texture_gif_tests.rs"]
mod tests;
