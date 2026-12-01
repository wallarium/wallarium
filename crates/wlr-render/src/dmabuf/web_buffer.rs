//! Validated LINEAR BGRA plane imports and Vulkan ownership transfers.

use std::{
    fs::File,
    io::Read,
    ops::Range,
    os::fd::{AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd},
};

use ash::vk;
use rustix::fs::{SeekFrom, seek};
use wgpu::hal::{api::Vulkan, vulkan};

use super::{DmabufBgra, duplicate};
use crate::RenderError;

const HANDLE_TYPE: vk::ExternalMemoryHandleTypeFlags =
    vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;
const BUFFER_USAGE: vk::BufferUsageFlags = vk::BufferUsageFlags::TRANSFER_SRC;
const BGRA_BYTES: u32 = 4;
const ALLOCATION_ALIGNMENT: u64 = 2 * 1024 * 1024;
const MIN_ALLOCATION_PADDING: u64 = 4 * 1024 * 1024;
const MAX_DMA_BUF_SIZE: u64 = 64 * 1024 * 1024;

struct Layout {
    extent: [u32; 2],
    offset: u32,
    stride: u32,
}

impl Layout {
    fn validate(frame: DmabufBgra<'_>, max_side: u32) -> Result<Self, RenderError> {
        let [width, height] = frame.extent;
        if frame.modifier != 0 {
            return Err(RenderError::Input(format!(
                "Web BGRA DMA-BUF requires LINEAR modifier, got {:#x}",
                frame.modifier
            )));
        }
        if width == 0 || height == 0 || width > max_side || height > max_side {
            return Err(RenderError::Input("invalid Web BGRA DMA-BUF extent".into()));
        }
        let row_bytes = width
            .checked_mul(BGRA_BYTES)
            .ok_or_else(|| RenderError::Input("Web BGRA DMA-BUF row size overflow".into()))?;
        let stride = frame.plane.pitch;
        let offset = frame.plane.offset;
        if stride < row_bytes
            || stride > i32::MAX as u32 // Vulkan limits VkBufferImageCopy row bytes.
            || !stride.is_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
            || !offset.is_multiple_of(BGRA_BYTES)
        {
            return Err(RenderError::Input(format!(
                "unsupported layout for Web BGRA DMA-BUF: offset {offset}, stride {stride}, row size {row_bytes}"
            )));
        }
        Ok(Self {
            extent: frame.extent,
            offset,
            stride,
        })
    }

    fn copy_range(&self) -> Range<u64> {
        let [width, height] = self.extent;
        let start = u64::from(self.offset);
        // The final row contributes only its pixels. width * 4 <= stride, so
        // the end is at most offset + stride * height, which fits in u64.
        let end = start
            + u64::from(self.stride) * u64::from(height - 1)
            + u64::from(width) * u64::from(BGRA_BYTES);
        start..end
    }

    fn copy_layout(&self, bind_offset: u64) -> wgpu::TexelCopyBufferLayout {
        wgpu::TexelCopyBufferLayout {
            offset: u64::from(self.offset) - bind_offset,
            bytes_per_row: Some(self.stride),
            rows_per_image: Some(self.extent[1]),
        }
    }

    fn validate_size(&self, size: u64, max_buffer_size: u64) -> Result<(), RenderError> {
        let range = self.copy_range();
        if range.end > size {
            return Err(RenderError::Input(format!(
                "Web BGRA DMA-BUF pixels end at {}, beyond buffer size {size}",
                range.end
            )));
        }
        let layout_size =
            u64::from(self.offset) + u64::from(self.stride) * u64::from(self.extent[1]);
        // GBM can round the allocation height as well as the byte size. Allow
        // 25% headroom (at least 4 MiB) before rounding to 2 MiB, with a hard
        // import cap. The i32 stride bound leaves room for this arithmetic in u64.
        let padding = (layout_size / 4).max(MIN_ALLOCATION_PADDING);
        let padded_size = (layout_size + padding).next_multiple_of(ALLOCATION_ALIGNMENT);
        let max_size = padded_size.min(MAX_DMA_BUF_SIZE);
        if size > max_size {
            return Err(RenderError::Input(format!(
                "Web BGRA DMA-BUF size {size} exceeds the {max_size}-byte limit for a {layout_size}-byte layout"
            )));
        }
        let frame_size = range.end - range.start;
        if frame_size > max_buffer_size {
            return Err(RenderError::Input(format!(
                "Web BGRA DMA-BUF frame needs {frame_size} bytes, device limit is {max_buffer_size}"
            )));
        }
        Ok(())
    }
}

