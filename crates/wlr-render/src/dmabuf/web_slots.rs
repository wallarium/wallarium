//! Host-owned GPU slots for CEF accelerated paint.

use std::{os::fd::BorrowedFd, time::Duration};

use rustix::event::{PollFd, PollFlags, Timespec, poll};

use super::{
    DmabufPlane, ImportCache, ImportedPlane, duplicate,
    web_image::{ImportedWebImage, WebImageSource, WebImageSupport},
};
use crate::{Gpu, MAX_TEXTURE_SIDE, RenderError, preparation};

/// A GPU busy with other work finishes a copy late; one that stays silent this long
/// is taken for lost, and the caller gives the frame path up (decision
/// `web/late-gpu-copy-keeps-dmabuf-path`).
const GPU_WAIT: Duration = Duration::from_secs(2);

/// Two outstanding publications plus the producer's pending and held paints.
pub const WEB_GPU_SLOTS: usize = 4;

const FENCE_WAIT: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 50_000_000,
};

/// An encoded BGRA8 DMA-BUF frame with one plane.
#[derive(Debug, Clone, Copy)]
pub struct DmabufBgra<'a> {
    /// Frame dimensions in pixels.
    pub extent: [u32; 2],
    /// DRM format modifier, one of [`super::web_frame_modifiers`].
    pub modifier: u64,
    /// Layout and borrowed descriptor of the packed plane.
    pub plane: DmabufPlane<'a>,
}

/// Result of attempting to copy an accelerated Web frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyOutcome {
    /// The slot copy and release to the producer completed on the GPU.
    Copied,
    /// The producer's write fence was pending at the deadline. No copy was submitted.
    Skipped,
}

/// Host-owned textures into which the copy worker transfers CEF frames.
///
/// The producer protocol controls when a slot may be overwritten. Consumers
/// must submit their reads on the same queue before returning that slot.
#[derive(Debug)]
pub struct WebGpuSlots {
    device: wgpu::Device,
    max_side: u32,
    support: WebImageSupport,
    extent: Option<[u32; 2]>,
    /// The browser's capture pool: a few buffers it hands over in turn.
    imports: ImportCache<ImportedPlane<ImportedWebImage>, ()>,
    slots: [Option<wgpu::Texture>; WEB_GPU_SLOTS],
}

impl WebGpuSlots {
    /// Checks DMA-BUF image transfer-source support and starts with an empty slot ring.
    ///
    /// # Errors
    /// Reports GPU slots as unavailable if the device cannot import DMA-BUF
    /// images and transfer ownership to and from the foreign queue family.
    pub fn new(gpu: &Gpu) -> Result<Self, RenderError> {
        if !gpu.dmabuf_import() {
            return Err(RenderError::Input(
                "Web GPU slots unavailable: Vulkan DMA-BUF import is disabled".into(),
            ));
        }
        if !gpu.foreign_queue_family() {
            return Err(RenderError::Input(
                "Web GPU slots unavailable: VK_EXT_queue_family_foreign is disabled".into(),
            ));
        }
        let support = WebImageSupport::query(gpu)
            .map_err(|error| RenderError::Input(format!("Web GPU slots unavailable: {error}")))?;
        Ok(Self {
            device: gpu.device.clone(),
            max_side: gpu
                .device
                .limits()
                .max_texture_dimension_2d
                .min(MAX_TEXTURE_SIDE),
            support,
            extent: None,
            imports: ImportCache::new(),
            slots: Default::default(),
        })
    }

