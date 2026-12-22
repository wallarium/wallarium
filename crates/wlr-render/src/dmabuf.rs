//! Vulkan DMA-BUF imports for NV12/P010 video and single-plane BGRA Web frames.
#![allow(
    unsafe_code,
    reason = "raw Vulkan capability queries and DMA-BUF import"
)]

use std::{
    collections::VecDeque,
    fmt,
    os::fd::{AsRawFd, BorrowedFd, IntoRawFd, OwnedFd},
    sync::{Arc, Mutex},
};

use ash::vk;
use wgpu::hal::{api::Vulkan, vulkan};
use wlr_content::Yuv420Format;

use crate::{Gpu, RenderError};

mod web_image;
mod web_slots;
pub use web_image::web_frame_modifiers;
pub use web_slots::{CopyOutcome, DmabufBgra, WEB_GPU_SLOTS, WebGpuSlots};

pub(super) fn open_with_foreign_queue(
    adapter: &wgpu::Adapter,
    desc: &wgpu::DeviceDescriptor<'_>,
) -> Result<Option<(wgpu::Device, wgpu::Queue)>, RenderError> {
    // Let the normal request path handle limit errors and strict WebGPU limits.
    if !desc.required_limits.check_limits(&adapter.limits()) {
        return Ok(None);
    }
    let opened = {
        // SAFETY: The guard keeps this adapter live for the entire device open.
        let Some(hal) = (unsafe { adapter.as_hal::<Vulkan>() }) else {
            return Ok(None);
        };
        let extension = ash::ext::queue_family_foreign::NAME;
        let capabilities = hal.physical_device_capabilities();
        // The HAL treats requesting an unadvertised extension as a usage error.
        if !capabilities.supports_extension(extension) {
            return Ok(None);
        }
        if hal.shared_instance().instance_api_version() < vk::API_VERSION_1_1
            || capabilities.properties().api_version < vk::API_VERSION_1_1
        {
            return Ok(None);
        }
        // SAFETY: The descriptor requests features from this adapter and limits
        // checked above. The callback only adds an advertised extension whose
        // external-memory dependency is provided by Vulkan 1.1.
        unsafe {
            hal.open_with_callback(
                desc.required_features,
                &desc.required_limits,
                &desc.memory_hints,
                Some(Box::new(move |args| {
                    if !args.extensions.contains(&extension) {
                        args.extensions.push(extension);
                    }
                })),
            )
        }
        .map_err(|error| RenderError::Initialization(error.to_string()))?
    };
    // SAFETY: The HAL device was opened from this adapter with the same descriptor.
    unsafe { adapter.create_device_from_hal::<Vulkan>(opened, desc) }
        .map(Some)
        .map_err(|error| RenderError::Initialization(error.to_string()))
}

pub(super) fn has_foreign_queue(device: &wgpu::Device) -> bool {
    // SAFETY: Only read the enabled extensions while the device guard is live.
    unsafe { device.as_hal::<Vulkan>() }.is_some_and(|hal| {
        hal.enabled_device_extensions()
            .contains(&ash::ext::queue_family_foreign::NAME)
    })
}

/// Borrowed DRM PRIME plane layout.
#[derive(Debug, Clone, Copy)]
pub struct DmabufPlane<'a> {
    /// The object containing this plane.
    pub fd: BorrowedFd<'a>,
    /// Byte offset within the object.
    pub offset: u32,
    /// Byte pitch of one row.
    pub pitch: u32,
}

/// An even-sized 4:2:0 frame with separate luma and interleaved chroma layouts:
/// NV12 (8-bit samples) or P010 (10-bit samples in the high bits of 16-bit words).
#[derive(Debug, Clone, Copy)]
pub struct DmabufYuv420<'a> {
    /// Luma extent in pixels.
    pub extent: [u32; 2],
    /// Sample layout of both planes.
    pub format: Yuv420Format,
    /// DRM format modifier shared by both planes.
    pub modifier: u64,
    /// Luma, then interleaved CbCr (Cb in the first sample of each pair).
    pub planes: [DmabufPlane<'a>; 2],
    /// Colour interpretation of the samples.
    pub color: wlr_content::Yuv420Color,
}

const CACHE_ENTRIES: usize = 24;
const BIND_CACHE_ENTRIES: usize = CACHE_ENTRIES / 2;
// A full 4:2:0 surface ring revisits each plane within CACHE_ENTRIES / 2 frames.
const STALE_FRAMES: usize = 2 * CACHE_ENTRIES;

#[derive(Debug, PartialEq, Eq)]
struct ImportKey {
    dev: rustix::fs::Dev,
    ino: u64,
    offset: u32,
    pitch: u32,
    modifier: u64,
    extent: [u32; 2],
    plane: PlaneFormat,
}

#[derive(Debug)]
struct Import<P> {
    id: u64,
    key: ImportKey,
    last_used_frame: usize,
    plane: P,
}

#[derive(Debug)]
struct ImportedPlane<T> {
    image: T,
    // Pin the DMA-BUF inode even if the driver only retains the backing GEM object.
    _fd: OwnedFd,
}

/// Identities of the current luma and chroma imports for a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ImportedPair {
    y: u64,
    uv: u64,
}

#[derive(Debug)]
struct PairBind<B> {
    pair: ImportedPair,
    binding: B,
}

#[derive(Debug)]
struct Yuv420Bind {
    group: wgpu::BindGroup,
    layout: wgpu::BindGroupLayout,
}

// Generic resource types let the unit tests exercise the same cache without GPU objects.
#[derive(Debug)]
struct ImportCache<P, B> {
    // Drop bind groups before releasing the fd pins in the imports.
    binds: VecDeque<PairBind<B>>,
    planes: VecDeque<Import<P>>,
    next_id: u64,
    frame: usize,
}