pub(super) struct WebBufferSource<'a> {
    fd: BorrowedFd<'a>,
    layout: Layout,
    size: u64,
    max_buffer_size: u64,
}

impl<'a> WebBufferSource<'a> {
    pub(super) fn validate(
        frame: DmabufBgra<'a>,
        max_side: u32,
        max_buffer_size: u64,
    ) -> Result<Self, RenderError> {
        let layout = Layout::validate(frame, max_side)?;
        let fd = frame.plane.fd;
        // Use the exporter marker in kernel fdinfo. A pathname alone can look
        // like a DMA-BUF symlink target even for an ordinary file.
        let mut info = Vec::new();
        File::open(format!("/proc/self/fdinfo/{}", fd.as_raw_fd()))
            .and_then(|file| file.take(4096).read_to_end(&mut info))
            .map_err(|error| RenderError::Input(format!("Web BGRA DMA-BUF fdinfo: {error}")))?;
        if !info
            .split(|&byte| byte == b'\n')
            .any(|line| line.starts_with(b"exp_name:"))
        {
            return Err(RenderError::Input("Web BGRA fd is not a DMA-BUF".into()));
        }
        let size = seek(fd, SeekFrom::End(0))
            .map_err(|error| RenderError::Input(format!("Web BGRA DMA-BUF lseek: {error}")))?;
        layout.validate_size(size, max_buffer_size)?;
        Ok(Self {
            fd,
            layout,
            size,
            max_buffer_size,
        })
    }
}

#[derive(Debug)]
pub(super) struct WebBufferSupport {
    memory: vk::PhysicalDeviceMemoryProperties,
    dedicated_only: bool,
}

impl WebBufferSupport {
    pub(super) fn query(device: &wgpu::Device) -> Result<Self, RenderError> {
        // SAFETY: Query the capabilities of the physical device behind this live HAL guard.
        let hal = unsafe { device.as_hal::<Vulkan>() }
            .ok_or_else(|| RenderError::Input("Web GPU slots require a Vulkan device".into()))?;
        let shared = hal.shared_instance();
        let instance = shared.raw_instance();
        let physical = hal.raw_physical_device();
        // SAFETY: The HAL guard keeps the instance and its physical device live.
        let properties = unsafe { instance.get_physical_device_properties(physical) };
        if shared.instance_api_version() < vk::API_VERSION_1_1
            || properties.api_version < vk::API_VERSION_1_1
        {
            return Err(RenderError::Input(
                "Web GPU slots require Vulkan 1.1".into(),
            ));
        }
        let info = vk::PhysicalDeviceExternalBufferInfo::default()
            .handle_type(HANDLE_TYPE)
            .usage(BUFFER_USAGE);
        let mut properties = vk::ExternalBufferProperties::default();
        // SAFETY: Vulkan 1.1 is available and both structures live through the query.
        unsafe {
            instance.get_physical_device_external_buffer_properties(
                physical,
                &info,
                &mut properties,
            )
        };
        let external = properties.external_memory_properties;
        if !external
            .external_memory_features
            .contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE)
            || !external.compatible_handle_types.contains(HANDLE_TYPE)
        {
            return Err(RenderError::Input(
                "Vulkan cannot import DMA-BUF buffers as transfer sources".into(),
            ));
        }
        // SAFETY: The physical device is live under the same HAL guard.
        let memory = unsafe { instance.get_physical_device_memory_properties(physical) };
        Ok(Self {
            memory,
            dedicated_only: external
                .external_memory_features
                .contains(vk::ExternalMemoryFeatureFlags::DEDICATED_ONLY),
        })
    }

    fn memory_type(&self, bits: u32, size: u64) -> Result<u32, RenderError> {
        (0..self.memory.memory_type_count)
            .filter(|&index| {
                let kind = self.memory.memory_types[index as usize];
                bits & (1 << index) != 0
                    && !kind
                        .property_flags
                        .contains(vk::MemoryPropertyFlags::PROTECTED)
                    && size <= self.memory.memory_heaps[kind.heap_index as usize].size
            })
            .min_by_key(|&index| {
                !self.memory.memory_types[index as usize]
                    .property_flags
                    .contains(vk::MemoryPropertyFlags::HOST_COHERENT)
            })
            .ok_or_else(|| {
                RenderError::Input("Web BGRA DMA-BUF has no compatible Vulkan memory type".into())
            })
    }
}

