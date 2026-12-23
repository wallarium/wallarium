//! The device queue, shared by threads that submit work and threads that replace surfaces.
use std::sync::{Arc, PoisonError, RwLock};

/// The queue of one [`crate::Gpu`]: the only way to send it work.
///
/// Replacing or destroying a swapchain needs the whole device idle. wgpu waits
/// for the submissions it knew of when the wait began and refuses the surface
/// (`GpuWaitTimeout`, although nothing timed out) if another thread submitted
/// meanwhile; Vulkan also forbids queue use during its `vkDeviceWaitIdle`.
/// Submissions and presents therefore share this lock, and
/// [`Self::configure_surface`] and [`Self::release_surface`] take it alone.
///
/// wgpu also submits on its own when it maps a buffer with staged writes, so
/// buffers are mapped through [`Self::map_read`].
///
/// Callbacks of finished work may run inside any of these calls. They must not
/// use the queue.
#[derive(Clone, Debug)]
pub struct GpuQueue {
    queue: wgpu::Queue,
    /// Guards no data, so a panic under it leaves nothing inconsistent.
    in_use: Arc<RwLock<()>>,
}

impl GpuQueue {
    pub(crate) fn new(queue: wgpu::Queue) -> Self {
        Self {
            queue,
            in_use: Arc::default(),
        }
    }

    /// Submits `commands` with the pending writes.
    pub fn submit(
        &self,
        commands: impl IntoIterator<Item = wgpu::CommandBuffer>,
    ) -> wgpu::SubmissionIndex {
        self.shared(|| self.queue.submit(commands))
    }

    /// Presents an acquired frame.
    pub fn present(&self, frame: wgpu::SurfaceTexture) {
        self.shared(|| self.queue.present(frame));
    }

    /// Runs `callback` once the work submitted so far is finished; submits the
    /// pending writes.
    pub fn on_submitted_work_done(&self, callback: impl FnOnce() + Send + 'static) {
        self.shared(|| self.queue.on_submitted_work_done(callback));
    }

    /// Maps `slice` for reading and runs `callback` once it is mapped; submits
    /// the pending writes if they touch its buffer.
    pub fn map_read(
        &self,
        slice: wgpu::BufferSlice<'_>,
        callback: impl FnOnce(Result<(), wgpu::BufferAsyncError>) + Send + 'static,
    ) {
        self.shared(|| slice.map_async(wgpu::MapMode::Read, callback));
    }

    /// Stages a buffer write for the next submission.
    pub fn write_buffer(&self, buffer: &wgpu::Buffer, offset: wgpu::BufferAddress, data: &[u8]) {
        self.queue.write_buffer(buffer, offset, data);
    }

    /// Stages a texture write for the next submission.
    pub fn write_texture(
        &self,
        texture: wgpu::TexelCopyTextureInfo<'_>,
        data: &[u8],
        layout: wgpu::TexelCopyBufferLayout,
        size: wgpu::Extent3d,
    ) {
        self.queue.write_texture(texture, data, layout, size);
    }

    /// Nanoseconds per timestamp query tick.
    pub fn timestamp_period(&self) -> f32 {
        self.queue.get_timestamp_period()
    }

    /// Configures `surface` on this queue's `device` while no thread submits.
    /// Errors go to the caller's error scopes.
    pub fn configure_surface(
        &self,
        device: &wgpu::Device,
        surface: &wgpu::Surface<'_>,
        config: &wgpu::SurfaceConfiguration,
    ) {
        self.exclusive(|| surface.configure(device, config));
    }

    /// Destroys a surface configured on this queue while no thread submits.
    pub fn release_surface(&self, surface: wgpu::Surface<'_>) {
        self.exclusive(|| drop(surface));
    }

    fn shared<T>(&self, work: impl FnOnce() -> T) -> T {
        let _in_use = self.in_use.read().unwrap_or_else(PoisonError::into_inner);
        work()
    }

    fn exclusive<T>(&self, work: impl FnOnce() -> T) -> T {
        let _in_use = self.in_use.write().unwrap_or_else(PoisonError::into_inner);
        work()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use crate::Gpu;

    /// The condition `Surface::configure` checks: a wait for the whole queue
    /// must find it empty although another thread wants to submit.
    #[test]
    #[ignore = "requires an offscreen Vulkan adapter"]
    fn a_surface_change_finds_the_queue_empty_while_another_thread_submits() {
        let gpu = Gpu::new(Gpu::instance(), None).expect("offscreen Vulkan device");
        let (start, started) = mpsc::channel();
        let (submitted, submission) = mpsc::channel();
        std::thread::scope(|scope| {
            let gpu = &gpu;
            scope.spawn(move || {
                started.recv().expect("the surface change starts");
                let encoder = gpu.device.create_command_encoder(&Default::default());
                let index = gpu.queue.submit([encoder.finish()]);
                submitted
                    .send(index)
                    .expect("the test waits for the submission");
            });
            gpu.queue.exclusive(|| {
                start.send(()).expect("the submitting thread waits");
                assert!(
                    submission.recv_timeout(Duration::from_millis(200)).is_err(),
                    "work reached the queue during a surface change"
                );
                assert_eq!(
                    gpu.device
                        .poll(wgpu::PollType::wait_indefinitely())
                        .expect("device wait"),
                    wgpu::PollStatus::QueueEmpty
                );
            });
            submission
                .recv_timeout(Duration::from_secs(10))
                .expect("the submission continues after the surface change");
        });
    }
}