impl<P, B> ImportCache<P, B> {
    fn new() -> Self {
        Self {
            binds: VecDeque::new(),
            planes: VecDeque::new(),
            next_id: 0,
            frame: 0,
        }
    }

    /// Counts a frame and evicts the imports no recent frame used.
    fn begin_frame(&mut self) {
        self.frame = self.frame.wrapping_add(1);
        // Hits move to the back, so stale imports are always at the front.
        // Ages stay small even when the frame counter wraps.
        while self
            .planes
            .front()
            .is_some_and(|entry| self.frame.wrapping_sub(entry.last_used_frame) > STALE_FRAMES)
        {
            self.evict_oldest_plane();
        }
    }

    fn import_frame(
        &mut self,
        y_key: ImportKey,
        uv_key: ImportKey,
        mut create: impl FnMut(&ImportKey) -> Result<P, RenderError>,
    ) -> Result<ImportedPair, RenderError> {
        self.begin_frame();
        let y = self.import(y_key, &mut create)?;
        let uv = self.import(uv_key, create)?;
        Ok(ImportedPair { y, uv })
    }

    fn clear(&mut self) {
        self.binds.clear();
        self.planes.clear();
    }

    fn evict_oldest_plane(&mut self) {
        if let Some(evicted) = self.planes.pop_front() {
            self.binds
                .retain(|entry| entry.pair.y != evicted.id && entry.pair.uv != evicted.id);
        }
    }

    fn import(
        &mut self,
        key: ImportKey,
        create: impl FnOnce(&ImportKey) -> Result<P, RenderError>,
    ) -> Result<u64, RenderError> {
        if let Some(index) = self.planes.iter().position(|entry| entry.key == key) {
            let mut entry = self
                .planes
                .remove(index)
                .expect("the matched import is still in the queue");
            let id = entry.id;
            entry.last_used_frame = self.frame;
            self.planes.push_back(entry);
            return Ok(id);
        }

        let id = self.next_id;
        let next_id = id
            .checked_add(1)
            .ok_or_else(|| RenderError::Input("DMA-BUF import IDs exhausted".into()))?;
        let plane = create(&key)?;
        self.next_id = next_id;
        if self.planes.len() == CACHE_ENTRIES {
            self.evict_oldest_plane();
        }
        self.planes.push_back(Import {
            id,
            key,
            last_used_frame: self.frame,
            plane,
        });
        Ok(id)
    }

    fn plane(&self, id: u64) -> &P {
        &self
            .planes
            .iter()
            .find(|entry| entry.id == id)
            .expect("a just-imported plane is still cached")
            .plane
    }

    fn bind(
        &mut self,
        pair: ImportedPair,
        matches_layout: impl Fn(&B) -> bool,
        create: impl FnOnce(&P, &P) -> Result<B, RenderError>,
    ) -> Result<&B, RenderError> {
        if let Some(index) = self
            .binds
            .iter()
            .position(|entry| entry.pair == pair && matches_layout(&entry.binding))
        {
            return Ok(&self.binds[index].binding);
        }

        let binding = create(self.plane(pair.y), self.plane(pair.uv))?;
        if self.binds.len() == BIND_CACHE_ENTRIES {
            self.binds.pop_front();
        }
        self.binds.push_back(PairBind { pair, binding });
        Ok(&self
            .binds
            .back()
            .expect("the new bind group was just appended")
            .binding)
    }
}

/// One imported plane: of a 4:2:0 frame of the given sample layout, or the packed
/// plane of a BGRA8 Web frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlaneFormat {
    Bgra,
    Luma(Yuv420Format),
    Chroma(Yuv420Format),
}

impl PlaneFormat {
    /// The sampled texture format (shared with CPU uploads) and its Vulkan twin.
    fn formats(self) -> (wgpu::TextureFormat, vk::Format) {
        let (format, index, vulkan) = match self {
            Self::Bgra => {
                return (wgpu::TextureFormat::Bgra8Unorm, vk::Format::B8G8R8A8_UNORM);
            }
            Self::Luma(format @ Yuv420Format::Nv12) => (format, 0, vk::Format::R8_UNORM),
            Self::Chroma(format @ Yuv420Format::Nv12) => (format, 1, vk::Format::R8G8_UNORM),
            Self::Luma(format @ Yuv420Format::P010) => (format, 0, vk::Format::R16_UNORM),
            Self::Chroma(format @ Yuv420Format::P010) => (format, 1, vk::Format::R16G16_UNORM),
        };
        (crate::yuv420::plane_formats(format)[index], vulkan)
    }

    fn bytes_per_pixel(self) -> u32 {
        match self {
            Self::Bgra => 4,
            Self::Luma(format) => format.sample_bytes() as u32,
            Self::Chroma(format) => 2 * format.sample_bytes() as u32,
        }
    }
}

#[derive(Debug)]
struct ModifierSupport {
    format: vk::Format,
    modifier: u64,
    max_extent: Option<[u32; 2]>,
}

/// The producer's lease on a surface, shared by the shown frame and by every
/// submission that samples it; the last holder returns the surface.
#[derive(Clone)]
pub(super) struct SurfaceLease(Arc<Mutex<Box<dyn Send>>>);

impl SurfaceLease {
    pub(super) fn new(keep: Box<dyn Send>) -> Self {
        Self(Arc::new(Mutex::new(keep)))
    }

    /// Holds the surface until the work submitted so far has finished. The
    /// queue owns the callback, so dropping the renderer cannot return the
    /// surface while the GPU still samples it.
    pub(super) fn release_after_submitted(self, queue: &crate::GpuQueue) {
        queue.on_submitted_work_done(move || drop(self));
    }
}

impl fmt::Debug for SurfaceLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("SurfaceLease")
            .field(&Arc::strong_count(&self.0))
            .finish()
    }
}