/// Owns the buffer and its bound memory, including during a partially failed import.
struct VulkanBuffer {
    device: ash::Device,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
}

impl Drop for VulkanBuffer {
    fn drop(&mut self) {
        // SAFETY: The buffer and (possibly null) memory belong to this live
        // device. wgpu defers dropping the HAL buffer until the submission
        // that tracks the copy has finished.
        unsafe {
            self.device.destroy_buffer(self.buffer, None);
            self.device.free_memory(self.memory, None);
        }
    }
}

impl VulkanBuffer {
    fn unbound(
        device: &ash::Device,
        size: u64,
    ) -> Result<(Self, vk::MemoryRequirements, bool), RenderError> {
        let mut external = vk::ExternalMemoryBufferCreateInfo::default().handle_types(HANDLE_TYPE);
        let desc = vk::BufferCreateInfo::default()
            .size(size)
            .usage(BUFFER_USAGE)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .push_next(&mut external);
        // SAFETY: The size is nonzero and within the device limit, and the
        // external transfer-source buffer description passed the support query.
        let buffer = unsafe { device.create_buffer(&desc, None) }
            .map_err(|error| vulkan_error("create buffer", error))?;
        let owned = Self {
            device: device.clone(),
            buffer,
            memory: vk::DeviceMemory::null(),
        };

        let mut dedicated = vk::MemoryDedicatedRequirements::default();
        let mut requirements = vk::MemoryRequirements2::default().push_next(&mut dedicated);
        let info = vk::BufferMemoryRequirementsInfo2::default().buffer(buffer);
        // SAFETY: This unbound buffer was just created on the Vulkan 1.1
        // device, and the writable output chain is live for the query.
        unsafe { device.get_buffer_memory_requirements2(&info, &mut requirements) };
        Ok((
            owned,
            requirements.memory_requirements,
            dedicated.requires_dedicated_allocation != 0,
        ))
    }

