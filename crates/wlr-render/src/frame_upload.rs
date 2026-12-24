//! The next frame of an animated canvas, expanded on the shared frame pool into
//! an upload buffer before its time (decision `scene/animated-frames-prepared-ahead`).

use std::{
    cell::RefCell,
    sync::{
        Arc, PoisonError, RwLock, TryLockError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use wlr_content::{FrameStore, RawImage, RawImageSource, TexelLayout};
use wlr_cpu::frame_pool;

use super::{Gpu, authored};

/// One buffer is copied by the GPU while the other is filled.
const BUFFERS: usize = 2;

/// Rows of a frame in an upload buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct UploadLayout {
    /// The frame's own layout, or RGBA8 when the GPU cannot sample its blocks.
    pub(super) texels: TexelLayout,
    pub(super) extent: [u32; 2],
}

impl UploadLayout {
    /// Bytes of a row of pixels or blocks, and of the aligned row a copy needs.
    fn row(self) -> (usize, usize) {
        let (tight, _, _) = authored::upload_copy_layout(self.texels, self.extent);
        let aligned = tight.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        (tight as usize, aligned as usize)
    }

    fn bytes(self) -> u64 {
        let (_, rows, _) = authored::upload_copy_layout(self.texels, self.extent);
        self.row().1 as u64 * u64::from(rows)
    }

    /// Bytes every upload buffer of one canvas takes.
    pub(super) fn reservation(self) -> u64 {
        self.bytes() * BUFFERS as u64
    }
}

#[derive(Debug)]
struct Upload {
    buffer: wgpu::Buffer,
    /// Cleared while the GPU may still read the buffer.
    mapped: Arc<AtomicBool>,
}

impl Upload {
    fn new(gpu: &Gpu, layout: UploadLayout) -> Option<Self> {
        let buffer = authored::checked(gpu, || {
            Ok(gpu.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("next-animated-frame"),
                size: layout.bytes(),
                usage: wgpu::BufferUsages::MAP_WRITE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: true,
            }))
        })
        .ok()?;
        Some(Self {
            buffer,
            mapped: Arc::new(AtomicBool::new(true)),
        })
    }

    fn is_mapped(&self) -> bool {
        self.mapped.load(Ordering::Acquire)
    }
}

/// One filling of a mapped buffer with one frame. It owns the buffer, so a job of
/// the pool that comes late finds none instead of one given to another frame, and
/// a worker never frees GPU objects.
#[derive(Debug)]
struct Fill {
    /// Read by those who write chunks; emptied when the buffer is taken back.
    upload: RwLock<Option<Upload>>,
    source: RawImageSource,
    index: usize,
    layout: UploadLayout,
    /// First chunk nobody has begun.
    next: AtomicUsize,
    count: usize,
}

impl Fill {
    /// Expands the next chunk; `false` when none is left.
    fn step(&self) -> bool {
        let RawImage::Animated(frames) = self.source.image() else {
            return false;
        };
        if self.next.load(Ordering::Relaxed) >= self.count {
            return false;
        }
        // Held while writing. A chunk begins only under the lock, so whoever
        // takes the buffer has every begun chunk behind him.
        let upload = self.upload.read().unwrap_or_else(PoisonError::into_inner);
        let Some(upload) = &*upload else {
            return false;
        };
        let chunk = self.next.fetch_add(1, Ordering::Relaxed);
        if chunk >= self.count {
            return false;
        }
        write_chunk(frames, self.index, chunk, self.layout, &upload.buffer);
        true
    }

    /// Expands what a busy pool has not begun, waits for the rest and returns the
    /// whole frame.
    fn finish(&self) -> Option<Upload> {
        while self.step() {}
        self.take()
    }

    /// Begins no further chunk.
    fn cancel(&self) {
        self.next.store(self.count, Ordering::Relaxed);
    }

    /// Takes the buffer back after the chunks being written.
    fn take(&self) -> Option<Upload> {
        self.upload
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// Whether a chunk is being written.
    fn is_busy(&self) -> bool {
        matches!(self.upload.try_write(), Err(TryLockError::WouldBlock))
    }
}

/// Upload buffers of one canvas and the frame prepared in one of them.
#[derive(Debug, Default)]
pub(super) struct FrameUploads {
    /// Buffers without a frame; the GPU may still read some.
    spare: Vec<Upload>,
    /// Cancelled fillings whose last chunks may still be written.
    cancelled: Vec<Arc<Fill>>,
    next: Option<Arc<Fill>>,
    /// Copied by the production being recorded.
    recorded: Option<Upload>,
}

impl Drop for FrameUploads {
    fn drop(&mut self) {
        self.cancel_next();
        for fill in &self.cancelled {
            // Freed here and not by the worker that finishes last.
            drop(fill.take());
        }
    }
}

impl FrameUploads {
    #[cfg(test)]
    pub(super) fn prepared(&self) -> Option<usize> {
        self.next.as_ref().map(|fill| fill.index)
    }

    pub(super) fn buffers(&self) -> usize {
        self.spare.len()
            + self.cancelled.len()
            + usize::from(self.next.is_some())
            + usize::from(self.recorded.is_some())
    }