#[derive(Debug)]
pub(super) struct DmabufInput {
    device: wgpu::Device,
    extent: [u32; 2],
    imports: ImportCache<ImportedPlane<wgpu::TextureView>, Yuv420Bind>,
    support: VecDeque<ModifierSupport>,
}

impl DmabufInput {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        Self {
            device: device.clone(),
            extent: [0, 0],
            imports: ImportCache::new(),
            support: VecDeque::new(),
        }
    }

    /// Runs the completions that return surfaces to their producer.
    pub(super) fn poll(&self) {
        if !self.imports.planes.is_empty() {
            let _ = self.device.poll(wgpu::PollType::Poll);
        }
    }

    pub(super) fn clear_imports(&mut self) {
        self.imports.clear();
    }

    /// Import both planes and return their cache identities for the next bind.
    ///
    /// # Safety
    /// The frame must satisfy the DMA-BUF layout and synchronization contract of
    /// [`crate::FrameRenderer::upload_yuv420_dmabuf`].
    pub(super) unsafe fn import_pair(
        &mut self,
        gpu: &Gpu,
        frame: DmabufYuv420<'_>,
    ) -> Result<ImportedPair, RenderError> {
        if !gpu.dmabuf_import() || self.device != gpu.device {
            return Err(RenderError::Input(
                "DMA-BUF import requires the renderer's Vulkan device".into(),
            ));
        }
        if frame.format == Yuv420Format::P010 && !gpu.yuv420_p010() {
            return Err(RenderError::Input(
                "P010 DMA-BUF import requires 16-bit normalized textures, which this GPU lacks"
                    .into(),
            ));
        }
        let [width, height] = frame.extent;
        let limit = gpu
            .device
            .limits()
            .max_texture_dimension_2d
            .min(crate::MAX_TEXTURE_SIDE);
        if [width, height]
            .into_iter()
            .any(|side| side == 0 || side > limit || side % 2 != 0)
        {
            return Err(RenderError::Input("invalid 4:2:0 DMA-BUF extent".into()));
        }
        if self.extent != frame.extent {
            self.clear_imports();
            self.extent = frame.extent;
        }

        let [y, uv] = frame.planes;
        let (luma, chroma) = (
            PlaneFormat::Luma(frame.format),
            PlaneFormat::Chroma(frame.format),
        );
        let y_key = plane_key(y, frame.modifier, frame.extent, luma)?;
        let uv_key = plane_key(uv, frame.modifier, [width / 2, height / 2], chroma)?;
        for key in [&y_key, &uv_key] {
            self.check_support(gpu, key)?;
        }

        self.imports.import_frame(y_key, uv_key, |key| {
            let fd = match key.plane {
                PlaneFormat::Luma(_) => y.fd,
                PlaneFormat::Chroma(_) => uv.fd,
                PlaneFormat::Bgra => unreachable!("a 4:2:0 frame has luma and chroma planes"),
            };
            crate::preparation::checked(gpu, "YUV 4:2:0 DMA-BUF plane", || {
                // SAFETY: The caller supplies the producer's exact layout and surface lease.
                // This image description passed the single-plane import query.
                let ImportedPlane { image, _fd } = unsafe { import_texture(gpu, fd, key)? };
                Ok(ImportedPlane {
                    image: image.create_view(&Default::default()),
                    _fd,
                })
            })
        })
    }

    /// Reuse or create the binding for a just-imported pair and the given layout.
    pub(super) fn bind(
        &mut self,
        pair: ImportedPair,
        layout: &wgpu::BindGroupLayout,
        create: impl FnOnce(
            &wgpu::TextureView,
            &wgpu::TextureView,
        ) -> Result<wgpu::BindGroup, RenderError>,
    ) -> Result<wgpu::BindGroup, RenderError> {
        let bind = self.imports.bind(
            pair,
            |bind| &bind.layout == layout,
            |y, uv| {
                Ok(Yuv420Bind {
                    group: create(&y.image, &uv.image)?,
                    layout: layout.clone(),
                })
            },
        )?;
        // The shown frame keeps an owned handle past the eviction of this entry.
        Ok(bind.group.clone())
    }

    fn check_support(&mut self, gpu: &Gpu, key: &ImportKey) -> Result<(), RenderError> {
        let (_, format) = key.plane.formats();
        let modifier = key.modifier;
        let max_extent = if let Some(cap) = self
            .support
            .iter()
            .find(|cap| cap.format == format && cap.modifier == modifier)
        {
            cap.max_extent
        } else {
            let max_extent = query_support(gpu, format, modifier)?;
            if self.support.len() == CACHE_ENTRIES {
                self.support.pop_front();
            }
            self.support.push_back(ModifierSupport {
                format,
                modifier,
                max_extent,
            });
            max_extent
        };
        if max_extent.is_some_and(|[w, h]| key.extent[0] <= w && key.extent[1] <= h) {
            Ok(())
        } else {
            Err(RenderError::Input(format!(
                "Vulkan cannot import {format:?} DMA-BUF modifier {modifier:#x} at {:?}",
                key.extent
            )))
        }
    }

    #[cfg(test)]
    pub(super) fn seed_import_cache(
        &mut self,
        gpu: &Gpu,
        layout: &wgpu::BindGroupLayout,
        bind: impl FnOnce(&wgpu::TextureView, &wgpu::TextureView) -> wgpu::BindGroup,
    ) {
        use std::os::fd::AsFd;

        let fd = rustix::fs::memfd_create("4:2:0 cache fixture", rustix::fs::MemfdFlags::CLOEXEC)
            .unwrap();
        rustix::fs::ftruncate(&fd, 6).unwrap();
        let y = DmabufPlane {
            fd: fd.as_fd(),
            offset: 0,
            pitch: 2,
        };
        let uv = DmabufPlane { offset: 4, ..y };
        let pair = self
            .imports
            .import_frame(
                plane_key(y, 0, [2, 2], PlaneFormat::Luma(Yuv420Format::Nv12)).unwrap(),
                plane_key(uv, 0, [1, 1], PlaneFormat::Chroma(Yuv420Format::Nv12)).unwrap(),
                |key| {
                    let [width, height] = key.extent;
                    Ok(ImportedPlane {
                        image: crate::ImageTarget::new(gpu, width, height, key.plane.formats().0)?
                            .view,
                        _fd: duplicate(fd.as_fd())?,
                    })
                },
            )
            .unwrap();
        self.bind(pair, layout, |y, uv| Ok(bind(y, uv))).unwrap();
    }

    #[cfg(test)]
    pub(super) fn import_cache_size(&self) -> (usize, usize) {
        (self.imports.planes.len(), self.imports.binds.len())
    }
}

