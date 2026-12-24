//! Compressed frames of an animated texture; only the shown one is expanded.

use std::{
    num::NonZeroU32,
    sync::{
        OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use crate::{ContentError, DecodedImage, RawImage, TexelLayout, invalid};

/// Most frames an animation keeps; the renderer profile relies on it.
pub(crate) const MAX_FRAMES: usize = 512;
/// Longest admitted cycle.
pub(crate) const MAX_CYCLE: Duration = Duration::from_secs(86_400);
/// Stored bytes of a frame are compressed in independent chunks of whole rows
/// that take at most this many raw bytes (or one longer row), so a large frame
/// can be expanded by several threads.
const CHUNK_BYTES: usize = 1 << 20;

/// Number of complete animation playthroughs, followed by the final frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AnimationRepeat {
    /// Restart after every cycle.
    Infinite,
    /// Play this many complete cycles, then retain the final frame.
    Finite(NonZeroU32),
}

/// Pixel layout shared by every frame of a store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FrameLayout {
    /// Shown canvas.
    pub extent: [u32; 2],
    /// Stored level: the canvas, or the whole 4×4 blocks that cover it.
    pub storage: [u32; 2],
    pub texels: TexelLayout,
}

impl FrameLayout {
    pub(crate) fn rgba(extent: [u32; 2]) -> Self {
        Self {
            extent,
            storage: extent,
            texels: TexelLayout::Rgba8,
        }
    }

    /// Raw bytes of one stored frame.
    fn bytes(self, asset: &str) -> Result<usize, ContentError> {
        self.texels
            .level_bytes(self.storage)
            .and_then(|bytes| usize::try_from(bytes).ok())
            .filter(|&bytes| bytes > 0 && bytes <= isize::MAX as usize)
            .ok_or_else(|| invalid(asset, "animation canvas size"))
    }

    /// Raw bytes of a chunk: whole rows.
    fn chunk_bytes(self, asset: &str) -> Result<usize, ContentError> {
        let row = Self {
            storage: [self.storage[0], 1],
            ..self
        }
        .bytes(asset)?;
        Ok((CHUNK_BYTES / row).max(1) * row)
    }