    fn import(
        hal: &vulkan::Device,
        source: &WebBufferSource<'_>,
        support: &WebBufferSupport,
    ) -> Result<(Self, u64), RenderError> {
        let device = hal.raw_device();
        let external_memory =
            ash::khr::external_memory_fd::Device::new(hal.shared_instance().raw_instance(), device);
        let mut fd_properties = vk::MemoryFdPropertiesKHR::default();
        // SAFETY: The feature enabled external_memory_fd and the kernel
        // identified this live fd as DMA-BUF before we entered Vulkan.
        unsafe {
            external_memory.get_memory_fd_properties(
                HANDLE_TYPE,
                source.fd.as_raw_fd(),
                &mut fd_properties,
            )
        }
        .map_err(|error| vulkan_error("fd properties", error))?;

        let range = source.layout.copy_range();
        let mut bind_offset = range.start;
        let (mut owned, mut requirements, mut dedicated) =
            Self::unbound(device, range.end - range.start)?;
        if bind_offset != 0
            && (support.dedicated_only
                || dedicated
                || !bind_offset.is_multiple_of(requirements.alignment)
                || requirements.size > source.size - bind_offset)
        {
            // A texel-aligned copy offset need not meet Vulkan's bind alignment.
            // A dedicated allocation also requires binding at zero. Keep the
            // prefix in the wrapper in those cases, but exclude it from the copy.
            if range.end > source.max_buffer_size {
                return Err(RenderError::Input(format!(
                    "Web BGRA DMA-BUF buffer bound at zero needs {} bytes, device limit is {}",
                    range.end, source.max_buffer_size
                )));
            }
            drop(owned);
            (owned, requirements, dedicated) = Self::unbound(device, range.end)?;
            bind_offset = 0;
        }
        let allocation_size = bind_offset + requirements.size;
        if allocation_size > source.size {
            return Err(RenderError::Input(format!(
                "Vulkan needs {allocation_size} bytes for the Web BGRA DMA-BUF buffer, DMA-BUF has {}",
                source.size
            )));
        }
        let memory_type = support.memory_type(
            requirements.memory_type_bits & fd_properties.memory_type_bits,
            allocation_size,
        )?;
        let imported_fd = duplicate(source.fd)?.into_raw_fd();
        let mut import = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(HANDLE_TYPE)
            .fd(imported_fd);
        let mut dedicated_info = vk::MemoryDedicatedAllocateInfo::default().buffer(owned.buffer);
        let mut allocate = vk::MemoryAllocateInfo::default()
            .allocation_size(allocation_size)
            .memory_type_index(memory_type)
            .push_next(&mut import);
        if support.dedicated_only || dedicated {
            allocate = allocate.push_next(&mut dedicated_info);
        }

        // SAFETY: Vulkan reported this memory type for both the DMA-BUF and the
        // buffer. The allocation meets the requirements, fits in the DMA-BUF,
        // and names the matching buffer when dedicated allocation is required.
        owned.memory = match unsafe { device.allocate_memory(&allocate, None) } {
            Ok(memory) => memory,
            Err(error) => {
                // SAFETY: Vulkan consumes the duplicate only on success, so
                // the raw fd is still live and uniquely owned on failure.
                drop(unsafe { OwnedFd::from_raw_fd(imported_fd) });
                return Err(vulkan_error("allocate imported memory", error));
            }
        };
        // SAFETY: Both handles were created on this device. The allocation
        // covers the required range at this aligned offset. Dedicated binds use zero.
        unsafe { device.bind_buffer_memory(owned.buffer, owned.memory, bind_offset) }
            .map_err(|error| vulkan_error("bind imported memory", error))?;
        Ok((owned, bind_offset))
    }
}

fn vulkan_error(stage: &str, error: vk::Result) -> RenderError {
    RenderError::Input(format!("Web BGRA DMA-BUF Vulkan {stage}: {error}"))
}

#[derive(Debug)]
pub(super) struct ImportedWebBuffer {
    buffer: wgpu::Buffer,
    raw: vk::Buffer,
    copy_layout: wgpu::TexelCopyBufferLayout,
}

impl Drop for ImportedWebBuffer {
    fn drop(&mut self) {
        // After a successful wait this destroys the Vulkan import immediately,
        // even if a wgpu tracker still references the buffer. On timeout, wgpu
        // defers destruction to the submission that tracked the copy.
        self.buffer.destroy();
    }
}