fn plane_key(
    layout: DmabufPlane<'_>,
    modifier: u64,
    extent: [u32; 2],
    plane: PlaneFormat,
) -> Result<ImportKey, RenderError> {
    let stat = rustix::fs::fstat(layout.fd)
        .map_err(|error| RenderError::Input(format!("DMA-BUF fstat: {error}")))?;
    let row_bytes = extent[0] * plane.bytes_per_pixel();
    let min_end = u64::from(layout.offset)
        + u64::from(extent[1] - 1) * u64::from(layout.pitch)
        + u64::from(row_bytes);
    if layout.pitch < row_bytes || !u64::try_from(stat.st_size).is_ok_and(|size| min_end <= size) {
        return Err(RenderError::Input(format!(
            "DMA-BUF {plane:?} plane exceeds its layout"
        )));
    }
    Ok(ImportKey {
        dev: stat.st_dev,
        ino: stat.st_ino,
        offset: layout.offset,
        pitch: layout.pitch,
        modifier,
        extent,
        plane,
    })
}

fn duplicate(fd: BorrowedFd<'_>) -> Result<OwnedFd, RenderError> {
    fd.try_clone_to_owned()
        .map_err(|error| RenderError::Input(format!("DMA-BUF dup: {error}")))
}

fn query_support(
    gpu: &Gpu,
    format: vk::Format,
    modifier: u64,
) -> Result<Option<[u32; 2]>, RenderError> {
    // SAFETY: The Vulkan adapter guard keeps the raw instance and physical device
    // alive. This function only queries capabilities through those handles.
    let adapter = unsafe { gpu.adapter.as_hal::<Vulkan>() }
        .ok_or_else(|| RenderError::Input("DMA-BUF import requires a Vulkan adapter".into()))?;
    // wgpu-hal passes exactly one VkSubresourceLayout to vkCreateImage.
    if !modifier_properties(&adapter, format).iter().any(|entry| {
        entry.drm_format_modifier == modifier
            && entry.drm_format_modifier_plane_count == 1
            && entry
                .drm_format_modifier_tiling_features
                .contains(vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR)
    }) {
        return Ok(None);
    }
    image_support(&adapter, format, modifier, vk::ImageUsageFlags::SAMPLED)
}

/// The DRM modifiers the driver reports for `format`; empty without Vulkan 1.1.
fn modifier_properties(
    adapter: &vulkan::Adapter,
    format: vk::Format,
) -> Vec<vk::DrmFormatModifierPropertiesEXT> {
    let shared = adapter.shared_instance();
    if shared.instance_api_version() < vk::API_VERSION_1_1 {
        return Vec::new();
    }
    let instance = shared.raw_instance();
    let physical = adapter.raw_physical_device();
    let mut modifiers = vk::DrmFormatModifierPropertiesListEXT::default();
    // SAFETY: Vulkan 1.1 is available, and the output chain is writable for the call.
    unsafe {
        instance.get_physical_device_format_properties2(
            physical,
            format,
            &mut vk::FormatProperties2::default().push_next(&mut modifiers),
        );
    }
    let mut properties = vec![
        vk::DrmFormatModifierPropertiesEXT::default();
        modifiers.drm_format_modifier_count as usize
    ];
    if properties.is_empty() {
        return properties;
    }
    let mut modifiers = vk::DrmFormatModifierPropertiesListEXT::default()
        .drm_format_modifier_properties(&mut properties);
    // SAFETY: The chained list borrows a live output array of the specified capacity.
    unsafe {
        instance.get_physical_device_format_properties2(
            physical,
            format,
            &mut vk::FormatProperties2::default().push_next(&mut modifiers),
        );
    }
    let count = modifiers.drm_format_modifier_count as usize;
    properties.truncate(count);
    properties
}

/// The largest single-mip 2D image of `format` with one of its DRM modifiers and
/// `usage` that the driver imports from a DMA-BUF; `None` when it does not.
fn image_support(
    adapter: &vulkan::Adapter,
    format: vk::Format,
    modifier: u64,
    usage: vk::ImageUsageFlags,
) -> Result<Option<[u32; 2]>, RenderError> {
    let instance = adapter.shared_instance().raw_instance();
    let physical = adapter.raw_physical_device();
    let handle = vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;
    let mut drm = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
        .drm_format_modifier(modifier)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    let mut external = vk::PhysicalDeviceExternalImageFormatInfo::default().handle_type(handle);
    let info = vk::PhysicalDeviceImageFormatInfo2::default()
        .format(format)
        .ty(vk::ImageType::TYPE_2D)
        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
        .usage(usage)
        .push_next(&mut drm)
        .push_next(&mut external);
    let mut external = vk::ExternalImageFormatProperties::default();
    let mut properties = vk::ImageFormatProperties2::default().push_next(&mut external);
    // SAFETY: This is the same live device and a single-mip 2D image
    // description, with both input and output pNext chains kept live for the call.
    match unsafe {
        instance.get_physical_device_image_format_properties2(physical, &info, &mut properties)
    } {
        Ok(()) => {}
        Err(vk::Result::ERROR_FORMAT_NOT_SUPPORTED) => return Ok(None),
        Err(error) => {
            return Err(RenderError::Input(format!(
                "Vulkan DMA-BUF format query: {error}"
            )));
        }
    }
    let image = properties.image_format_properties;
    let memory = external.external_memory_properties;
    Ok((memory
        .external_memory_features
        .contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE)
        && memory.compatible_handle_types.contains(handle)
        && image.max_mip_levels >= 1
        && image.max_array_layers >= 1
        && image.sample_counts.contains(vk::SampleCountFlags::TYPE_1))
    .then_some([image.max_extent.width, image.max_extent.height]))
}

