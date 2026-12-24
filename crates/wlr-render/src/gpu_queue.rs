//! The device queue, shared by threads that submit work and threads that replace surfaces.
//!
//! wgpu lets anyone who holds an instance create a surface and configure it on
//! any device of that instance. The raw instance and surfaces therefore never
//! leave this module: through a [`Gpu`], a surface change that skips the lock
//! does not compile. Code can still open a wgpu instance and device of its own,
//! map a buffer or take the raw Vulkan device; `tools/arch_check.py` refuses
//! these in the other modules.
use std::sync::{Arc, PoisonError, RwLock};

use crate::{Gpu, RenderError};

/// The graphics instance of a process. It creates no surfaces itself:
/// [`Gpu::create_surface`] does, on the device that will present them.
///
/// ```compile_fail
/// fn bypass(gpu: &wlr_render::Gpu, target: wgpu::SurfaceTarget<'static>) {
///     let _ = gpu.instance.create_surface(target);
/// }
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuInstance(wgpu::Instance);

impl GpuInstance {
    pub fn new(descriptor: wgpu::InstanceDescriptor) -> Self {
        Self(wgpu::Instance::new(descriptor))
    }

    pub(crate) fn request_adapter(
        &self,
        options: &wgpu::RequestAdapterOptions<'_, '_>,
    ) -> Result<wgpu::Adapter, wgpu::RequestAdapterError> {
        pollster::block_on(self.0.request_adapter(options))
    }

    pub(crate) fn adapters(&self, backends: wgpu::Backends) -> Vec<wgpu::Adapter> {
        pollster::block_on(self.0.enumerate_adapters(backends))
    }
}

/// A native surface bound to the device and queue that present it. It is
/// configured and destroyed only while no thread uses that queue.
///
/// ```
/// fn configure(surface: &wlr_render::GpuSurface, config: &wgpu::SurfaceConfiguration) {
///     surface.configure(config);
/// }
/// ```
///
/// A device cannot be named, so neither can a wrong one:
///
/// ```compile_fail
/// fn configure(
///     gpu: &wlr_render::Gpu,
///     surface: &wlr_render::GpuSurface,
///     config: &wgpu::SurfaceConfiguration,
/// ) {
///     surface.configure(&gpu.device, config);
/// }
/// ```
#[derive(Debug)]
pub struct GpuSurface {
    /// Keeps its target alive. `None` only while dropping.
    surface: Option<wgpu::Surface<'static>>,
    device: wgpu::Device,
    queue: GpuQueue,
}

impl GpuSurface {
    fn get(&self) -> &wgpu::Surface<'static> {
        self.surface
            .as_ref()
            .expect("the surface is taken only by drop")
    }

    /// The device that presents the surface.
    pub fn device(&self) -> &wgpu::Device {
        &self.device
    }

    /// What the surface supports on `adapter`.
    pub fn capabilities(&self, adapter: &wgpu::Adapter) -> wgpu::SurfaceCapabilities {
        self.get().get_capabilities(adapter)
    }

    /// Configures the surface while no thread submits. Errors go to the
    /// caller's error scopes.
    pub fn configure(&self, config: &wgpu::SurfaceConfiguration) {
        self.queue
            .exclusive(|| self.get().configure(&self.device, config));
    }

    /// Waits for the next image, see [`wgpu::Surface::get_current_texture`].
    pub fn acquire(&self) -> wgpu::CurrentSurfaceTexture {
        self.get().get_current_texture()
    }
}

impl Drop for GpuSurface {
    fn drop(&mut self) {
        let surface = self.surface.take();
        self.queue.exclusive(|| drop(surface));
    }
}

impl Gpu {
    /// Creates a surface on `target` that this device presents.
    ///
    /// # Errors
    /// The target has no usable native handles or the backend refused them.
    pub fn create_surface(
        &self,
        target: impl Into<wgpu::SurfaceTarget<'static>>,
    ) -> Result<GpuSurface, RenderError> {
        let surface = self
            .instance
            .0
            .create_surface(target)
            .map_err(|error| RenderError::Initialization(error.to_string()))?;
        Ok(GpuSurface {
            surface: Some(surface),
            device: self.device.clone(),
            queue: self.queue.clone(),
        })
    }
}