impl ImportedWebBuffer {
    /// # Safety
    /// The caller must hold the callback lease and order producer writes before
    /// the copy according to the DMA-BUF fence and foreign queue protocol.
    /// Support must come from this device with DMA-BUF import enabled.
    pub(super) unsafe fn import(
        device: &wgpu::Device,
        source: &WebBufferSource<'_>,
        support: &WebBufferSupport,
    ) -> Result<Self, RenderError> {
        let (owned, bind_offset) = {
            // SAFETY: Use the device only while its HAL guard is live.
            let hal = unsafe { device.as_hal::<Vulkan>() }
                .ok_or_else(|| RenderError::Input("Web Vulkan device unavailable".into()))?;
            VulkanBuffer::import(&hal, source, support)?
        };
        let raw = owned.buffer;
        let range = source.layout.copy_range();
        let copy_layout = source.layout.copy_layout(bind_offset);
        // SAFETY: The callback owns the buffer and its memory until all HAL
        // uses complete. wgpu only uses this buffer as an unmapped copy source.
        let hal = unsafe {
            vulkan::Buffer::from_raw_externally_owned(raw, Box::new(move || drop(owned)))
        };
        // SAFETY: The kernel identified the fd as a DMA-BUF. The host checked
        // its size, the BGRA layout, and the Vulkan memory type and binding.
        // wgpu-core 30 treats the whole wrapper as initialized (tracker size 0).
        // Its only use is the bounded GPU copy of pixel rows into our slot
        // texture, so it never reads padding or the prefix of a zero-based bind.
        // The producer is untrusted: pixel values and stability during the copy
        // are unverified. Concurrent writes can yield arbitrary or torn pixels
        // in this frame, which the producer could already draw. The copy cannot
        // touch host memory or other resources outside the source and slot.
        let buffer = unsafe {
            device.create_buffer_from_hal::<Vulkan>(
                hal,
                &wgpu::BufferDescriptor {
                    label: Some("Web BGRA DMA-BUF"),
                    size: range.end - bind_offset,
                    usage: wgpu::BufferUsages::COPY_SRC,
                    mapped_at_creation: false,
                },
            )
        };
        Ok(Self {
            buffer,
            raw,
            copy_layout,
        })
    }

    pub(super) fn copy_source(&self) -> wgpu::TexelCopyBufferInfo<'_> {
        wgpu::TexelCopyBufferInfo {
            buffer: &self.buffer,
            layout: self.copy_layout,
        }
    }

    /// # Safety
    /// Use the buffer's device. Submit both command buffers in the same batch
    /// as a wgpu copy that tracks this buffer, with the copy between them.
    /// The producer lease covers the copy range through release.
    pub(super) unsafe fn ownership_commands(
        &self,
        device: &wgpu::Device,
    ) -> Result<[wgpu::CommandBuffer; 2], RenderError> {
        // SAFETY: Only read the raw handle and queue family under the live guard.
        let hal = unsafe { device.as_hal::<Vulkan>() }
            .ok_or_else(|| RenderError::Input("Web Vulkan device unavailable".into()))?;
        let queue_family = hal.queue_family_index();
        let foreign = vk::QUEUE_FAMILY_FOREIGN_EXT;
        let range = vk::BufferMemoryBarrier::default()
            .buffer(self.raw)
            .offset(self.copy_layout.offset)
            .size(vk::WHOLE_SIZE);

        let mut acquire = device.create_command_encoder(&Default::default());
        let mut release = device.create_command_encoder(&Default::default());
        let record = |encoder: &mut wgpu::CommandEncoder, src, dst, barrier| {
            // SAFETY: These encoders are dedicated to raw recording. The buffer
            // is live and bound on this device, the range is validated, and
            // FOREIGN is enabled. Only the encoder's Vulkan recording handle is used.
            unsafe {
                encoder.as_hal_mut::<Vulkan, _, _>(|encoder| {
                    let encoder = encoder.ok_or_else(|| {
                        RenderError::Input("Web Vulkan ownership encoder unavailable".into())
                    })?;
                    hal.raw_device().cmd_pipeline_barrier(
                        encoder.raw_handle(),
                        src,
                        dst,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[barrier],
                        &[],
                    );
                    Ok(())
                })
            }
        };
        // Foreign writes can change the payload on every lease. Include the
        // generic read scope for drivers such as ANV that invalidate only the
        // sampler cache for a transfer-read scope on the graphics queue.
        record(
            &mut acquire,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::PipelineStageFlags::TRANSFER,
            range
                .src_queue_family_index(foreign)
                .dst_queue_family_index(queue_family)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ | vk::AccessFlags::MEMORY_READ),
        )?;
        record(
            &mut release,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::BOTTOM_OF_PIPE,
            range
                .src_queue_family_index(queue_family)
                .dst_queue_family_index(foreign)
                .src_access_mask(vk::AccessFlags::TRANSFER_READ),
        )?;
        drop(hal);
        Ok([acquire.finish(), release.finish()])
    }
}