/// Which offset leads the driver to a plane that does not start its DMA-BUF.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlaneOffset {
    /// The one of the explicit plane layout, as `VK_EXT_image_drm_format_modifier` says.
    Layout,
    /// The one the image is bound at: for tiled layouts the proprietary NVIDIA
    /// driver ignores the other and reads the start of the object, luma as chroma.
    Binding,
}

impl PlaneOffset {
    fn of(hal: &vulkan::Device, key: &ImportKey) -> Self {
        let mut driver = vk::PhysicalDeviceDriverProperties::default();
        let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut driver);
        // SAFETY: The guard keeps the device's instance and physical device live;
        // DMA-BUF import requires Vulkan 1.1, and an older driver leaves the
        // chained structure at its default.
        unsafe {
            hal.shared_instance()
                .raw_instance()
                .get_physical_device_properties2(hal.raw_physical_device(), &mut properties);
        }
        Self::choose(driver.driver_id, key.modifier, key.offset)
    }

    fn choose(driver: vk::DriverId, modifier: u64, offset: u32) -> Self {
        match driver {
            vk::DriverId::NVIDIA_PROPRIETARY if modifier != LINEAR && offset != 0 => Self::Binding,
            _ => Self::Layout,
        }
    }
}

/// `DRM_FORMAT_MOD_LINEAR`.
const LINEAR: u64 = 0;

/// Imports the plane `key` of the DMA-BUF `fd` as the image `desc` describes, for
/// the Vulkan `usage` equal to its own. The only way a plane becomes an image,
/// for video and Web frames alike.
///
/// # Safety
/// The kernel identified the fd as a DMA-BUF of `size` bytes that hold the plane,
/// and the driver reported the modifier importable for this image description.
unsafe fn import_image(
    hal: &vulkan::Device,
    fd: BorrowedFd<'_>,
    size: u64,
    key: &ImportKey,
    desc: &wgpu::hal::TextureDescriptor<'_>,
    usage: vk::ImageUsageFlags,
) -> Result<vulkan::Texture, RenderError> {
    match PlaneOffset::of(hal, key) {
        // SAFETY: The caller vouches for the descriptor and the layout; HAL
        // consumes the duplicate on all paths.
        PlaneOffset::Layout => unsafe {
            hal.texture_from_dmabuf_fd(
                duplicate(fd)?,
                desc,
                key.modifier,
                u64::from(key.pitch),
                u64::from(key.offset),
            )
        }
        .map_err(|error| RenderError::Input(format!("Vulkan DMA-BUF import: {error}"))),
        PlaneOffset::Binding => {
            let owned = BoundImage::import(hal, fd, size, key, usage)?;
            let image = owned.image;
            // SAFETY: The descriptor matches the created image. The callback owns
            // the image and its memory until all HAL uses complete.
            Ok(unsafe {
                hal.texture_from_raw(
                    image,
                    desc,
                    Some(Box::new(move || drop(owned))),
                    vulkan::TextureMemory::External,
                )
            })
        }
    }
}

/// An image over the whole imported DMA-BUF, bound at the offset of its plane
/// ([`PlaneOffset::Binding`]); also during a partially failed import.
struct BoundImage {
    device: ash::Device,
    image: vk::Image,
    memory: vk::DeviceMemory,
}

impl Drop for BoundImage {
    fn drop(&mut self) {
        // SAFETY: The image and (possibly null) memory belong to this live
        // device. wgpu defers dropping the HAL texture until the submissions
        // that read it have finished.
        unsafe {
            self.device.destroy_image(self.image, None);
            self.device.free_memory(self.memory, None);
        }
    }
}