/// The queue of one [`Gpu`]: the only way to send it work.
///
/// Replacing or destroying a swapchain needs the whole device idle. wgpu waits
/// for the submissions it knew of when the wait began and refuses the surface
/// (`GpuWaitTimeout`, although nothing timed out) if another thread submitted
/// meanwhile; Vulkan also forbids queue use during its `vkDeviceWaitIdle`.
/// The queue therefore lives in a lock that its users share, and a
/// [`GpuSurface`] takes it alone to be configured or destroyed.
///
/// wgpu also submits on its own when it maps a buffer with staged writes, so
/// buffers are mapped through [`Self::map_read`].
///
/// Callbacks of finished work may run inside any of these calls. They must not
/// use the queue.
#[derive(Clone, Debug)]
pub struct GpuQueue {
    /// Read to use the queue, written to keep everyone from it. A panic under
    /// the lock leaves nothing inconsistent: wgpu guards its own state.
    queue: Arc<RwLock<wgpu::Queue>>,
}

impl GpuQueue {
    pub(crate) fn new(queue: wgpu::Queue) -> Self {
        Self {
            queue: Arc::new(RwLock::new(queue)),
        }
    }

    /// Submits `commands` with the pending writes.
    pub fn submit(
        &self,
        commands: impl IntoIterator<Item = wgpu::CommandBuffer>,
    ) -> wgpu::SubmissionIndex {
        self.shared(|queue| queue.submit(commands))
    }

    /// Presents an acquired frame.
    pub fn present(&self, frame: wgpu::SurfaceTexture) {
        self.shared(|queue| queue.present(frame));
    }

    /// Runs `callback` once the work submitted so far is finished; submits the
    /// pending writes.
    pub fn on_submitted_work_done(&self, callback: impl FnOnce() + Send + 'static) {
        self.shared(|queue| queue.on_submitted_work_done(callback));
    }

    /// Maps `slice` for reading and runs `callback` once it is mapped; submits
    /// the pending writes if they touch its buffer.
    pub fn map_read(
        &self,
        slice: wgpu::BufferSlice<'_>,
        callback: impl FnOnce(Result<(), wgpu::BufferAsyncError>) + Send + 'static,
    ) {
        self.shared(|_| slice.map_async(wgpu::MapMode::Read, callback));
    }

    /// Maps `slice` for writing and runs `callback` once the GPU no longer uses
    /// its buffer.
    pub fn map_write(
        &self,
        slice: wgpu::BufferSlice<'_>,
        callback: impl FnOnce(Result<(), wgpu::BufferAsyncError>) + Send + 'static,
    ) {
        self.shared(|_| slice.map_async(wgpu::MapMode::Write, callback));
    }

    /// Stages a buffer write for the next submission.
    pub fn write_buffer(&self, buffer: &wgpu::Buffer, offset: wgpu::BufferAddress, data: &[u8]) {
        self.shared(|queue| queue.write_buffer(buffer, offset, data));
    }

    /// Stages a texture write for the next submission.
    pub fn write_texture(
        &self,
        texture: wgpu::TexelCopyTextureInfo<'_>,
        data: &[u8],
        layout: wgpu::TexelCopyBufferLayout,
        size: wgpu::Extent3d,
    ) {
        self.shared(|queue| queue.write_texture(texture, data, layout, size));
    }

    /// Nanoseconds per timestamp query tick.
    pub fn timestamp_period(&self) -> f32 {
        self.shared(wgpu::Queue::get_timestamp_period)
    }

    fn shared<T>(&self, work: impl FnOnce(&wgpu::Queue) -> T) -> T {
        work(&self.queue.read().unwrap_or_else(PoisonError::into_inner))
    }

    fn exclusive<T>(&self, work: impl FnOnce() -> T) -> T {
        let _idle = self.queue.write().unwrap_or_else(PoisonError::into_inner);
        work()
    }
}

#[cfg(test)]
mod tests;
