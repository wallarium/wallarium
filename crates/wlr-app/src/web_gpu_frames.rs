//! Session-local destination slots shared by the CEF copy worker and presenter.

use std::sync::{Arc, Mutex, OnceLock};
use wlr_render::{CopyOutcome, DmabufBgra, DmabufPlane, Gpu, WEB_GPU_SLOTS, WebGpuSlots};
use wlr_web::{CEF_GPU_SLOTS, GpuFrame, GpuFrameError, GpuFrameSink};

const _: () = assert!(
    CEF_GPU_SLOTS as usize == WEB_GPU_SLOTS,
    "CEF GPU slot count must match the renderer"
);

type SlotTexture = (wgpu::Texture, [u32; 2]);

#[derive(Default)]
pub(crate) struct WebGpuFrames {
    binding: OnceLock<Result<Arc<Gpu>, String>>,
    copying: Mutex<Option<WebGpuSlots>>,
    published: Mutex<[Option<SlotTexture>; WEB_GPU_SLOTS]>,
}

impl WebGpuFrames {
    pub(crate) fn bind(&self, gpu: &Arc<Gpu>) {
        self.binding.get_or_init(|| {
            WebGpuSlots::new(gpu)
                .map(|slots| {
                    *self
                        .copying
                        .lock()
                        .expect("a panicked Web GPU copy may leave the slot state inconsistent") =
                        Some(slots);
                    Arc::clone(gpu)
                })
                .map_err(|error| error.to_string())
        });
    }

    pub(crate) fn slot_texture(&self, slot: usize) -> Option<SlotTexture> {
        self.published
            .lock()
            .expect("Web GPU slot publication mutex poisoned")
            .get(slot)?
            .clone()
    }

    /// Retires the slots after the copy worker is joined and the presenter has
    /// submitted its last read. Queue retirement also covers a timed-out copy.
    pub(crate) fn retire(&self) {
        let Some(Ok(gpu)) = self.binding.get() else {
            return;
        };
        let copying = self
            .copying
            .lock()
            .expect("a panicked Web GPU copy may leave the slot state inconsistent")
            .take();
        let published = std::mem::take(
            &mut *self
                .published
                .lock()
                .expect("Web GPU slot publication mutex poisoned"),
        );
        // The sink owns the queue, so the callback owns only the retired resources.
        gpu.queue
            .on_submitted_work_done(move || drop((copying, published)));
        let _ = gpu.device.poll(wgpu::PollType::Poll);
    }
}

impl GpuFrameSink for WebGpuFrames {
    #[allow(
        unsafe_code,
        reason = "imports the CEF-owned DMA-BUF during its callback lease"
    )]
    fn copy_in(&self, slot: usize, frame: GpuFrame<'_>) -> Result<(), GpuFrameError> {
        let gpu = self
            .binding
            .get()
            .ok_or(GpuFrameError::Skip)?
            .as_ref()
            .map_err(|reason| GpuFrameError::Failed(reason.clone()))?;
        let mut copying = self
            .copying
            .lock()
            .expect("a panicked Web GPU copy may leave the slot state inconsistent");
        let slots = copying
            .as_mut()
            .ok_or_else(|| GpuFrameError::Failed("Web GPU slots retired".into()))?;
        let frame = DmabufBgra {
            extent: frame.extent,
            modifier: frame.modifier,
            plane: DmabufPlane {
                fd: frame.fd,
                offset: frame.offset,
                pitch: frame.stride,
            },
        };
        let previous_extent = slots.extent();
        // SAFETY: The worker holds the fd during CEF's callback lease. The
        // helper waits for the host reply before returning to CEF and exits
        // on failure or timeout. The renderer checks the kernel's DMA-BUF
        // identity, size, layout and memory type, then copies only the checked
        // pixel rows into a host-owned slot texture. POLLIN observes pending
        // write fences but cannot stop the untrusted browser writing again.
        // Arbitrary or torn pixels are confined to this frame, and the copy
        // cannot reach host memory or other resources.
        let copied = unsafe { slots.copy_in(gpu, slot, frame) };
        match copied {
            Ok(CopyOutcome::Copied) => {
                let texture = slots
                    .slot_texture(slot)
                    .expect("a successful Web GPU copy initialized the slot");
                let mut published = self
                    .published
                    .lock()
                    .expect("Web GPU slot publication mutex poisoned");
                if previous_extent != Some(frame.extent) {
                    *published = Default::default();
                }
                published[slot] = Some(texture);
                Ok(())
            }
            Ok(CopyOutcome::Skipped) => Err(GpuFrameError::Skip),
            Err(error) => Err(GpuFrameError::Failed(error.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::File,
        os::fd::{AsFd, BorrowedFd},
    };

    fn frame(fd: BorrowedFd<'_>) -> GpuFrame<'_> {
        GpuFrame {
            extent: [1, 1],
            stride: 4,
            offset: 0,
            modifier: 0,
            fd,
        }
    }

    #[test]
    fn unbound_sink_skips_without_accessing_the_frame() {
        let sink = WebGpuFrames::default();
        let fd = File::open("/dev/null").unwrap();
        assert_eq!(sink.copy_in(0, frame(fd.as_fd())), Err(GpuFrameError::Skip));
        assert!(sink.slot_texture(0).is_none());
    }

    #[test]
    fn unavailable_slots_refuse_copies_with_the_bind_error() {
        let sink = WebGpuFrames::default();
        let reason = "Web GPU slots unavailable: test adapter";
        // Seed the result of a failed bind without opening an adapter.
        assert!(sink.binding.set(Err(reason.into())).is_ok());
        let fd = File::open("/dev/null").unwrap();
        assert_eq!(
            sink.copy_in(0, frame(fd.as_fd())),
            Err(GpuFrameError::Failed(reason.into()))
        );
        assert!(sink.slot_texture(0).is_none());
    }

    #[test]
    fn presenter_can_read_slots_while_copying_is_locked() {
        let sink = Arc::new(WebGpuFrames::default());
        let copy = sink.copying.lock().unwrap();
        let presenter = Arc::clone(&sink);
        let (done, read) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || done.send(presenter.slot_texture(0)).unwrap());
        let texture = read.recv_timeout(std::time::Duration::from_secs(1));
        drop(copy);
        worker.join().unwrap();
        assert!(
            texture
                .expect("presenter slot lookup must not wait for the copy")
                .is_none()
        );
    }
}