impl BoundImage {
    fn import(
        hal: &vulkan::Device,
        fd: BorrowedFd<'_>,
        size: u64,
        key: &ImportKey,
        usage: vk::ImageUsageFlags,
    ) -> Result<Self, RenderError> {
        let device = hal.raw_device();
        let handle = vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;
        let failed = |stage: &str, error: vk::Result| {
            RenderError::Input(format!("DMA-BUF Vulkan {stage}: {error}"))
        };
        let layouts = [vk::SubresourceLayout {
            row_pitch: key.pitch.into(),
            ..Default::default()
        }];
        let mut external = vk::ExternalMemoryImageCreateInfo::default().handle_types(handle);
        let mut modifier = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(key.modifier)
            .plane_layouts(&layouts);
        let desc = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(key.plane.formats().1)
            .extent(vk::Extent3D {
                width: key.extent[0],
                height: key.extent[1],
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut external)
            .push_next(&mut modifier);
        // SAFETY: The driver reported this exact single-plane description importable.
        let image = unsafe { device.create_image(&desc, None) }
            .map_err(|error| failed("create image", error))?;
        let mut owned = Self {
            device: device.clone(),
            image,
            memory: vk::DeviceMemory::null(),
        };
        // SAFETY: The image was just created on this device.
        let requirements = unsafe { device.get_image_memory_requirements(image) };
        let offset = u64::from(key.offset);
        if !offset.is_multiple_of(requirements.alignment) || offset + requirements.size > size {
            return Err(RenderError::Input(format!(
                "Vulkan needs {} bytes aligned to {} at offset {offset} of a DMA-BUF of {size}",
                requirements.size, requirements.alignment
            )));
        }
        let external_memory =
            ash::khr::external_memory_fd::Device::new(hal.shared_instance().raw_instance(), device);
        let mut properties = vk::MemoryFdPropertiesKHR::default();
        // SAFETY: DMA-BUF import is enabled on this device and the descriptor is live.
        unsafe {
            external_memory.get_memory_fd_properties(handle, fd.as_raw_fd(), &mut properties)
        }
        .map_err(|error| failed("fd properties", error))?;
        let memory_types = requirements.memory_type_bits & properties.memory_type_bits;
        if memory_types == 0 {
            return Err(RenderError::Input(
                "DMA-BUF has no memory type compatible with its image".into(),
            ));
        }
        let imported = duplicate(fd)?;
        let mut import = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(handle)
            .fd(imported.as_raw_fd());
        let allocate = vk::MemoryAllocateInfo::default()
            .allocation_size(size)
            .memory_type_index(memory_types.trailing_zeros())
            .push_next(&mut import);
        // SAFETY: The driver allows this memory type for both the descriptor and
        // the image, and the allocation is the object itself.
        owned.memory = unsafe { device.allocate_memory(&allocate, None) }
            .map_err(|error| failed("allocate imported memory", error))?;
        // Vulkan consumed the duplicate on success and leaves it to us on failure.
        let _ = imported.into_raw_fd();
        // SAFETY: Both handles belong to this device, the offset is aligned and
        // the image ends within the memory.
        unsafe { device.bind_image_memory(image, owned.memory, offset) }
            .map_err(|error| failed("bind imported memory", error))?;
        Ok(owned)
    }
}

/// # Safety
/// The fd and key must describe the same initialized, synchronized DMA-BUF plane.
/// The Vulkan adapter must support this exact single-plane image description.
unsafe fn import_texture(
    gpu: &Gpu,
    fd: BorrowedFd<'_>,
    key: &ImportKey,
) -> Result<ImportedPlane<wgpu::Texture>, RenderError> {
    let label = "video DMA-BUF plane";
    let pinned = duplicate(fd)?;
    let bytes = rustix::fs::fstat(fd)
        .ok()
        .and_then(|stat| u64::try_from(stat.st_size).ok())
        .ok_or_else(|| RenderError::Input("DMA-BUF size".into()))?;
    let (format, _) = key.plane.formats();
    let size = wgpu::Extent3d {
        width: key.extent[0],
        height: key.extent[1],
        depth_or_array_layers: 1,
    };
    let texture = {
        // SAFETY: Borrow the device only for the HAL import, with wgpu retaining ownership.
        let device = unsafe { gpu.device.as_hal::<Vulkan>() }
            .ok_or_else(|| RenderError::Input("Vulkan DMA-BUF device unavailable".into()))?;
        let desc = wgpu::hal::TextureDescriptor {
            label: Some(label),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUses::RESOURCE,
            memory_flags: wgpu::hal::MemoryFlags::empty(),
            view_formats: Vec::new(),
        };
        // SAFETY: `query_support` accepted this description, and the caller
        // vouches for the DMA-BUF and its layout.
        unsafe { import_image(&device, fd, bytes, key, &desc, vk::ImageUsageFlags::SAMPLED) }?
    };
    let desc = wgpu::TextureDescriptor {
        label: Some(label),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    };
    // SAFETY: Import used this device and an equivalent HAL descriptor. The
    // exporter initialized the memory; the new VkImage starts in UNDEFINED.
    // UNINITIALIZED tracks that layout; create_texture_from_hal skips zeroing.
    let texture = unsafe {
        gpu.device.create_texture_from_hal::<Vulkan>(
            texture,
            &desc,
            wgpu::TextureUses::UNINITIALIZED,
        )
    };
    Ok(ImportedPlane {
        image: texture,
        _fd: pinned,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::Cell,
        sync::atomic::{AtomicUsize, Ordering},
    };

    const Y: PlaneFormat = PlaneFormat::Luma(Yuv420Format::Nv12);
    const UV: PlaneFormat = PlaneFormat::Chroma(Yuv420Format::Nv12);

    struct Lease(Arc<AtomicUsize>);
    impl Drop for Lease {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    #[ignore = "requires Vulkan"]
    fn surface_returns_after_its_last_submission_and_replacement() {
        let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
        let releases = Arc::new(AtomicUsize::new(0));
        let released = || releases.load(Ordering::Relaxed);
        let shown = SurfaceLease::new(Box::new(Lease(Arc::clone(&releases))));
        for _ in 0..2 {
            gpu.queue.submit([]);
            shown.clone().release_after_submitted(&gpu.queue);
        }
        gpu.device
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        assert_eq!(released(), 0, "the frame is still shown");
        gpu.queue.submit([]);
        shown.clone().release_after_submitted(&gpu.queue);
        drop(shown);
        gpu.device
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        assert_eq!(released(), 1, "replaced and no longer sampled");
    }

    #[derive(Default)]
    struct BindCounts {
        created: Cell<usize>,
        dropped: Cell<usize>,
    }

    impl BindCounts {
        fn bind<'a>(
            &'a self,
            cache: &mut ImportCache<(), TestBind<'a>>,
            pair: ImportedPair,
            layout: usize,
        ) -> usize {
            cache
                .bind(
                    pair,
                    |bind| bind.layout == layout,
                    |_, _| {
                        let serial = self.created.get() + 1;
                        self.created.set(serial);
                        Ok(TestBind {
                            serial,
                            layout,
                            dropped: &self.dropped,
                        })
                    },
                )
                .unwrap()
                .serial
        }
    }

    struct TestBind<'a> {
        serial: usize,
        layout: usize,
        dropped: &'a Cell<usize>,
    }

    impl Drop for TestBind<'_> {
        fn drop(&mut self) {
            self.dropped.set(self.dropped.get() + 1);
        }
    }

