//! Validated single-plane BGRA imports of Web frames and their Vulkan ownership transfers.

use std::{
    fs::File,
    io::Read,
    os::fd::{AsRawFd, BorrowedFd},
};

use ash::vk;
use rustix::fs::{SeekFrom, seek};
use wgpu::hal::api::Vulkan;

use super::{
    DmabufBgra, ImportKey, PlaneFormat, duplicate, image_support, modifier_properties, plane_key,
};
use crate::{Gpu, RenderError};

const FORMAT: vk::Format = vk::Format::B8G8R8A8_UNORM;
const USAGE: vk::ImageUsageFlags = vk::ImageUsageFlags::TRANSFER_SRC;
const BGRA_BYTES: u32 = 4;
const ALLOCATION_ALIGNMENT: u64 = 2 * 1024 * 1024;
const MIN_ALLOCATION_PADDING: u64 = 4 * 1024 * 1024;
const MAX_DMA_BUF_SIZE: u64 = 64 * 1024 * 1024;

/// The DRM modifiers a browser on this adapter's GPU can render a BGRA frame
/// into and this renderer can copy it from, in the driver's order. Empty
/// without Vulkan or DRM modifier support.
///
/// Only single-plane layouts qualify: the frame protocol carries one plane.
pub fn web_frame_modifiers(adapter: &wgpu::Adapter) -> Vec<u64> {
    // SAFETY: the guard keeps the adapter live; only capabilities are read.
    let Some(hal) = (unsafe { adapter.as_hal::<Vulkan>() }) else {
        return Vec::new();
    };
    modifier_properties(&hal, FORMAT)
        .into_iter()
        .filter(|entry| {
            entry.drm_format_modifier_plane_count == 1
                && entry
                    .drm_format_modifier_tiling_features
                    .contains(vk::FormatFeatureFlags::COLOR_ATTACHMENT)
                && matches!(
                    image_support(&hal, FORMAT, entry.drm_format_modifier, USAGE),
                    Ok(Some(_))
                )
        })
        .map(|entry| entry.drm_format_modifier)
        .collect()
}

struct Layout {
    extent: [u32; 2],
    offset: u32,
    stride: u32,
}

