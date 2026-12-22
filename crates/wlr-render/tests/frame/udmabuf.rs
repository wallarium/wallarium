#![allow(
    unsafe_code,
    reason = "Linux udmabuf UAPI and the producer's Vulkan lease"
)]

use std::{
    ffi::c_void,
    fs::{self, File, OpenOptions},
    os::{
        fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
        unix::fs::{FileExt, MetadataExt},
    },
};

use rustix::{
    fs::{MemfdFlags, SealFlags, fcntl_add_seals, ftruncate, memfd_create},
    ioctl::{Ioctl, IoctlOutput, Opcode, Setter, ioctl, opcode},
};
use wlr_render::{CopyOutcome, DmabufBgra, DmabufPlane, FrameRenderer, Gpu, WebGpuSlots};

#[repr(C)]
struct UdmabufCreate {
    memfd: u32,
    flags: u32,
    offset: u64,
    size: u64,
}

// SAFETY: linux/udmabuf.h specifies an input-only struct with this C layout.
// On success UDMABUF_CREATE returns a new owned file descriptor.
unsafe impl Ioctl for UdmabufCreate {
    type Output = OwnedFd;
    const IS_MUTATING: bool = false;

    fn opcode(&self) -> Opcode {
        opcode::write::<Self>(b'u', 0x42)
    }

    fn as_ptr(&mut self) -> *mut c_void {
        std::ptr::from_mut(self).cast()
    }

    unsafe fn output_from_ptr(output: IoctlOutput, _: *mut c_void) -> rustix::io::Result<OwnedFd> {
        // SAFETY: The ioctl wrapper only calls this on success and the kernel
        // returns a new fd that the caller owns.
        Ok(unsafe { OwnedFd::from_raw_fd(output) })
    }
}

/// A CPU producer must make its writes visible to a GPU that does not snoop CPU
/// caches (Intel Xe-LPG+ reads imported system memory uncached): flush the
/// written lines, as a GPU producer's end-of-batch flush would. CEF's frames
/// come from its GPU process, so production needs no CPU flush.
fn flush_cpu_caches(backing: &File, len: usize) {
    // SAFETY: a fresh read-only shared mapping of the live memfd, unmapped below;
    // no Rust reference is formed over it.
    let base = unsafe {
        rustix::mm::mmap(
            std::ptr::null_mut(),
            len,
            rustix::mm::ProtFlags::READ,
            rustix::mm::MapFlags::SHARED,
            backing,
            0,
        )
    }
    .expect("map udmabuf backing");
    #[cfg(target_arch = "x86_64")]
    for line in (0..len).step_by(64) {
        // SAFETY: `line` is inside the mapping above; clflush only evicts it.
        unsafe { std::arch::x86_64::_mm_clflush(base.cast::<u8>().add(line)) };
    }
    #[cfg(target_arch = "x86_64")]
    // SAFETY: a full fence orders the flushes before the following ioctl.
    unsafe {
        std::arch::x86_64::_mm_mfence()
    };
    // SAFETY: unmaps exactly the mapping created above.
    unsafe { rustix::mm::munmap(base, len) }.expect("unmap udmabuf backing");
}

fn sync_cpu_write(dma_buf: &OwnedFd, end: bool) {
    const DMA_BUF_IOCTL_SYNC: Opcode = opcode::write::<u64>(b'b', 0);
    const DMA_BUF_SYNC_WRITE: u64 = 2;
    const DMA_BUF_SYNC_END: u64 = 4;
    let flags = DMA_BUF_SYNC_WRITE | if end { DMA_BUF_SYNC_END } else { 0 };
    // SAFETY: linux/dma-buf.h defines this ioctl as reading a struct containing
    // a single u64 flags field, and the descriptor is a live udmabuf.
    unsafe { ioctl(dma_buf, Setter::<DMA_BUF_IOCTL_SYNC, u64>::new(flags)) }.unwrap();
}

fn open_descriptors_for(dma_buf: &OwnedFd) -> usize {
    let stat = rustix::fs::fstat(dma_buf).expect("stat gate DMA-BUF");
    fs::read_dir("/proc/self/fd")
        .expect("list process descriptors")
        .filter_map(|entry| {
            let path = entry.expect("read process descriptor entry").path();
            // Other tests may close their descriptors while we enumerate.
            fs::metadata(path).ok()
        })
        .filter(|metadata| metadata.dev() == stat.st_dev && metadata.ino() == stat.st_ino)
        .count()
}

#[test]
#[ignore = "requires /dev/udmabuf, Vulkan DMA-BUF import and FOREIGN; gate"]
fn web_gpu_dmabuf_capture_reads_current_pixels_on_reuse() {
    capture_at_offset(0);
    capture_at_offset(ALIGNED_OFFSET);
}