#[cfg(test)]
mod tests {
    use std::os::{fd::AsFd, unix::net::UnixStream};

    use rustix::fs::{MemfdFlags, ftruncate, memfd_create};

    use super::*;
    use crate::dmabuf::DmabufPlane;

    #[test]
    fn import_prefers_coherent_memory_within_the_compatible_types() {
        let mut memory = vk::PhysicalDeviceMemoryProperties {
            memory_type_count: 4,
            memory_heap_count: 2,
            ..Default::default()
        };
        memory.memory_heaps[0].size = 4096;
        memory.memory_heaps[1].size = 256;
        let coherent =
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        memory.memory_types[..4].copy_from_slice(&[
            vk::MemoryType {
                property_flags: vk::MemoryPropertyFlags::DEVICE_LOCAL,
                heap_index: 0,
            },
            vk::MemoryType {
                property_flags: coherent,
                heap_index: 1,
            },
            vk::MemoryType {
                property_flags: coherent,
                heap_index: 0,
            },
            vk::MemoryType {
                property_flags: vk::MemoryPropertyFlags::PROTECTED,
                heap_index: 0,
            },
        ]);
        let support = WebBufferSupport {
            memory,
            dedicated_only: false,
        };

        assert_eq!(support.memory_type(0b1111, 1024).unwrap(), 2);
        assert_eq!(support.memory_type(0b1011, 1024).unwrap(), 0);
        assert!(support.memory_type(0b1010, 1024).is_err());
    }

    fn memfd() -> OwnedFd {
        let fd = memfd_create(c"wlr-bgra-layout-test", MemfdFlags::CLOEXEC).unwrap();
        ftruncate(&fd, 4096).unwrap();
        fd
    }

