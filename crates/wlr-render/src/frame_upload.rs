//! The next frame of an animated canvas, expanded on the shared frame pool into
//! an upload buffer before its time (decision `scene/animated-frames-prepared-ahead`).

use std::{
    cell::RefCell,
    sync::{Arc, Condvar, Mutex, MutexGuard},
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// The GPU may still read the buffer.
    Unmapped,
    Mapped,
    /// Waiting for a worker of the pool.
    Queued,
    Filling,
    Filled,
}

#[derive(Debug)]
struct Upload {
    buffer: wgpu::Buffer,
    phase: Mutex<Phase>,
    filled: Condvar,
}

impl Upload {
    fn new(gpu: &Gpu, layout: UploadLayout) -> Option<Arc<Self>> {
        let buffer = authored::checked(gpu, || {
            Ok(gpu.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("next-animated-frame"),
                size: layout.bytes(),
                usage: wgpu::BufferUsages::MAP_WRITE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: true,
            }))
        })
        .ok()?;
        Some(Arc::new(Self {
            buffer,
            phase: Mutex::new(Phase::Mapped),
            filled: Condvar::new(),
        }))
    }

    fn phase(&self) -> MutexGuard<'_, Phase> {
        self.phase
            .lock()
            .expect("changing a phase cannot panic while holding the lock")
    }

    /// The pool's side: fills the buffer unless the frame was needed earlier.
    fn fill(&self, frames: &FrameStore, index: usize, layout: UploadLayout) {
        {
            let mut phase = self.phase();
            if *phase != Phase::Queued {
                return;
            }
            *phase = Phase::Filling;
        }
        write_frame(frames, index, layout, &self.buffer);
        *self.phase() = Phase::Filled;
        self.filled.notify_all();
    }

    /// Whether the buffer holds its frame. A frame no worker has started is
    /// taken back: expanding it here is faster than waiting for a busy pool.
    fn finish(&self) -> bool {
        let mut phase = self.phase();
        if *phase == Phase::Queued {
            *phase = Phase::Mapped;
        }
        while *phase == Phase::Filling {
            phase = self
                .filled
                .wait(phase)
                .expect("changing a phase cannot panic while holding the lock");
        }
        *phase == Phase::Filled
    }
}

/// Upload buffers of one canvas and the frame prepared in one of them.
#[derive(Debug, Default)]
pub(super) struct FrameUploads {
    /// Buffers without a wanted frame; some are still read by the GPU or filled.
    spare: Vec<Arc<Upload>>,
    next: Option<(usize, Arc<Upload>)>,
    /// Copied by the production being recorded.
    recorded: Option<Arc<Upload>>,
}

impl FrameUploads {
    #[cfg(test)]
    pub(super) fn prepared(&self) -> Option<usize> {
        self.next.as_ref().map(|(index, _)| *index)
    }

    /// Waits until every buffer is free or holds its frame.
    #[cfg(test)]
    pub(super) fn settle(&self, gpu: &Gpu) {
        gpu.device
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        let next = self.next.iter().map(|(_, upload)| upload);
        for upload in self.spare.iter().chain(next) {
            while matches!(*upload.phase(), Phase::Queued | Phase::Filling) {
                std::thread::yield_now();
            }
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
        let Some((prepared, upload)) = self.next.take() else {
            return false;
        };
        if prepared != index || !upload.finish() {
            self.spare.push(upload);
            return false;
        }
        *upload.phase() = Phase::Unmapped;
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
        let mapped = Arc::clone(&upload);
        gpu.queue.map_write(upload.buffer.slice(..), move |result| {
            if result.is_ok() {
                *mapped.phase() = Phase::Mapped;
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
        if self.next.as_ref().is_some_and(|(next, _)| *next == index) {
            return;
        }
        let Some(pool) = frame_pool::shared(frame_pool::THREADS) else {
            return;
        };
        if let Some((_, upload)) = self.next.take() {
            let mut phase = upload.phase();
            if *phase == Phase::Queued {
                *phase = Phase::Mapped;
            }
            drop(phase);
            self.spare.push(upload);
        }
        let free = self
            .spare
            .iter()
            .position(|upload| matches!(*upload.phase(), Phase::Mapped | Phase::Filled));
        let upload = match free {
            Some(position) => self.spare.swap_remove(position),
            None if self.spare.len() < BUFFERS => match Upload::new(gpu, layout) {
                Some(upload) => upload,
                None => return,
            },
            None => return,
        };
        *upload.phase() = Phase::Queued;
        let (job, source) = (Arc::clone(&upload), source.clone());
        pool.spawn(move || {
            if let RawImage::Animated(frames) = source.image() {
                job.fill(frames, index, layout);
            }
        });
        self.next = Some((index, upload));
    }
}

thread_local! {
    /// Mapped memory may be uncached, and LZ4 reads back what it has written.
    static CHUNK: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Writes a frame into a mapped buffer in aligned rows, its chunks on every free
/// worker of the pool.
fn write_frame(frames: &FrameStore, index: usize, layout: UploadLayout, buffer: &wgpu::Buffer) {
    let row = layout.row();
    if layout.texels != frames.texels() {
        write_rows(&frames.rgba(index).rgba, 0, row, buffer);
        return;
    }
    let chunk_rows = frames.chunk_bytes() / row.0;
    frame_pool::split((0..frames.chunk_count(index)).collect(), |chunk| {
        CHUNK.with_borrow_mut(|scratch| {
            frames.expand_chunk(index, chunk, scratch);
            write_rows(scratch, chunk * chunk_rows, row, buffer);
        });
    });
}

/// Writes whole tightly packed rows from row `first` on.
fn write_rows(bytes: &[u8], first: usize, (tight, aligned): (usize, usize), buffer: &wgpu::Buffer) {
    let start = first * aligned;
    let end = start + bytes.len() / tight * aligned;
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