/// A plane may start at any pixel. The proprietary NVIDIA driver reads one only
/// at the alignment of its image: it must refuse the others, never misplace them.
#[test]
#[ignore = "requires /dev/udmabuf, Vulkan DMA-BUF import and FOREIGN; gate"]
fn web_gpu_dmabuf_plane_at_an_unaligned_offset_is_exact_or_refused() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("a Vulkan device");
    if gpu.adapter.get_info().driver != "NVIDIA" {
        return capture_at_offset(4);
    }
    let (_backing, dma_buf) = udmabuf();
    let mut slots = WebGpuSlots::new(&gpu).expect("DMA-BUF import with FOREIGN");
    // SAFETY: Nothing writes the initialized DMA-BUF.
    let refused = unsafe { slots.copy_in(&gpu, 0, frame(&dma_buf, 4)) }.unwrap_err();
    assert!(refused.to_string().contains("aligned"), "{refused}");
}

/// Above the image alignment of every driver.
const ALIGNED_OFFSET: u32 = 65536;
const STRIDE: u32 = 256;

/// A DMA-BUF with room for a plane at [`ALIGNED_OFFSET`], and its CPU backing.
fn udmabuf() -> (File, OwnedFd) {
    let device = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/udmabuf")
        .expect("DMA-BUF capture gate requires a readable and writable /dev/udmabuf");

    let memfd = memfd_create(
        c"wlr-dmabuf-capture",
        MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
    )
    .unwrap();
    let size = 8 * u64::from(ALIGNED_OFFSET);
    ftruncate(&memfd, size).unwrap();
    fcntl_add_seals(&memfd, SealFlags::SHRINK).unwrap();
    let backing = File::from(memfd);
    let request = UdmabufCreate {
        memfd: u32::try_from(backing.as_raw_fd()).unwrap(),
        flags: 1, // UDMABUF_FLAGS_CLOEXEC
        offset: 0,
        size,
    };
    // SAFETY: The device is udmabuf and the live backing memfd is sized and
    // sealed as required by the ioctl.
    let dma_buf = unsafe { ioctl(&device, request) }.expect("create udmabuf");
    (backing, dma_buf)
}

/// A LINEAR 2x2 frame at `offset`.
fn frame(dma_buf: &OwnedFd, offset: u32) -> DmabufBgra<'_> {
    DmabufBgra {
        extent: [2, 2],
        modifier: 0,
        plane: DmabufPlane {
            fd: dma_buf.as_fd(),
            offset,
            pitch: STRIDE,
        },
    }
}

fn capture_at_offset(offset: u32) {
    let (backing, dma_buf) = udmabuf();
    let gpu =
        Gpu::new(Gpu::instance(), None).expect("DMA-BUF capture gate requires a Vulkan device");
    let mut slots = WebGpuSlots::new(&gpu)
        .expect("DMA-BUF capture gate requires Vulkan DMA-BUF import with FOREIGN support");
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Bgra8Unorm).unwrap();
    let frame = frame(&dma_buf, offset);

    for (bgra, rgba) in [
        (
            [
                13, 49, 201, 0, 175, 17, 3, 128, 57, 91, 23, 32, 99, 21, 43, 255,
            ],
            [
                201, 49, 13, 255, 3, 17, 175, 255, 23, 91, 57, 255, 43, 21, 99, 255,
            ],
        ),
        (
            [
                111, 61, 5, 32, 53, 59, 127, 1, 19, 111, 3, 255, 95, 33, 101, 0,
            ],
            [
                5, 61, 111, 255, 127, 59, 53, 255, 3, 111, 19, 255, 101, 33, 95, 255,
            ],
        ),
    ] {
        let mut padded = vec![0xa5; (offset + STRIDE + 8) as usize];
        for (row, pixels) in bgra.as_chunks::<8>().0.iter().enumerate() {
            let start = offset as usize + STRIDE as usize * row;
            padded[start..start + pixels.len()].copy_from_slice(pixels);
        }
        sync_cpu_write(&dma_buf, false);
        backing.write_all_at(&padded, 0).unwrap();
        flush_cpu_caches(&backing, padded.len());
        sync_cpu_write(&dma_buf, true);
        // SAFETY: CPU writes to the initialized DMA-BUF are complete, and the
        // test waits for each copy and release before touching the pages again.
        let outcome = unsafe { slots.copy_in(&gpu, 0, frame) }.unwrap();
        assert_eq!(outcome, CopyOutcome::Copied);
        assert_eq!(
            open_descriptors_for(&dma_buf),
            2,
            "one import of the buffer serves every frame it carries"
        );
        let slot = slots.texture(0).unwrap();
        assert_eq!(
            renderer
                .present_web_texture(&gpu, slot, frame.extent)
                .unwrap(),
            16
        );
        assert_eq!(
            renderer.capture(&gpu, frame.extent).unwrap(),
            rgba,
            "offset {offset}"
        );
    }
    slots.forget_imports();
    assert_eq!(
        open_descriptors_for(&dma_buf),
        1,
        "only the test producer's DMA-BUF fd may remain once the import is forgotten"
    );
    assert!(slots.texture(0).is_some(), "the copied frame stays");
}