    fn frame(fd: BorrowedFd<'_>) -> DmabufBgra<'_> {
        DmabufBgra {
            extent: [4, 2],
            modifier: 0,
            plane: DmabufPlane {
                fd,
                offset: 4,
                pitch: 256,
            },
        }
    }

    #[test]
    fn rejects_non_dma_buf_fds_before_vulkan() {
        let memfd = memfd();
        let file = File::open(std::env::current_exe().unwrap()).unwrap();
        let (socket, _) = UnixStream::pair().unwrap();
        assert!(file.metadata().unwrap().len() >= 276);
        for fd in [memfd.as_fd(), file.as_fd(), socket.as_fd()] {
            assert!(matches!(
                WebBufferSource::validate(frame(fd), 8192, u64::MAX),
                Err(RenderError::Input(reason)) if reason.contains("not a DMA-BUF")
            ));
        }
    }

    #[test]
    fn copy_range_matches_wgpu_and_ends_after_the_last_pixel() {
        let fd = memfd();
        for (extent, offset, pitch, expected) in [
            ([4, 1], 4, 256, 4..20),
            ([4, 2], 4, 256, 4..276),
            ([8, 3], 512, 1024, 512..2592),
            ([64, 2], 0, 256, 0..512),
        ] {
            let frame = DmabufBgra {
                extent,
                modifier: 0,
                plane: DmabufPlane {
                    fd: fd.as_fd(),
                    offset,
                    pitch,
                },
            };
            let layout = Layout::validate(frame, 8192).unwrap();
            assert_eq!(layout.copy_range(), expected);
            for bind_offset in [0, u64::from(offset)] {
                let info = layout
                    .copy_layout(bind_offset)
                    .get_buffer_texture_copy_info(
                        wgpu::TextureFormat::Bgra8Unorm,
                        wgpu::TextureAspect::All,
                        &wgpu::Extent3d {
                            width: extent[0],
                            height: extent[1],
                            depth_or_array_layers: 1,
                        },
                    )
                    .unwrap();
                let start = bind_offset + info.offset;
                assert_eq!(layout.copy_range(), start..start + info.bytes_in_copy);
            }
        }
    }

    #[test]
    fn validates_layout_and_size_before_vulkan() {
        let fd = memfd();
        let frame = frame(fd.as_fd());
        let layout = Layout::validate(frame, 8192).unwrap();
        assert!(layout.validate_size(276, 272).is_ok());
        assert!(matches!(
            layout.validate_size(275, u64::MAX),
            Err(RenderError::Input(reason)) if reason.contains("pixels end at 276")
        ));
        assert!(matches!(
            layout.validate_size(276, 271),
            Err(RenderError::Input(reason)) if reason.contains("frame needs 272")
        ));

        for plane in [
            DmabufPlane {
                pitch: 20,
                ..frame.plane
            },
            DmabufPlane {
                pitch: 0,
                ..frame.plane
            },
            DmabufPlane {
                pitch: 1 << 31,
                ..frame.plane
            },
            DmabufPlane {
                offset: 5,
                ..frame.plane
            },
        ] {
            assert!(matches!(
                Layout::validate(DmabufBgra { plane, ..frame }, 8192),
                Err(RenderError::Input(reason)) if reason.contains("unsupported")
            ));
        }
        assert!(matches!(
            Layout::validate(DmabufBgra { modifier: 1, ..frame }, 8192),
            Err(RenderError::Input(reason)) if reason.contains("LINEAR")
        ));
        for extent in [[0, 2], [4, 0], [8193, 2], [4, 8193]] {
            assert!(matches!(
                Layout::validate(DmabufBgra { extent, ..frame }, 8192),
                Err(RenderError::Input(reason)) if reason.contains("extent")
            ));
        }
        assert!(matches!(
            Layout::validate(DmabufBgra { extent: [u32::MAX / 4 + 1, 2], ..frame }, u32::MAX),
            Err(RenderError::Input(reason)) if reason.contains("overflow")
        ));
        let large = Layout::validate(
            DmabufBgra {
                extent: [4, u32::MAX],
                plane: DmabufPlane {
                    pitch: i32::MAX as u32 - 255,
                    ..frame.plane
                },
                ..frame
            },
            u32::MAX,
        )
        .unwrap();
        assert!(large.copy_range().end > u64::from(u32::MAX));
        assert!(large.validate_size(4096, u64::MAX).is_err());
    }

    #[test]
    fn dma_buf_size_allows_full_size_gbm_padding_and_rejects_doubled_layout() {
        let layout = Layout {
            extent: [2880, 1800],
            offset: 0,
            stride: 11520,
        };
        let mib = 1024 * 1024;
        for size in [22 * mib, 24 * mib, 26 * mib] {
            assert!(layout.validate_size(size, u64::MAX).is_ok(), "size {size}");
        }
        for oversized in [26 * mib + 1, 2 * 11520 * 1800] {
            assert!(matches!(
                layout.validate_size(oversized, u64::MAX),
                Err(RenderError::Input(reason)) if reason.contains("exceeds")
            ));
        }
    }

    #[test]
    fn small_dma_buf_allows_four_mib_of_allocator_padding() {
        let layout = Layout {
            extent: [256, 256],
            offset: 4096,
            stride: 1024,
        };
        let size = 4096 + 1024 * 256 + 4 * 1024 * 1024;
        assert!(layout.validate_size(size, u64::MAX).is_ok());
    }

    #[test]
    fn dma_buf_size_cannot_exceed_64_mib_even_with_allocator_padding() {
        let layout = Layout {
            extent: [4096, 4096],
            offset: 0,
            stride: 16384,
        };
        let ceiling = 64 * 1024 * 1024;
        assert!(layout.validate_size(ceiling, u64::MAX).is_ok());
        assert!(matches!(
            layout.validate_size(ceiling + 1, u64::MAX),
            Err(RenderError::Input(reason)) if reason.contains("exceeds")
        ));
    }
}