    fn key(surface: usize, plane: PlaneFormat) -> ImportKey {
        ImportKey {
            dev: 0,
            ino: surface.try_into().unwrap(),
            offset: 0,
            pitch: 128,
            modifier: 0,
            extent: [128, 128],
            plane,
        }
    }

    fn import_plane(
        cache: &mut ImportCache<(), TestBind<'_>>,
        surface: usize,
        plane: PlaneFormat,
    ) -> u64 {
        cache.import(key(surface, plane), |_| Ok(())).unwrap()
    }

    fn import_pair(cache: &mut ImportCache<(), TestBind<'_>>, surface: usize) -> ImportedPair {
        cache
            .import_frame(key(surface, Y), key(surface, UV), |_| Ok(()))
            .unwrap()
    }

    #[test]
    fn only_the_proprietary_nvidia_driver_binds_tiled_planes_at_their_offset() {
        const TILED: u64 = 0x0300_0000_0060_6014;
        let nvidia = vk::DriverId::NVIDIA_PROPRIETARY;
        assert_eq!(
            PlaneOffset::choose(nvidia, TILED, 65536),
            PlaneOffset::Binding
        );
        for (driver, modifier, offset) in [
            (nvidia, TILED, 0),
            (nvidia, LINEAR, 65536),
            (vk::DriverId::MESA_RADV, TILED, 65536),
            (vk::DriverId::AMD_OPEN_SOURCE, TILED, 65536),
            (vk::DriverId::INTEL_OPEN_SOURCE_MESA, TILED, 65536),
            (vk::DriverId::MESA_NVK, TILED, 65536),
            (vk::DriverId::default(), TILED, 65536),
        ] {
            assert_eq!(
                PlaneOffset::choose(driver, modifier, offset),
                PlaneOffset::Layout,
                "{driver:?} {modifier:#x} {offset}"
            );
        }
    }

    #[test]
    fn p010_planes_import_as_16_bit_unorm_with_two_bytes_per_sample() {
        use Yuv420Format::{Nv12, P010};
        for (plane, texture, vulkan, bytes) in [
            (Y, wgpu::TextureFormat::R8Unorm, vk::Format::R8_UNORM, 1),
            (UV, wgpu::TextureFormat::Rg8Unorm, vk::Format::R8G8_UNORM, 2),
            (
                PlaneFormat::Luma(P010),
                wgpu::TextureFormat::R16Unorm,
                vk::Format::R16_UNORM,
                2,
            ),
            (
                PlaneFormat::Chroma(P010),
                wgpu::TextureFormat::Rg16Unorm,
                vk::Format::R16G16_UNORM,
                4,
            ),
        ] {
            assert_eq!(plane.formats(), (texture, vulkan), "{plane:?}");
            assert_eq!(plane.bytes_per_pixel(), bytes, "{plane:?}");
        }
        let bgra = PlaneFormat::Bgra;
        assert_eq!(
            bgra.formats(),
            (wgpu::TextureFormat::Bgra8Unorm, vk::Format::B8G8R8A8_UNORM)
        );
        assert_eq!(bgra.bytes_per_pixel(), 4);
        assert_eq!(Y, PlaneFormat::Luma(Nv12));
    }

    #[test]
    fn smaller_replacement_pool_releases_old_imports() {
        let counts = BindCounts::default();
        let mut cache = ImportCache::new();
        let old_surfaces = CACHE_ENTRIES / 2;
        let new_surfaces = 8;
        for surface in 0..old_surfaces {
            let pair = import_pair(&mut cache, surface);
            counts.bind(&mut cache, pair, 0);
        }

        for frame in 0..=STALE_FRAMES {
            if frame == STALE_FRAMES {
                assert_eq!(
                    counts.dropped.get(),
                    old_surfaces - 1,
                    "the last old surface is still cached at the age limit"
                );
            }
            let surface = old_surfaces + frame % new_surfaces;
            let pair = import_pair(&mut cache, surface);
            assert_eq!(
                counts.bind(&mut cache, pair, 0),
                surface + 1,
                "frame {frame}"
            );
        }

        assert_eq!(
            cache.planes.len(),
            2 * new_surfaces,
            "only new planes remain"
        );
        assert_eq!(cache.binds.len(), new_surfaces, "only new bindings remain");
        assert_eq!(
            counts.dropped.get(),
            old_surfaces,
            "all old bindings were dropped"
        );
        assert_eq!(
            counts.created.get(),
            old_surfaces + new_surfaces,
            "new bindings were reused"
        );
    }

    #[test]
    fn frame_aging_keeps_full_surface_ring_cached() {
        let counts = BindCounts::default();
        let mut cache = ImportCache::new();
        let surfaces = CACHE_ENTRIES / 2;
        for frame in 0..(3 * STALE_FRAMES) {
            let surface = frame % surfaces;
            let pair = import_pair(&mut cache, surface);
            assert_eq!(
                counts.bind(&mut cache, pair, 0),
                surface + 1,
                "frame {frame}"
            );
        }

        assert_eq!(
            counts.created.get(),
            surfaces,
            "each binding was created once"
        );
        assert_eq!(counts.dropped.get(), 0, "all bindings are still live");
    }

