//! Spritesheet (`IsGif`) TEX as timed full-canvas frames for texture slot zero.
//!
//! Upstream binds page `frameNumber` and moves `g_Texture0Translation/Rotation`
//! over it (`CPass::resolveTextureAnimationState`). Here every frame is cropped
//! once and kept compressed (`FrameStore`): BC1–3 as the blocks that cover it,
//! anything else as RGBA8. The renderer shows each in its own canvas, so the
//! shader samples the identity transform. Only axis-aligned integral frames are
//! admitted.

use std::{
    collections::VecDeque,
    sync::{Condvar, Mutex, MutexGuard, OnceLock},
    time::Duration,
};

use wlr_cpu::frame_pool::{self, FramePool};

use super::{
    Header, MipEntry, bc, decode_level, decompress_mip, read_header, read_mip_with_layout, rgba_len,
};
use crate::assets::Reader;
use crate::frame_store::{FrameLayout, FrameStoreBuilder, MAX_FRAMES, PackedFrame, crop_rows};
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

/// One job of a round: the next page, or a shown frame of the current one.
enum Part<'page, 'source> {
    Page(&'page MipEntry<'source>),
    Frame(usize, &'page Frame),
}

enum Begin {
    Page,
    Frame,
}

/// What the jobs of one page hold. A page and one of its frames are always
/// needed. Anything else begins only if everything that must be stored while it
/// takes memory fits beside it even if nothing compresses: for one more frame the
/// frames in work, for the next page every frame of this one that is not stored
/// yet. So a sheet that fits when it is read in turn is never refused.
struct Round<'store, 'asset> {
    store: &'store FrameStoreBuilder<'asset>,
    page_bytes: usize,
    level_bytes: usize,
    workers: usize,
    work: Mutex<Work>,
    /// A frame in work was stored.
    stored: Condvar,
}

#[derive(Default)]
struct Work {
    frames: usize,
    /// Bytes of the next page once it is begun.
    ahead: usize,
    /// Any refusal of a page will do; the texture is refused.
    refused: Option<ContentError>,
    /// A job panicked. No other begins, and the pool passes the panic on.
    panicked: bool,
}

/// A frame in work. It ends in one step whatever happens to it, because the
/// caller waits for that: with its bytes stored, or by a panic with nothing.
struct InWork<'round, 'store, 'asset> {
    round: &'round Round<'store, 'asset>,
    slot: usize,
    /// The compressed frame, or why there is none.
    packed: Option<Result<PackedFrame, ContentError>>,
}

impl InWork<'_, '_, '_> {
    /// Compresses the frame, which needs no budget, and ends it.
    fn store(mut self, level: &[u8], offset: [u32; 2]) {
        self.packed = Some(self.round.store.pack(level, offset));
    }
}

impl Drop for InWork<'_, '_, '_> {
    /// Counting the bytes, giving back the buffer and the check are one step: a
    /// sum read before the compression would still charge for frames that ended
    /// meanwhile, whose room others have taken.
    fn drop(&mut self) {
        let Self { round, slot, .. } = *self;
        let mut work = round.work();
        let result = match self.packed.take() {
            Some(packed) => {
                packed.and_then(|frame| round.store.put(slot, frame, round.held(&work)))
            }
            None => {
                work.panicked = true;
                Ok(())
            }
        };
        work.frames -= 1;
        if let Err(error) = result {
            work.refused = Some(error);
        }
        round.stored.notify_one();
    }
}

impl Round<'_, '_> {
    fn work(&self) -> MutexGuard<'_, Work> {
        self.work.lock().expect("counting work cannot panic")
    }

    fn held(&self, work: &Work) -> usize {
        self.page_bytes + work.ahead + work.frames * self.level_bytes
    }

    /// What may begin now, with `left` frames not begun and `page` bytes of the
    /// next page if it is still to come.
    fn begins(&self, work: &Work, left: usize, page: Option<usize>) -> Option<Begin> {
        if let Some(page) = page {
            let one = if work.frames == 0 {
                self.level_bytes
            } else {
                0
            };
            let held = self.held(work) + one + page;
            if self.store.fits(work.frames + left, held) {
                return Some(Begin::Page);
            }
        }
        let another = work.frames < self.workers
            && self
                .store
                .fits(work.frames + 1, self.held(work) + self.level_bytes);
        (left > 0 && (work.frames == 0 || another)).then_some(Begin::Frame)
    }

    /// Takes the next job, waiting for a frame in work if nothing may begin yet.
    fn next<'page, 'source>(
        &self,
        frames: &mut VecDeque<(usize, &'page Frame)>,
        page: &mut Option<&'page MipEntry<'source>>,
    ) -> Option<Part<'page, 'source>> {
        let mut work = self.work();
        while work.refused.is_none() && !work.panicked {
            let page_bytes = page.map(|page| page.decoded_len);
            match self.begins(&work, frames.len(), page_bytes) {
                Some(Begin::Page) => {
                    let next = page.take()?;
                    work.ahead = next.decoded_len;
                    return Some(Part::Page(next));
                }
                Some(Begin::Frame) => {
                    let (slot, frame) = frames.pop_front()?;
                    work.frames += 1;
                    return Some(Part::Frame(slot, frame));
                }
                None if frames.is_empty() => return None,
                None => {
                    work = self.stored.wait(work).expect("counting work cannot panic");
                }
            }
        }
        None
    }

    fn in_work(&self, slot: usize) -> InWork<'_, '_, '_> {
        InWork {
            round: self,
            slot,
            packed: None,
        }
    }
}