    /// Waits until every buffer is free or holds its frame.
    #[cfg(test)]
    pub(super) fn settle(&self, gpu: &Gpu) {
        gpu.device
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        let filling =
            |fill: &Arc<Fill>| fill.next.load(Ordering::Relaxed) < fill.count || fill.is_busy();
        while !self.spare.iter().all(Upload::is_mapped)
            || self.next.iter().chain(&self.cancelled).any(filling)
        {
            std::thread::yield_now();
        }
    }

    fn cancel_next(&mut self) {
        if let Some(fill) = self.next.take() {
            fill.cancel();
            self.cancelled.push(fill);
        }
    }

    /// A buffer nobody uses, a new one while there are fewer than [`BUFFERS`].
    fn free_buffer(&mut self, gpu: &Gpu, layout: UploadLayout) -> Option<Upload> {
        let Self {
            spare, cancelled, ..
        } = self;
        cancelled.retain(|fill| {
            let busy = fill.is_busy();
            if !busy {
                spare.extend(fill.take());
            }
            busy
        });
        match self.spare.iter().position(Upload::is_mapped) {
            Some(position) => Some(self.spare.swap_remove(position)),
            None if self.buffers() < BUFFERS => Upload::new(gpu, layout),
            None => None,
        }
    }

    /// Records the copy of frame `index` into `texture` if it was prepared.
    pub(super) fn copy(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        index: usize,
        layout: UploadLayout,
        texture: &wgpu::Texture,
    ) -> bool {
        let prepared = self.next.take_if(|fill| fill.index == index);
        let Some(upload) = prepared.and_then(|fill| fill.finish()) else {
            self.cancel_next();
            return false;
        };
        upload.mapped.store(false, Ordering::Release);
        upload.buffer.unmap();
        let (_, rows, size) = authored::upload_copy_layout(layout.texels, layout.extent);
        encoder.copy_buffer_to_texture(
            wgpu::TexelCopyBufferInfo {
                buffer: &upload.buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(layout.row().1 as u32),
                    rows_per_image: Some(rows),
                },
            },
            texture.as_image_copy(),
            size,
        );
        self.spare.extend(self.recorded.replace(upload));
        true
    }

    /// Takes back the buffer of the submitted production once the GPU is done.
    pub(super) fn submitted(&mut self, gpu: &Gpu) {
        let Some(upload) = self.recorded.take() else {
            return;
        };
        let mapped = Arc::clone(&upload.mapped);
        gpu.queue.map_write(upload.buffer.slice(..), move |result| {
            if result.is_ok() {
                mapped.store(true, Ordering::Release);
            }
        });
        self.spare.push(upload);
    }

    /// Hands frame `index` to the pool unless it is prepared already. Without a
    /// free buffer or a pool the frame is expanded when it is shown.
    pub(super) fn prepare(
        &mut self,
        gpu: &Gpu,
        source: &RawImageSource,
        index: usize,
        layout: UploadLayout,
    ) {
        if self.next.as_ref().is_some_and(|fill| fill.index == index) {
            return;
        }
        let RawImage::Animated(frames) = source.image() else {
            return;
        };
        let Some(pool) = frame_pool::shared(frame_pool::THREADS) else {
            return;
        };
        self.cancel_next();
        let Some(upload) = self.free_buffer(gpu, layout) else {
            return;
        };
        let count = frames.chunk_count(index);
        let fill = Arc::new(Fill {
            upload: RwLock::new(Some(upload)),
            source: source.clone(),
            index,
            layout,
            next: AtomicUsize::new(0),
            count,
        });
        // One job per chunk: a worker returns to the work of the current frame
        // after each.
        for _ in 0..count {
            let fill = Arc::clone(&fill);
            pool.spawn(move || {
                fill.step();
            });
        }
        self.next = Some(fill);
    }
}

thread_local! {
    /// Mapped memory may be uncached, and LZ4 reads back what it has written.
    static CHUNK: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Writes one chunk of a frame into a mapped buffer in aligned rows.
fn write_chunk(
    frames: &FrameStore,
    index: usize,
    chunk: usize,
    layout: UploadLayout,
    buffer: &wgpu::Buffer,
) {
    let row = layout.row();
    CHUNK.with_borrow_mut(|scratch| {
        frames.expand_chunk(index, chunk, scratch);
        if layout.texels == frames.texels() {
            write_rows(scratch, chunk * frames.chunk_bytes() / row.0, row, buffer);
        } else {
            let (first, rgba) = frames.chunk_rgba(index, chunk, scratch);
            write_rows(&rgba, first, row, buffer);
        }
    });
}

/// Writes whole tightly packed rows from row `first` on.
fn write_rows(bytes: &[u8], first: usize, (tight, aligned): (usize, usize), buffer: &wgpu::Buffer) {
    let start = first * aligned;
    let end = start + bytes.len() / tight * aligned;
    if start == end {
        return;
    }
    let mut view = buffer
        .get_mapped_range_mut(start as u64..end as u64)
        .expect("a buffer being filled is mapped and its rows have one writer");
    if tight == aligned {
        view.copy_from_slice(bytes);
        return;
    }
    for (row, bytes) in bytes.chunks_exact(tight).enumerate() {
        let at = row * aligned;
        view.slice(at..at + tight).copy_from_slice(bytes);
    }
}
