//! A rendered picture on its way from the GPU to memory. The copy is submitted
//! at once; waiting for it needs neither the renderer nor its thread.
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use crate::{Gpu, RenderError, capture_is_bgra};

/// Longest wait for the GPU to finish a copy.
const COPY_LIMIT: Duration = Duration::from_secs(20);
/// How often a waiting thread asks the device whether the copy is done.
const COPY_POLL: Duration = Duration::from_millis(2);

/// A submitted copy of a texture into a buffer of its own: the texture may be
/// drawn over or dropped after [`Self::submit`].
#[derive(Debug)]
pub struct FrameReadback {
    buffer: wgpu::Buffer,
    size: [u32; 2],
    stride: u32,
    bgra: bool,
}

impl FrameReadback {
    /// GPU bytes a picture of `size` takes: its texture and the copy.
    pub fn gpu_bytes(size: [u32; 2]) -> u64 {
        let row = u64::from(size[0]) * 4;
        (row + row.div_ceil(256) * 256).saturating_mul(u64::from(size[1]))
    }

    /// Submits the copy of `texture`, an RGBA8 or BGRA8 UNORM picture with
    /// `COPY_SRC` usage.
    ///
    /// # Errors
    /// Another texture format.
    pub fn submit(gpu: &Gpu, texture: &wgpu::Texture) -> Result<Self, RenderError> {
        let bgra = capture_is_bgra(texture.format())?;
        let size = [texture.width(), texture.height()];
        Ok(Self {
            bgra,
            ..Self::copy(gpu, texture, size)
        })
    }

    /// Submits the copy of the four-byte texels of `texture` as they are.
    pub(crate) fn copy(gpu: &Gpu, texture: &wgpu::Texture, size: [u32; 2]) -> Self {
        let stride = (size[0] * 4).div_ceil(256) * 256;
        let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("frame-readback"),
            size: u64::from(stride) * u64::from(size[1]),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: Some(size[1]),
                },
            },
            wgpu::Extent3d {
                width: size[0],
                height: size[1],
                depth_or_array_layers: 1,
            },
        );
        gpu.queue.submit([encoder.finish()]);
        Self {
            buffer,
            size,
            stride,
            bgra: false,
        }
    }

    /// Waits for the copy and returns the pixels, channels in RGBA order,
    /// without row padding.
    ///
    /// # Errors
    /// The copy did not finish in time or the device was lost.
    pub fn rgba(self, gpu: &Gpu) -> Result<Vec<u8>, RenderError> {
        self.rgba_unless(gpu, &AtomicBool::new(false))
    }

    /// [`Self::rgba`], given up soon after `stop` is set.
    ///
    /// The wait asks the device again and again instead of blocking in it:
    /// wgpu holds a device-wide lock while it waits, and every present and
    /// every destroyed surface of the process would wait along.
    ///
    /// # Errors
    /// As [`Self::rgba`], or `stop` was set.
    pub fn rgba_unless(self, gpu: &Gpu, stop: &AtomicBool) -> Result<Vec<u8>, RenderError> {
        let failed = |reason: String| RenderError::Readback(reason);
        let (tx, rx) = mpsc::sync_channel(1);
        gpu.queue.map_read(self.buffer.slice(..), move |r| {
            let _ = tx.send(r);
        });
        let deadline = Instant::now() + COPY_LIMIT;
        loop {
            gpu.device
                .poll(wgpu::PollType::Poll)
                .map_err(|e| failed(e.to_string()))?;
            match rx.recv_timeout(COPY_POLL) {
                Ok(mapped) => break mapped.map_err(|e| failed(e.to_string()))?,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(failed("the copy was dropped".into()));
                }
                Err(mpsc::RecvTimeoutError::Timeout) if stop.load(Ordering::Acquire) => {
                    return Err(failed("the picture is no longer wanted".into()));
                }
                Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() >= deadline => {
                    return Err(failed("the copy did not finish in time".into()));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
        let bytes = self
            .buffer
            .slice(..)
            .get_mapped_range()
            .map_err(|e| RenderError::Readback(e.to_string()))?;
        let row = self.size[0] as usize * 4;
        let mut rgba = Vec::with_capacity(row * self.size[1] as usize);
        for padded in bytes.chunks(self.stride as usize) {
            rgba.extend_from_slice(&padded[..row]);
        }
        drop(bytes);
        self.buffer.unmap();
        if self.bgra {
            for pixel in rgba.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
        Ok(rgba)
    }
}