    /// The canvas at `offset` of a stored level as RGBA8.
    fn canvas(self, level: &[u8], offset: [u32; 2]) -> DecodedImage {
        let Self {
            extent,
            storage,
            texels,
        } = self;
        let rgba = texels
            .rgba_level(storage, level)
            .expect("a stored level has the size of its layout");
        let rgba = if extent == storage {
            rgba.into_owned()
        } else {
            crop_rows(
                &rgba,
                storage[0] as usize * 4,
                offset.map(|side| side as usize),
                extent.map(|side| side as usize),
                4,
            )
        };
        DecodedImage {
            width: extent[0],
            height: extent[1],
            rgba,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct StoredLevel {
    chunks: Vec<Box<[u8]>>,
    /// Canvas origin inside the level.
    offset: [u32; 2],
}

#[derive(Debug, PartialEq, Eq)]
struct StoredFrame {
    level: StoredLevel,
    /// Exclusive end inside the cycle.
    end: Duration,
}

/// Immutable frames of one animation, at least two: BC1–3 as stored blocks, anything else as
/// RGBA8, compressed with LZ4 (decision `scene/animated-frames-compressed`).
#[derive(Debug, PartialEq, Eq)]
pub struct FrameStore {
    layout: FrameLayout,
    frames: Vec<StoredFrame>,
    repeat: AnimationRepeat,
    cycle: Duration,
    frame_bytes: usize,
    chunk_bytes: usize,
    stored_bytes: usize,
}

impl FrameStore {
    /// Returns the canvas extent shared by every frame.
    pub fn extent(&self) -> [u32; 2] {
        self.layout.extent
    }

    /// Returns the extent of the stored level [`Self::expand`] writes.
    pub fn storage(&self) -> [u32; 2] {
        self.layout.storage
    }

    /// Returns the layout of the bytes [`Self::expand`] writes.
    pub fn texels(&self) -> TexelLayout {
        self.layout.texels
    }

    /// Returns the canvas origin inside the stored level of a frame.
    ///
    /// # Panics
    /// If `index` is outside [`Self::frame_count`].
    pub fn offset(&self, index: usize) -> [u32; 2] {
        self.frames[index].level.offset
    }

    /// Returns the number of frames.
    pub fn frame_count(&self) -> usize {
        self.frames.len()
    }

    /// Returns the bytes playing holds: every compressed frame and one expanded.
    pub fn retained_bytes(&self) -> usize {
        self.stored_bytes + self.frame_bytes
    }

    /// Returns the exact duration of one complete cycle.
    pub fn cycle_duration(&self) -> Duration {
        self.cycle
    }

    /// Returns the retained playthrough policy.
    pub fn repeat(&self) -> AnimationRepeat {
        self.repeat
    }

    /// Selects a frame using the host's active, pause-aware clock.
    ///
    /// Exact endpoints select the following frame; an infinite cycle boundary
    /// selects frame zero. Backward samples require no mutable playback state.
    pub fn frame_index(&self, active_time: Duration) -> usize {
        let cycle = self.cycle.as_nanos();
        let time = active_time.as_nanos();
        if let AnimationRepeat::Finite(count) = self.repeat {
            // Both factors are bounded during construction (one day/u32 cycles).
            if time / cycle >= u128::from(count.get()) {
                return self.frames.len() - 1;
            }
        }
        let position = time % cycle;
        self.frames
            .partition_point(|frame| frame.end.as_nanos() <= position)
    }

    /// Replaces `buffer` with the stored level of a frame, reusing its memory.
    ///
    /// # Panics
    /// If `index` is outside [`Self::frame_count`].
    pub fn expand(&self, index: usize, buffer: &mut Vec<u8>) {
        buffer.resize(self.frame_bytes, 0);
        let chunks = &self.frames[index].level.chunks;
        for (raw, stored) in buffer.chunks_mut(self.chunk_bytes).zip(chunks) {
            expand(stored, raw);
        }
    }

    /// Returns the raw bytes of one stored level.
    pub fn frame_bytes(&self) -> usize {
        self.frame_bytes
    }

    /// Returns the raw bytes of every chunk of a frame but the shorter last one.
    /// They are whole rows of pixels or blocks.
    pub fn chunk_bytes(&self) -> usize {
        self.chunk_bytes
    }

    /// Returns the number of independent chunks of a frame.
    ///
    /// # Panics
    /// If `index` is outside [`Self::frame_count`].
    pub fn chunk_count(&self, index: usize) -> usize {
        self.frames[index].level.chunks.len()
    }

    /// Replaces `buffer` with the bytes of a level from chunk number `chunk`.
    ///
    /// # Panics
    /// If the frame or the chunk does not exist.
    pub fn expand_chunk(&self, index: usize, chunk: usize, buffer: &mut Vec<u8>) {
        let stored = &self.frames[index].level.chunks[chunk];
        let rest = self.frame_bytes - chunk * self.chunk_bytes;
        buffer.resize(rest.min(self.chunk_bytes), 0);
        expand(stored, buffer);
    }

    /// Converts what [`Self::expand_chunk`] wrote to RGBA8: the first canvas row
    /// the chunk covers and those rows. A stored row outside the canvas is left out.
    ///
    /// # Panics
    /// If `level` is not the bytes of that chunk.
    pub fn chunk_rgba(&self, index: usize, chunk: usize, level: &[u8]) -> (usize, Vec<u8>) {
        let FrameLayout {
            extent,
            storage,
            texels,
        } = self.layout;
        let [left, top] = self.offset(index).map(|side| side as usize);
        let rows = |bytes: usize| bytes * storage[1] as usize / self.frame_bytes;
        let first = rows(chunk * self.chunk_bytes);
        let height = rows(level.len());
        let rgba = texels
            .rgba_level([storage[0], height as u32], level)
            .expect("a chunk is whole rows of a stored level");
        let from = first.max(top);
        let to = (first + height).min(top + extent[1] as usize).max(from);
        let canvas = crop_rows(
            &rgba,
            storage[0] as usize * 4,
            [left, from - first],
            [extent[0] as usize, to - from],
            4,
        );
        (from - top, canvas)
    }

    /// Selects the frame shown after the one active at `active_time`; `None`
    /// when the picture no longer changes.
    pub fn following(&self, active_time: Duration) -> Option<usize> {
        let index = self.frame_index(active_time);
        let into_cycle = active_time.as_nanos() % self.cycle.as_nanos();
        // Both fit u64 nanoseconds: a cycle is at most one day.
        let left = self.frames[index].end.as_nanos().checked_sub(into_cycle)?;
        let change = active_time.checked_add(Duration::from_nanos(u64::try_from(left).ok()?))?;
        Some(self.frame_index(change)).filter(|&next| next != index)
    }

    /// Returns the canvas of a frame as RGBA8.
    ///
    /// # Panics
    /// If `index` is outside [`Self::frame_count`].
    pub fn rgba(&self, index: usize) -> DecodedImage {
        let mut level = Vec::new();
        self.expand(index, &mut level);
        self.layout.canvas(&level, self.offset(index))
    }
}

fn fill<T>(slot: &OnceLock<T>, value: T, asset: &str) -> Result<(), ContentError> {
    slot.set(value)
        .map_err(|_| invalid(asset, "animation frame decoded twice"))
}

fn expand(stored: &[u8], raw: &mut [u8]) {
    let written = lz4_flex::block::decompress_into(stored, raw);
    assert_eq!(written.ok(), Some(raw.len()), "a chunk this store made");
}

/// Copies `size` cells of `cell` bytes at `origin` out of rows of `stride` bytes.
pub(crate) fn crop_rows(
    bytes: &[u8],
    stride: usize,
    origin: [usize; 2],
    size: [usize; 2],
    cell: usize,
) -> Vec<u8> {
    let row = size[0] * cell;
    let mut out = Vec::with_capacity(row * size[1]);
    for y in origin[1]..origin[1] + size[1] {
        let start = y * stride + origin[0] * cell;
        out.extend_from_slice(&bytes[start..start + row]);
    }
    out
}

/// A frame ready to be kept by its [`FrameStoreBuilder`].
pub(crate) enum PackedFrame {
    Still(DecodedImage),
    Level(StoredLevel),
}

/// Collects decoded frames in any order and from any thread while their size
/// stays in budget. A single frame is a still picture, so it is kept as one from the start.
pub(crate) struct FrameStoreBuilder<'a> {
    layout: FrameLayout,
    frame_bytes: usize,
    levels: Vec<OnceLock<StoredLevel>>,
    stored_bytes: AtomicUsize,
    still: OnceLock<DecodedImage>,
    limit: usize,
    asset: &'a str,
}

impl<'a> FrameStoreBuilder<'a> {
    /// `limit` bounds the retained bytes together with what the caller holds
    /// meanwhile.
    pub(crate) fn new(
        layout: FrameLayout,
        count: usize,
        limit: usize,
        asset: &'a str,
    ) -> Result<Self, ContentError> {
        if !(1..=MAX_FRAMES).contains(&count) {
            return Err(invalid(asset, "animation frame count outside 1..512"));
        }
        let shown = if count == 1 {
            FrameLayout::rgba(layout.extent)
        } else {
            layout
        };
        Ok(Self {
            layout,
            frame_bytes: shown.bytes(asset)?,
            levels: vec![OnceLock::new(); count],
            stored_bytes: AtomicUsize::new(0),
            still: OnceLock::new(),
            limit,
            asset,
        })
    }

    /// Refuses `held` bytes of the caller that do not fit beside the frames.
    pub(crate) fn admit(&self, held: usize) -> Result<(), ContentError> {
        let retained = self.stored_bytes.load(Ordering::Relaxed) + self.frame_bytes;
        if retained
            .checked_add(held)
            .is_none_or(|total| total > self.limit)
        {
            return Err(invalid(
                self.asset,
                format!(
                    "animation exceeds decoded byte limit (compressed frames and one expanded: {retained}, decoding: {held}, cap: {})",
                    self.limit
                ),
            ));
        }
        Ok(())
    }

    /// Whether `frames` more frames fit beside `held` bytes of the caller,
    /// however badly they compress.
    pub(crate) fn fits(&self, frames: usize, held: usize) -> bool {
        let sizes = (self.level_bytes(), self.layout.chunk_bytes(self.asset));
        let (Ok(level), Ok(chunk)) = sizes else {
            return false;
        };
        let bound = lz4_flex::block::get_maximum_output_size;
        let largest = level / chunk * bound(chunk) + bound(level % chunk);
        let stored = self.stored_bytes.load(Ordering::Relaxed);
        largest
            .checked_mul(frames)
            .and_then(|bytes| bytes.checked_add(stored))
            .and_then(|bytes| bytes.checked_add(self.frame_bytes))
            .and_then(|bytes| bytes.checked_add(held))
            .is_some_and(|bytes| bytes <= self.limit)
    }

    #[cfg(test)]
    pub(crate) fn stored_bytes(&self) -> usize {
        self.stored_bytes.load(Ordering::Relaxed)
    }

    /// Raw bytes of one frame, for a caller that counts what it holds.
    pub(crate) fn level_bytes(&self) -> Result<usize, ContentError> {
        self.layout.bytes(self.asset)
    }

    /// Stores one frame; `held` are the bytes the caller keeps at this moment.
    pub(crate) fn set(
        &self,
        index: usize,
        level: &[u8],
        offset: [u32; 2],
        held: usize,
    ) -> Result<(), ContentError> {
        self.put(index, self.pack(level, offset)?, held)
    }

    /// Prepares one frame on any thread, without counting it yet.
    pub(crate) fn pack(&self, level: &[u8], offset: [u32; 2]) -> Result<PackedFrame, ContentError> {
        let FrameLayout {
            extent, storage, ..
        } = self.layout;
        let inside = (0..2).all(|axis| {
            offset[axis]
                .checked_add(extent[axis])
                .is_some_and(|end| end <= storage[axis])
        });
        if level.len() != self.level_bytes()? || !inside {
            return Err(invalid(self.asset, "animation frame disagrees with canvas"));
        }
        if self.levels.len() == 1 {
            return Ok(PackedFrame::Still(self.layout.canvas(level, offset)));
        }
        let chunk_bytes = self.layout.chunk_bytes(self.asset)?;
        let mut chunks = Vec::with_capacity(level.len().div_ceil(chunk_bytes));
        let largest = chunk_bytes.min(level.len());
        let mut scratch = vec![0; lz4_flex::block::get_maximum_output_size(largest)];
        for raw in level.chunks(chunk_bytes) {
            let length = lz4_flex::block::compress_into(raw, &mut scratch)
                .map_err(|error| invalid(self.asset, format!("frame compression: {error}")))?;
            chunks.push(Box::from(&scratch[..length]));
        }
        Ok(PackedFrame::Level(StoredLevel { chunks, offset }))
    }

    /// Counts and keeps a prepared frame; `held` are the bytes all callers keep
    /// at this moment. Threads that share a budget must take `held` and call this
    /// under one lock.
    pub(crate) fn put(
        &self,
        index: usize,
        frame: PackedFrame,
        held: usize,
    ) -> Result<(), ContentError> {
        match frame {
            PackedFrame::Still(image) => {
                self.admit(held)?;
                fill(&self.still, image, self.asset)
            }
            PackedFrame::Level(level) => {
                let bytes: usize = level.chunks.iter().map(|chunk| chunk.len()).sum();
                self.stored_bytes.fetch_add(bytes, Ordering::Relaxed);
                self.admit(held)?;
                fill(&self.levels[index], level, self.asset)
            }
        }
    }

    /// Returns the still picture of a single frame, or the animation. Its
    /// durations must be positive and the cycle at most one day.
    pub(crate) fn finish(
        self,
        durations: &[Duration],
        repeat: AnimationRepeat,
    ) -> Result<RawImage, ContentError> {
        let missing = || invalid(self.asset, "animation frame was not decoded");
        if self.levels.len() == 1 {
            let still = self.still.into_inner();
            return still.map(RawImage::Static).ok_or_else(missing);
        }
        if durations.len() != self.levels.len() {
            return Err(invalid(self.asset, "animation frame count disagrees"));
        }
        let mut cycle = Duration::ZERO;
        let mut frames = Vec::with_capacity(durations.len());
        for (level, &duration) in self.levels.into_iter().zip(durations) {
            let level = level.into_inner().ok_or_else(missing)?;
            if duration.is_zero() {
                return Err(invalid(
                    self.asset,
                    "animation frame duration must be positive",
                ));
            }
            cycle = cycle
                .checked_add(duration)
                .filter(|end| *end <= MAX_CYCLE)
                .ok_or_else(|| invalid(self.asset, "animation cycle exceeds one day"))?;
            frames.push(StoredFrame { level, end: cycle });
        }
        Ok(RawImage::Animated(FrameStore {
            chunk_bytes: self.layout.chunk_bytes(self.asset)?,
            layout: self.layout,
            frames,
            repeat,
            cycle,
            frame_bytes: self.frame_bytes,
            stored_bytes: self.stored_bytes.into_inner(),
        }))
    }
}

#[cfg(test)]
#[path = "frame_store_tests.rs"]
mod tests;