impl Layout {
    fn validate(frame: DmabufBgra<'_>, max_extent: [u32; 2]) -> Result<Self, RenderError> {
        let [width, height] = frame.extent;
        if width == 0 || height == 0 || width > max_extent[0] || height > max_extent[1] {
            return Err(RenderError::Input("invalid Web BGRA DMA-BUF extent".into()));
        }
        let row_bytes = width
            .checked_mul(BGRA_BYTES)
            .ok_or_else(|| RenderError::Input("Web BGRA DMA-BUF row size overflow".into()))?;
        let stride = frame.plane.pitch;
        let offset = frame.plane.offset;
        if stride < row_bytes || stride > i32::MAX as u32 || !offset.is_multiple_of(BGRA_BYTES) {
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

    fn validate_size(&self, size: u64) -> Result<(), RenderError> {
        let [width, height] = self.extent;
        // The final row contributes only its pixels. width * 4 <= stride, so
        // the end is at most offset + stride * height, which fits in u64.
        let end = u64::from(self.offset)
            + u64::from(self.stride) * u64::from(height - 1)
            + u64::from(width) * u64::from(BGRA_BYTES);
        if end > size {
            return Err(RenderError::Input(format!(
                "Web BGRA DMA-BUF pixels end at {end}, beyond buffer size {size}"
            )));
        }
        let layout_size = u64::from(self.offset) + u64::from(self.stride) * u64::from(height);
        // The allocator can round the height to the tile or allocation height as
        // well as the byte size. Allow 25% headroom (at least 4 MiB) before
        // rounding to 2 MiB, with a hard import cap. The i32 stride bound leaves
        // room for this arithmetic in u64.
        let padding = (layout_size / 4).max(MIN_ALLOCATION_PADDING);
        let max_size = (layout_size + padding)
            .next_multiple_of(ALLOCATION_ALIGNMENT)
            .min(MAX_DMA_BUF_SIZE);
        if size > max_size {
            return Err(RenderError::Input(format!(
                "Web BGRA DMA-BUF size {size} exceeds the {max_size}-byte limit for a {layout_size}-byte layout"
            )));
        }
        Ok(())
    }
}

/// The layouts the device copies Web frames from, with the largest extent of each.
#[derive(Debug)]
pub(super) struct WebImageSupport {
    modifiers: Vec<(u64, [u32; 2])>,
}

impl WebImageSupport {
    pub(super) fn query(gpu: &Gpu) -> Result<Self, RenderError> {
        // SAFETY: the guard keeps the adapter live; only capabilities are read.
        let hal = unsafe { gpu.adapter.as_hal::<Vulkan>() }
            .ok_or_else(|| RenderError::Input("Web GPU slots require a Vulkan device".into()))?;
        let modifiers = modifier_properties(&hal, FORMAT)
            .into_iter()
            .filter(|entry| entry.drm_format_modifier_plane_count == 1)
            .filter_map(|entry| {
                let modifier = entry.drm_format_modifier;
                image_support(&hal, FORMAT, modifier, USAGE)
                    .transpose()
                    .map(|extent| extent.map(|extent| (modifier, extent)))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if modifiers.is_empty() {
            return Err(RenderError::Input(
                "Vulkan cannot import BGRA DMA-BUF images as transfer sources".into(),
            ));
        }
        Ok(Self { modifiers })
    }

    fn max_extent(&self, modifier: u64) -> Result<[u32; 2], RenderError> {
        self.modifiers
            .iter()
            .find(|(known, _)| *known == modifier)
            .map(|(_, extent)| *extent)
            .ok_or_else(|| {
                RenderError::Input(format!(
                    "Vulkan cannot import a Web BGRA DMA-BUF with modifier {modifier:#x}"
                ))
            })
    }
}

/// A frame whose layout is valid; its descriptor is checked by the first import
/// of the buffer, which the key identifies.
pub(super) struct WebImageSource<'a> {
    fd: BorrowedFd<'a>,
    layout: Layout,
    modifier: u64,
}

impl<'a> WebImageSource<'a> {
    pub(super) fn validate(
        frame: DmabufBgra<'a>,
        max_side: u32,
        support: &WebImageSupport,
    ) -> Result<Self, RenderError> {
        let max_extent = support.max_extent(frame.modifier)?;
        let layout = Layout::validate(frame, max_extent.map(|side| side.min(max_side)))?;
        Ok(Self {
            fd: frame.plane.fd,
            layout,
            modifier: frame.modifier,
        })
    }

    /// Identifies the buffer and its layout among the imports of this device.
    pub(super) fn key(&self, frame: DmabufBgra<'_>) -> Result<ImportKey, RenderError> {
        plane_key(
            frame.plane,
            self.modifier,
            self.layout.extent,
            PlaneFormat::Bgra,
        )
    }
}

/// The size of a descriptor the kernel itself marks as a DMA-BUF.
fn dma_buf_size(fd: BorrowedFd<'_>) -> Result<u64, RenderError> {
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
    seek(fd, SeekFrom::End(0))
        .map_err(|error| RenderError::Input(format!("Web BGRA DMA-BUF lseek: {error}")))
}

#[derive(Debug)]
pub(super) struct ImportedWebImage {
    texture: wgpu::Texture,
    raw: vk::Image,
}

impl Drop for ImportedWebImage {
    fn drop(&mut self) {
        // Destroys the Vulkan import even if a wgpu tracker still references the
        // texture; wgpu defers it to the submission that tracked the last copy.
        self.texture.destroy();
    }
}

impl ImportedWebImage {
    /// # Safety
    /// The caller must hold the callback lease and order producer writes before
    /// the copy according to the DMA-BUF fence and foreign queue protocol.
    /// The source must have been validated against this device's support. The
    /// image may be kept for later frames of the same buffer, each read only
    /// under its own lease.
    pub(super) unsafe fn import(
        device: &wgpu::Device,
        source: &WebImageSource<'_>,
    ) -> Result<Self, RenderError> {
        let label = "Web BGRA DMA-BUF";
        let source_size = dma_buf_size(source.fd)?;
        source.layout.validate_size(source_size)?;
        let [width, height] = source.layout.extent;
        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let (texture, raw, required) = {
            // SAFETY: Use the device only while its HAL guard is live.
            let hal = unsafe { device.as_hal::<Vulkan>() }
                .ok_or_else(|| RenderError::Input("Web Vulkan device unavailable".into()))?;
            let desc = wgpu::hal::TextureDescriptor {
                label: Some(label),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Bgra8Unorm,
                usage: wgpu::TextureUses::COPY_SRC,
                memory_flags: wgpu::hal::MemoryFlags::empty(),
                view_formats: Vec::new(),
            };
            // SAFETY: The kernel identified the fd as a DMA-BUF, the driver
            // reported this modifier importable for this image description, and
            // HAL consumes the duplicate on all paths.
            let texture = unsafe {
                hal.texture_from_dmabuf_fd(
                    duplicate(source.fd)?,
                    &desc,
                    source.modifier,
                    u64::from(source.layout.stride),
                    u64::from(source.layout.offset),
                )
            }
            .map_err(|error| RenderError::Input(format!("Web BGRA DMA-BUF import: {error}")))?;
            // SAFETY: The raw handle stays owned by the texture; this reads it only.
            let raw = unsafe { texture.raw_handle() };
            // SAFETY: The image was just created on this device.
            let required = unsafe { hal.raw_device().get_image_memory_requirements(raw) }.size;
            (texture, raw, required)
        };
        let desc = wgpu::TextureDescriptor {
            label: Some(label),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Bgra8Unorm,
            usage: wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        };
        // SAFETY: The HAL texture was created on this device with the same
        // description. `ownership_commands` acquires it into the layout of
        // COPY_SRC before the only copy that tracks it, so wgpu starts there.
        // The producer is untrusted: pixel values and stability during the copy
        // are unverified. Concurrent writes can yield arbitrary or torn pixels
        // in this frame, which the producer could already draw. The copy cannot
        // touch host memory or other resources outside the source and slot.
        let texture = unsafe {
            device.create_texture_from_hal::<Vulkan>(texture, &desc, wgpu::TextureUses::COPY_SRC)
        };
        // The HAL creates, imports and binds in one call, so the size is checked
        // after the bind and before any use: binding only maps the buffer into the
        // GPU's address space, and nothing reads the image before a submission. The
        // owner destroys the import on every path from here.
        let imported = Self { texture, raw };
        if required > source_size {
            return Err(RenderError::Input(format!(
                "Vulkan needs {required} bytes for the Web BGRA DMA-BUF image, DMA-BUF has {}",
                source_size
            )));
        }
        Ok(imported)
    }

    pub(super) fn copy_source(&self) -> wgpu::TexelCopyTextureInfo<'_> {
        self.texture.as_image_copy()
    }

    /// # Safety
    /// Use the image's device. Submit both command buffers in the same batch
    /// as a wgpu copy that tracks this image, with the copy between them.
    /// The producer lease covers the image through release.
    pub(super) unsafe fn ownership_commands(
        &self,
        device: &wgpu::Device,
    ) -> Result<[wgpu::CommandBuffer; 2], RenderError> {
        // SAFETY: Only read the raw handle and queue family under the live guard.
        let hal = unsafe { device.as_hal::<Vulkan>() }
            .ok_or_else(|| RenderError::Input("Web Vulkan device unavailable".into()))?;
        let queue_family = hal.queue_family_index();
        let foreign = vk::QUEUE_FAMILY_FOREIGN_EXT;
        let range = vk::ImageMemoryBarrier::default()
            .image(self.raw)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            });

        let mut acquire = device.create_command_encoder(&Default::default());
        let mut release = device.create_command_encoder(&Default::default());
        let record = |encoder: &mut wgpu::CommandEncoder, src, dst, barrier| {
            // SAFETY: These encoders are dedicated to raw recording. The image
            // is live and bound on this device and FOREIGN is enabled. Only the
            // encoder's Vulkan recording handle is used.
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
                        &[],
                        &[barrier],
                    );
                    Ok(())
                })
            }
        };
        // GENERAL, not UNDEFINED: an acquire from UNDEFINED may discard the pixels.
        // Foreign writes can change the payload on every lease. Include the
        // generic read scope for drivers such as ANV that invalidate only the
        // sampler cache for a transfer-read scope on the graphics queue.
        record(
            &mut acquire,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::PipelineStageFlags::TRANSFER,
            range
                .old_layout(vk::ImageLayout::GENERAL)
                .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .src_queue_family_index(foreign)
                .dst_queue_family_index(queue_family)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ | vk::AccessFlags::MEMORY_READ),
        )?;
        record(
            &mut release,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::BOTTOM_OF_PIPE,
            range
                .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .new_layout(vk::ImageLayout::GENERAL)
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
    use std::os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixStream,
    };

    use rustix::fs::{MemfdFlags, ftruncate, memfd_create};

    use super::*;
    use crate::dmabuf::DmabufPlane;

    const TILED: u64 = 0x0300_0000_0060_6010;
    const MAX: [u32; 2] = [8192, 8192];

    fn support() -> WebImageSupport {
        WebImageSupport {
            modifiers: vec![(0, MAX), (TILED, [4096, 4096])],
        }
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
        for fd in [memfd.as_fd(), file.as_fd(), socket.as_fd()] {
            assert!(matches!(
                dma_buf_size(fd),
                Err(RenderError::Input(reason)) if reason.contains("not a DMA-BUF")
            ));
        }
    }

    #[test]
    fn admits_only_the_drivers_modifiers_within_their_extent() {
        let support = support();
        assert_eq!(support.max_extent(0).unwrap(), MAX);
        assert_eq!(support.max_extent(TILED).unwrap(), [4096, 4096]);
        assert!(matches!(
            support.max_extent(TILED + 1),
            Err(RenderError::Input(reason)) if reason.contains("modifier 0x300000000606011")
        ));
        let fd = memfd();
        let wide = DmabufBgra {
            extent: [4097, 2],
            modifier: TILED,
            plane: DmabufPlane {
                pitch: 4097 * 4,
                ..frame(fd.as_fd()).plane
            },
        };
        assert!(matches!(
            WebImageSource::validate(wide, 8192, &support),
            Err(RenderError::Input(reason)) if reason.contains("extent")
        ));
    }

    #[test]
    fn validates_layout_and_size_before_vulkan() {
        let fd = memfd();
        let frame = frame(fd.as_fd());
        let layout = Layout::validate(frame, MAX).unwrap();
        // Two rows of 256 bytes at offset 4; the last row ends after its pixels.
        assert!(layout.validate_size(276).is_ok());
        assert!(matches!(
            layout.validate_size(275),
            Err(RenderError::Input(reason)) if reason.contains("pixels end at 276")
        ));

        for plane in [
            DmabufPlane {
                pitch: 12,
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
                Layout::validate(DmabufBgra { plane, ..frame }, MAX),
                Err(RenderError::Input(reason)) if reason.contains("unsupported")
            ));
        }
        for extent in [[0, 2], [4, 0], [8193, 2], [4, 8193]] {
            assert!(matches!(
                Layout::validate(DmabufBgra { extent, ..frame }, MAX),
                Err(RenderError::Input(reason)) if reason.contains("extent")
            ));
        }
        assert!(matches!(
            Layout::validate(DmabufBgra { extent: [u32::MAX / 4 + 1, 2], ..frame }, [u32::MAX; 2]),
            Err(RenderError::Input(reason)) if reason.contains("overflow")
        ));
        let large = Layout::validate(
            DmabufBgra {
                extent: [4, u32::MAX],
                plane: DmabufPlane {
                    pitch: i32::MAX as u32,
                    ..frame.plane
                },
                ..frame
            },
            [u32::MAX; 2],
        )
        .unwrap();
        assert!(large.validate_size(4096).is_err());
    }

    #[test]
    fn dma_buf_size_allows_full_size_allocator_padding_and_rejects_doubled_layout() {
        let layout = Layout {
            extent: [2880, 1800],
            offset: 0,
            stride: 11520,
        };
        let mib = 1024 * 1024;
        for size in [22 * mib, 24 * mib, 26 * mib] {
            assert!(layout.validate_size(size).is_ok(), "size {size}");
        }
        for oversized in [26 * mib + 1, 2 * 11520 * 1800] {
            assert!(matches!(
                layout.validate_size(oversized),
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
        assert!(layout.validate_size(size).is_ok());
    }

    #[test]
    fn dma_buf_size_cannot_exceed_64_mib_even_with_allocator_padding() {
        let layout = Layout {
            extent: [4096, 4096],
            offset: 0,
            stride: 16384,
        };
        let ceiling = 64 * 1024 * 1024;
        assert!(layout.validate_size(ceiling).is_ok());
        assert!(matches!(
            layout.validate_size(ceiling + 1),
            Err(RenderError::Input(reason)) if reason.contains("exceeds")
        ));
    }
}