    #[test]
    fn bindings_distinguish_pairs_with_shared_y_plane() {
        let counts = BindCounts::default();
        let mut cache = ImportCache::new();
        let y = import_plane(&mut cache, 0, Y);
        let pair_a = ImportedPair {
            y,
            uv: import_plane(&mut cache, 0, UV),
        };
        let pair_b = ImportedPair {
            y,
            uv: import_plane(&mut cache, 1, UV),
        };

        let serial_a = counts.bind(&mut cache, pair_a, 0);
        let serial_b = counts.bind(&mut cache, pair_b, 0);
        assert_ne!(
            serial_a, serial_b,
            "different UV planes need distinct bindings"
        );
        assert_eq!(counts.bind(&mut cache, pair_a, 0), serial_a, "pair A hit");
        assert_eq!(counts.bind(&mut cache, pair_b, 0), serial_b, "pair B hit");
        assert_eq!(counts.created.get(), 2, "both bindings were reused");
        assert_eq!(counts.dropped.get(), 0, "both bindings are live");

        // Keep both planes of B recent so UV0 is the first plane evicted.
        for surface in 2..CACHE_ENTRIES {
            import_plane(&mut cache, 0, Y);
            import_plane(&mut cache, 1, UV);
            import_plane(&mut cache, surface, Y);
        }
        assert_eq!(counts.dropped.get(), 1, "evicting UV0 drops binding A");

        let surviving_pair = ImportedPair {
            y: import_plane(&mut cache, 0, Y),
            uv: import_plane(&mut cache, 1, UV),
        };
        assert_eq!(surviving_pair, pair_b, "B keeps its Y and UV import IDs");
        assert_ne!(
            import_plane(&mut cache, 0, UV),
            pair_a.uv,
            "UV0 was evicted"
        );
        assert_eq!(
            counts.bind(&mut cache, surviving_pair, 0),
            serial_b,
            "binding B survived eviction of UV0"
        );
        assert_eq!(counts.created.get(), 2, "binding B was reused");
        assert_eq!(counts.dropped.get(), 1, "only binding A was dropped");
    }

    #[test]
    fn evicting_either_plane_drops_binding_and_reimport_rebinds() {
        for (evicted, kept) in [(Y, UV), (UV, Y)] {
            let counts = BindCounts::default();
            let mut cache = ImportCache::new();
            let pair = import_pair(&mut cache, 0);
            assert_eq!(counts.bind(&mut cache, pair, 0), 1);
            import_plane(&mut cache, 0, kept);

            for surface in 1..CACHE_ENTRIES {
                import_plane(&mut cache, surface, Y);
            }
            assert_eq!(counts.dropped.get(), 1, "evicted {evicted:?}");

            // Keep the surviving plane recent while the other is imported again.
            import_plane(&mut cache, 0, kept);
            let reimported = import_pair(&mut cache, 0);
            if evicted == Y {
                assert_ne!(reimported.y, pair.y);
                assert_eq!(reimported.uv, pair.uv);
            } else {
                assert_eq!(reimported.y, pair.y);
                assert_ne!(reimported.uv, pair.uv);
            }
            assert_eq!(counts.bind(&mut cache, reimported, 0), 2);
        }
    }

    #[test]
    fn clearing_imports_drops_all_bindings() {
        let counts = BindCounts::default();
        let mut cache = ImportCache::new();
        for surface in 0..3 {
            let pair = import_pair(&mut cache, surface);
            counts.bind(&mut cache, pair, 0);
        }

        cache.clear();

        assert!(cache.planes.is_empty());
        assert!(cache.binds.is_empty());
        assert_eq!(counts.dropped.get(), 3);
    }

    #[test]
    fn oversized_surface_ring_keeps_only_current_bindings() {
        let counts = BindCounts::default();
        let mut cache = ImportCache::new();
        let limit = CACHE_ENTRIES / 2;
        let surfaces = limit + 1;
        let mut previous_pairs = vec![None; surfaces];
        for frame in 0..(4 * surfaces) {
            let surface = frame % surfaces;
            let pair = import_pair(&mut cache, surface);
            if let Some(previous) = previous_pairs[surface].replace(pair) {
                assert_ne!(pair.y, previous.y, "frame {frame}");
                assert_ne!(pair.uv, previous.uv, "frame {frame}");
            }
            assert_eq!(counts.bind(&mut cache, pair, 0), frame + 1);
            assert_eq!(
                counts.created.get() - counts.dropped.get(),
                (frame + 1).min(limit)
            );
        }
        drop(cache);
        assert_eq!(counts.created.get(), counts.dropped.get());
    }

    #[test]
    fn binding_limit_evicts_oldest_layout_for_live_pair() {
        let counts = BindCounts::default();
        let mut cache = ImportCache::new();
        let pair = import_pair(&mut cache, 0);
        let limit = CACHE_ENTRIES / 2;
        for layout in 0..limit {
            assert_eq!(counts.bind(&mut cache, pair, layout), layout + 1);
        }
        assert_eq!(counts.bind(&mut cache, pair, 0), 1);
        assert_eq!(counts.bind(&mut cache, pair, limit), limit + 1);
        assert_eq!(counts.dropped.get(), 1);
        assert_eq!(counts.bind(&mut cache, pair, 1), 2);
        assert_eq!(counts.bind(&mut cache, pair, 0), limit + 2);
        assert_eq!(cache.binds.len(), limit);
        assert_eq!(counts.dropped.get(), 2);
    }

    #[test]
    fn failed_bind_creation_is_retried() {
        let counts = BindCounts::default();
        let mut cache = ImportCache::new();
        let pair = import_pair(&mut cache, 0);
        let mut attempts = 0;
        let result = cache.bind(
            pair,
            |bind| bind.layout == 0,
            |_, _| {
                attempts += 1;
                Err(RenderError::Input("injected bind failure".into()))
            },
        );
        assert!(
            matches!(result, Err(RenderError::Input(message)) if message == "injected bind failure")
        );
        assert_eq!(attempts, 1);
        assert!(cache.binds.is_empty());

        let pair = import_pair(&mut cache, 0);
        assert_eq!(counts.bind(&mut cache, pair, 0), 1);
        assert_eq!(counts.bind(&mut cache, pair, 0), 1);
        assert_eq!(counts.created.get(), 1);
    }
}