    /// Copies the frame to a producer-selected slot and waits for that submission.
    ///
    /// The import of a buffer is kept for its next frames; every copy acquires and
    /// releases it within the producer's callback. A change of extent retires the
    /// previous slots and imports.
    ///
    /// # Errors
    /// Reports invalid descriptors, failed imports or copies, and a GPU wait timeout.
    ///
    /// # Safety
    /// Call during the callback lease. The protocol must make the frame available
    /// to the foreign queue family, cover pending writes with its DMA-BUF fence,
    /// and prohibit producer reuse until the reply. The contents are untrusted.
    /// Both successful outcomes allow reuse. On a GPU wait error the caller must
    /// prevent normal reuse until the submission completes or tear down the producer.
    pub unsafe fn copy_in(
        &mut self,
        gpu: &Gpu,
        slot: usize,
        frame: DmabufBgra<'_>,
    ) -> Result<CopyOutcome, RenderError> {
        if slot >= WEB_GPU_SLOTS {
            return Err(RenderError::Input(format!(
                "Web GPU slot {slot} out of range"
            )));
        }
        if self.device != gpu.device {
            return Err(RenderError::Input(
                "Web GPU slots require the Vulkan device that created them".into(),
            ));
        }
        let source = WebImageSource::validate(frame, self.max_side, &self.support)?;
        if !write_fence_ready(frame.plane.fd)? {
            return Ok(CopyOutcome::Skipped);
        }

        if self.extent != Some(frame.extent) {
            self.slots = Default::default();
            self.imports.clear();
            self.extent = Some(frame.extent);
        }
        self.imports.begin_frame();
        let import = self.imports.import(source.key(frame)?, |key| {
            preparation::checked(gpu, "Web BGRA DMA-BUF import", || {
                Ok(ImportedPlane {
                    // SAFETY: The caller holds the callback lease, we observed
                    // POLLIN on the DMA-BUF, and the source passed this device's
                    // support.
                    image: unsafe { ImportedWebImage::import(&gpu.device, &source, key)? },
                    _fd: duplicate(frame.plane.fd)?,
                })
            })
        })?;
        let source = &self.imports.plane(import).image;
        let size = wgpu::Extent3d {
            width: frame.extent[0],
            height: frame.extent[1],
            depth_or_array_layers: 1,
        };
        // A failed submission or wait must leave this slot unavailable to readers.
        let previous = self.slots[slot].take();
        let target = preparation::checked(gpu, "Web GPU slot copy", || {
            let target = previous.unwrap_or_else(|| {
                gpu.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("Web GPU slot"),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Bgra8Unorm,
                    usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC,
                    view_formats: &[],
                })
            });
            // wgpu-core 30 panics when raw and wgpu commands share an encoder.
            // SAFETY: The kernel identified the DMA-BUF and import checked the
            // layout, bounds and memory type. The tracked copy between the raw
            // barriers reads only the validated image and writes only our slot
            // texture. The callback lease and POLLIN order cooperative writes.
            // The untrusted producer can still change bytes during the copy, so
            // this frame may have arbitrary or torn pixels it could already draw.
            // Host memory and other resources are outside the copy. Submission
            // tracking keeps the import alive through the FOREIGN release.
            let [acquire, release] = unsafe { source.ownership_commands(&gpu.device)? };
            let mut copy = gpu.device.create_command_encoder(&Default::default());
            copy.copy_texture_to_texture(source.copy_source(), target.as_image_copy(), size);
            let submission = gpu.queue.submit([acquire, copy.finish(), release]);
            gpu.device
                .poll(wgpu::PollType::Wait {
                    submission_index: Some(submission),
                    timeout: Some(GPU_WAIT),
                })
                .map_err(|error| RenderError::Input(format!("Web GPU slot copy wait: {error}")))?;
            Ok(target)
        })?;
        self.slots[slot] = Some(target);
        Ok(CopyOutcome::Copied)
    }

    /// Closes the imports kept for the producer's buffers; its next frames import
    /// theirs. Call when the producer dropped those buffers: a kept import holds
    /// their memory. Every copy waited for its submission, so none is in use.
    pub fn forget_imports(&mut self) {
        self.imports.clear();
        // Runs wgpu's deferred destruction now instead of with the next submission,
        // which a paused producer may not make for hours.
        let _ = self.device.poll(wgpu::PollType::Poll);
    }

    /// Returns the active frame extent once a validated frame selects it.
    pub fn extent(&self) -> Option<[u32; 2]> {
        self.extent
    }

    /// Borrows a slot whose most recent copy completed successfully.
    pub fn texture(&self, slot: usize) -> Option<&wgpu::Texture> {
        self.slots.get(slot)?.as_ref()
    }

    /// Retains a slot handle and its extent for the render thread.
    ///
    /// The caller must hold the publication credit until it submits its read.
    pub fn slot_texture(&self, slot: usize) -> Option<(wgpu::Texture, [u32; 2])> {
        let texture = self.texture(slot)?;
        Some((texture.clone(), [texture.width(), texture.height()]))
    }
}

fn write_fence_ready(fd: BorrowedFd<'_>) -> Result<bool, RenderError> {
    let mut fds = [PollFd::from_borrowed_fd(fd, PollFlags::IN)];
    poll(&mut fds, Some(&FENCE_WAIT))
        .map_err(|error| RenderError::Input(format!("Web BGRA DMA-BUF poll: {error}")))?;
    let events = fds[0].revents();
    if events.intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL) {
        return Err(RenderError::Input(format!(
            "Web BGRA DMA-BUF poll reported {events:?}"
        )));
    }
    Ok(events.contains(PollFlags::IN))
}

#[cfg(test)]
mod tests {
    use std::{
        io::Write,
        os::{fd::AsFd, unix::net::UnixStream},
    };

    use super::*;

    #[test]
    fn web_slots_are_send() {
        fn assert_send<T: Send>() {}
        assert_send::<WebGpuSlots>();
    }

    #[test]
    fn only_pollin_allows_the_copy() {
        let (read, mut write) = UnixStream::pair().unwrap();
        assert!(!write_fence_ready(read.as_fd()).unwrap(), "skip on timeout");
        write.write_all(b"x").unwrap();
        assert!(write_fence_ready(read.as_fd()).unwrap());
        drop(write);
        assert!(matches!(
            write_fence_ready(read.as_fd()),
            Err(RenderError::Input(reason)) if reason.contains("HUP")
        ));
    }
}