/// Expands a page into the layout its frames are cropped from.
fn page_pixels(
    page: &MipEntry<'_>,
    header: &Header,
    texels: TexelLayout,
    asset: &str,
    limits: Limits,
) -> Result<Vec<u8>, ContentError> {
    let pixels = decompress_mip(page.payload, page.compression, page.declared_len, asset)?;
    if !texels.is_block_compressed() {
        let [width, height] = page.extent;
        let (format, flags, embedded) = (header.format, header.flags, header.embedded);
        return decode_level(
            pixels, width, height, format, flags, embedded, asset, limits,
        )
        .map(|image| image.rgba);
    }
    if pixels.len() != page.decoded_len {
        return Err(invalid(
            asset,
            "spritesheet page length disagrees with its extent",
        ));
    }
    Ok(pixels)
}

/// Copies one frame out of its page: its level and the canvas origin inside it.
fn crop(
    page: &[u8],
    page_extent: [u32; 2],
    origin: [u32; 2],
    layout: FrameLayout,
) -> (Vec<u8>, [u32; 2]) {
    if layout.texels.is_block_compressed() {
        let level = crop_blocks(page, page_extent, origin, layout);
        return (level, origin.map(|side| side % BLOCK));
    }
    let level = crop_rows(
        page,
        page_extent[0] as usize * 4,
        origin.map(|side| side as usize),
        layout.extent.map(|side| side as usize),
        4,
    );
    (level, [0; 2])
}

/// Decodes a spritesheet TEX into timed compressed frames.
///
/// Pages and the frame table are validated before any page is decompressed.
/// The frames of a page are stored by the shared frame pool while the next page
/// is expanded, as far as `limits.decoded_bytes` allows (see [`Round`]). Zero-duration frames are never shown by upstream's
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
    let pool = frame_pool::shared(frame_pool::THREADS);
    decode_on(pool, data, asset, limits, checkpoint)
}

/// [`decode_animated_texture`] on the workers of `pool`, or in turn without one.
fn decode_on(
    pool: Option<&FramePool>,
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
    let store = FrameStoreBuilder::new(layout, shown.len(), limits.decoded_bytes, asset)?;
    let shown_on = |index: usize| {
        let frames = shown.iter().enumerate();
        frames.filter(move |(_, frame)| frame.page == index)
    };
    let mut pages = pages
        .iter()
        .enumerate()
        .filter(|(index, _)| shown_on(*index).next().is_some())
        .peekable();
    let workers = pool.map_or(1, FramePool::current_num_threads);
    let level_bytes = store.level_bytes()?;
    let mut ahead = None;
    while let Some((index, page)) = pages.next() {
        checkpoint()?;
        let held = page.decoded_len + level_bytes;
        store.admit(held)?;
        let pixels = match ahead.take() {
            Some(pixels) => pixels,
            None => page_pixels(page, &header, texels, asset, limits),
        }?;
        checkpoint()?;
        // A page is one LZ4 stream, so the next one is expanded while the frames
        // of this one are compressed. An embedded image stays on this thread,
        // which knows the store of decoded pictures.
        let mut next = pages
            .peek()
            .map(|(_, next)| *next)
            .filter(|_| pool.is_some() && header.embedded == u32::MAX);
        let mut frames = shown_on(index).collect();
        let round = Round {
            store: &store,
            page_bytes: page.decoded_len,
            level_bytes,
            workers,
            work: Mutex::default(),
            stored: Condvar::new(),
        };
        let expanded = OnceLock::new();
        let parts = std::iter::from_fn(|| round.next(&mut frames, &mut next));
        let process = |part: Part<'_, '_>| match part {
            Part::Page(next) => {
                let pixels = page_pixels(next, &header, texels, asset, limits);
                assert!(
                    expanded.set(pixels).is_ok(),
                    "one part expands the next page"
                );
            }
            Part::Frame(slot, frame) => {
                let in_work = round.in_work(slot);
                let (level, offset) = crop(&pixels, page.extent, frame.origin, layout);
                in_work.store(&level, offset);
            }
        };
        match pool {
            Some(pool) => pool.run(parts, process),
            None => parts.for_each(process),
        }
        if let Some(error) = round.work.into_inner().ok().and_then(|work| work.refused) {
            return Err(error);
        }
        ahead = expanded.into_inner();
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
