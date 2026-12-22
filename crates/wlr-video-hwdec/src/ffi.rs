//! Safe owner of the VA-API shim (`shim.c`): the only `unsafe` of the decode helper.
//!
//! `shim.c` is compiled once per supported FFmpeg major; [`Ffmpeg::load`] picks the
//! copy whose libraries the system has, and only a loaded one opens decoders. The
//! shim owns every libav object; Rust holds one opaque pointer and copies fixed
//! `#[repr(C)]` results. Nothing calls back into Rust, so no panic can cross the
//! boundary.
#![allow(unsafe_code)]

use std::ffi::{CStr, CString, c_char};
use std::fmt;
use std::marker::PhantomData;
use std::os::fd::{BorrowedFd, RawFd};
use std::path::Path;

use wlr_video::{Yuv420Format, hw::protocol::Interface};

/// Shim result codes (`enum` at the top of `shim.c`).
const OK: i32 = 0;
const EOF: i32 = 1;
const ERR_DEVICE: i32 = -2;
const ERR_CODEC: i32 = -3;
const ERR_LAYOUT: i32 = -6;
/// Shim frame formats (`WLR_HW_NV12`, `WLR_HW_P010` in `shim.c`).
const FORMAT_NV12: u32 = 0;
const FORMAT_P010: u32 = 1;

/// `WLR_HW_VAAPI` and `WLR_HW_VULKAN` in `shim.c`.
fn interface_code(interface: Interface) -> i32 {
    match interface {
        Interface::Vaapi => 0,
        Interface::VulkanVideo => 1,
    }
}

#[repr(C)]
struct WlrHwInfo {
    width: i32,
    height: i32,
    timebase_num: i32,
    timebase_den: i32,
}

#[repr(C)]
#[derive(Debug, Default)]
struct WlrHwFrame {
    id: u64,
    pts: i64,
    duration: i64,
    width: i32,
    height: i32,
    modifier: u64,
    nb_objects: i32,
    fds: [i32; 4],
    format: u32,
    plane_object: [i32; 2],
    plane_offset: [u32; 2],
    plane_pitch: [u32; 2],
}

#[repr(C)]
struct WlrHwDecoder {
    _opaque: [u8; 0],
}

/// The entry points of the shim built for one FFmpeg major (`WlrHwShim` in `shim.c`).
#[repr(C)]
struct Shim {
    load: unsafe extern "C" fn() -> *const c_char,
    open: unsafe extern "C" fn(
        path: *const c_char,
        formats: *const c_char,
        render_node: *const c_char,
        interface: i32,
        extra_frames: i32,
        out: *mut *mut WlrHwDecoder,
        info: *mut WlrHwInfo,
    ) -> i32,
    seek: unsafe extern "C" fn(decoder: *mut WlrHwDecoder, pts: i64) -> i32,
    next: unsafe extern "C" fn(decoder: *mut WlrHwDecoder, out: *mut WlrHwFrame) -> i32,
    release: unsafe extern "C" fn(decoder: *mut WlrHwDecoder, id: u64) -> i32,
    held: unsafe extern "C" fn(decoder: *const WlrHwDecoder) -> i32,
    close: unsafe extern "C" fn(decoder: *mut WlrHwDecoder),
    test_read_nv12_sample:
        unsafe extern "C" fn(decoder: *const WlrHwDecoder, id: u64, out: *mut u8) -> i32,
}

// `fn shims() -> [&'static Shim; N]`: the compiled shims, preferred first (build.rs).
include!(concat!(env!("OUT_DIR"), "/shims.rs"));

/// The system FFmpeg, loaded through the shim of its major.
#[derive(Clone, Copy)]
pub(crate) struct Ffmpeg {
    shim: &'static Shim,
}

impl fmt::Debug for Ffmpeg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Ffmpeg")
    }
}

impl Ffmpeg {
    /// Loads the first supported FFmpeg major the system has, or says for each
    /// one why it cannot be used.
    pub(crate) fn load() -> Result<Self, Vec<String>> {
        let mut refusals = Vec::new();
        for shim in shims() {
            // SAFETY: `load` takes no arguments; the helper is single-threaded, so
            // nothing races the function table it fills.
            let refusal = unsafe { (shim.load)() };
            if refusal.is_null() {
                return Ok(Self { shim });
            }
            // SAFETY: a non-null result is dlerror's NUL-terminated message, valid
            // until the next dl* call; it is copied before that.
            let refusal = unsafe { CStr::from_ptr(refusal) };
            refusals.push(refusal.to_string_lossy().into_owned());
        }
        Err(refusals)
    }
}

/// Why the shim failed; the helper turns it into its exit status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShimError {
    /// The VA-API device could not be created on the node.
    Device,
    /// The driver did not offer VA-API decoding for this codec/profile.
    Codec,
    /// The exported frame is not two NV12 or P010 planes without auxiliary planes.
    Layout,
    /// Input, decoding, mapping or limits.
    Other(i32),
}

fn error(code: i32) -> ShimError {
    match code {
        ERR_DEVICE => ShimError::Device,
        ERR_CODEC => ShimError::Codec,
        ERR_LAYOUT => ShimError::Layout,
        other => ShimError::Other(other),
    }
}

/// Stream facts of an opened decoder.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StreamInfo {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) timebase: (u32, u32),
}

/// One decoded frame held by the decoder until [`HwDecoder::release`]. It
/// borrows the decoder mutably, so nothing can release or close it meanwhile.
#[derive(Debug)]
pub(crate) struct HeldFrame<'a> {
    raw: WlrHwFrame,
    _decoder: PhantomData<&'a mut HwDecoder>,
}

impl HeldFrame<'_> {
    pub(crate) fn id(&self) -> u64 {
        self.raw.id
    }
    pub(crate) fn pts(&self) -> i64 {
        self.raw.pts
    }
    pub(crate) fn duration(&self) -> i64 {
        self.raw.duration
    }
    pub(crate) fn extent(&self) -> (u32, u32) {
        (
            u32::try_from(self.raw.width).unwrap_or(0),
            u32::try_from(self.raw.height).unwrap_or(0),
        )
    }
    pub(crate) fn modifier(&self) -> u64 {
        self.raw.modifier
    }
    /// Sample layout of both planes, as the shim classified the descriptor.
    pub(crate) fn format(&self) -> Result<Yuv420Format, ShimError> {
        match self.raw.format {
            FORMAT_NV12 => Ok(Yuv420Format::Nv12),
            FORMAT_P010 => Ok(Yuv420Format::P010),
            _ => Err(ShimError::Layout),
        }
    }
    /// Plane `index` (0 luma, 1 chroma): object index, offset, pitch.
    pub(crate) fn plane(&self, index: usize) -> (u8, u32, u32) {
        (
            u8::try_from(self.raw.plane_object[index]).unwrap_or(u8::MAX),
            self.raw.plane_offset[index],
            self.raw.plane_pitch[index],
        )
    }
    /// The dmabuf objects, borrowed from the decoder while this frame is held.
    pub(crate) fn objects(&self) -> impl Iterator<Item = BorrowedFd<'_>> {
        let count = usize::try_from(self.raw.nb_objects).unwrap_or(0).min(4);
        self.raw.fds[..count].iter().map(|&fd: &RawFd| {
            // SAFETY: the shim checked 1..=4 objects and keeps their descriptors
            // open in the held AVFrame until `wlr_hw_release`/`wlr_hw_close`. Both
            // need the decoder mutably, which this frame borrows for its lifetime.
            unsafe { BorrowedFd::borrow_raw(fd) }
        })
    }
}

/// An open VA-API decoder of one input.
#[derive(Debug)]
pub(crate) struct HwDecoder {
    ffmpeg: Ffmpeg,
    raw: *mut WlrHwDecoder,
}

impl HwDecoder {
    /// Opens `input` (a path the process may open, e.g. its stdin path) on
    /// `render_node`, keeping `extra_frames` VA surfaces for frames in flight.
    pub(crate) fn open(
        ffmpeg: Ffmpeg,
        input: &str,
        formats: &str,
        render_node: &Path,
        interface: Interface,
        extra_frames: i32,
    ) -> Result<(Self, StreamInfo), ShimError> {
        let c = |text: &str| CString::new(text).map_err(|_| ShimError::Other(-1));
        let input = c(input)?;
        let formats = c(formats)?;
        let node = CString::new(render_node.as_os_str().as_encoded_bytes())
            .map_err(|_| ShimError::Other(-1))?;
        let mut raw = std::ptr::null_mut();
        let mut info = WlrHwInfo {
            width: 0,
            height: 0,
            timebase_num: 0,
            timebase_den: 0,
        };
        // SAFETY: `ffmpeg` is loaded; all strings are NUL-terminated and outlive the call; `raw` and
        // `info` are valid out-pointers. On failure the shim frees everything and
        // leaves `raw` null.
        let code = unsafe {
            (ffmpeg.shim.open)(
                input.as_ptr(),
                formats.as_ptr(),
                node.as_ptr(),
                interface_code(interface),
                extra_frames,
                &raw mut raw,
                &raw mut info,
            )
        };
        if code != OK || raw.is_null() {
            return Err(error(code));
        }
        let decoder = Self { ffmpeg, raw };
        let positive = |value: i32| u32::try_from(value).ok().filter(|value| *value > 0);
        let info = StreamInfo {
            width: positive(info.width).ok_or(ShimError::Other(-1))?,
            height: positive(info.height).ok_or(ShimError::Other(-1))?,
            timebase: (
                positive(info.timebase_num).ok_or(ShimError::Other(-1))?,
                positive(info.timebase_den).ok_or(ShimError::Other(-1))?,
            ),
        };
        Ok((decoder, info))
    }

    /// Restarts at `pts` (stream timebase), backward to a keyframe.
    pub(crate) fn seek(&mut self, pts: i64) -> Result<(), ShimError> {
        // SAFETY: `self.raw` is the live decoder owned by `self`.
        match unsafe { (self.ffmpeg.shim.seek)(self.raw, pts) } {
            OK => Ok(()),
            code => Err(error(code)),
        }
    }

    /// The next frame, `None` at the end of the input.
    pub(crate) fn next(&mut self) -> Result<Option<HeldFrame<'_>>, ShimError> {
        let mut raw = WlrHwFrame::default();
        // SAFETY: `self.raw` is live; `raw` is a valid out-pointer.
        match unsafe { (self.ffmpeg.shim.next)(self.raw, &raw mut raw) } {
            OK => Ok(Some(HeldFrame {
                raw,
                _decoder: PhantomData,
            })),
            EOF => Ok(None),
            code => Err(error(code)),
        }
    }

    /// Returns a frame's surface to the decoder; unknown ids are ignored.
    pub(crate) fn release(&mut self, id: u64) -> bool {
        // SAFETY: `self.raw` is live; the shim checks the id.
        unsafe { (self.ffmpeg.shim.release)(self.raw, id) == 1 }
    }

    /// Frames currently held.
    pub(crate) fn held(&self) -> usize {
        // SAFETY: `self.raw` is live; the call only reads.
        usize::try_from(unsafe { (self.ffmpeg.shim.held)(self.raw) }).unwrap_or(0)
    }
}

impl Drop for HwDecoder {
    fn drop(&mut self) {
        // SAFETY: `self.raw` came from a successful `open` of this shim and is closed once.
        unsafe { (self.ffmpeg.shim.close)(self.raw) }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs::File,
        os::fd::AsRawFd,
        process::{Command, Stdio},
        thread,
        time::{Duration, Instant},
    };

    use rustix::fs::{MemfdFlags, memfd_create};

    use super::{Ffmpeg, HwDecoder, OK};
    use wlr_video::{DecodePoll, VideoDecodePolicy, VideoDecoder, VideoOutput};

    fn two_color_tracks() -> File {
        // FFmpeg 9 output options leave lavfi primaries and transfer unspecified.
        // The probe treats untagged SD as BT.601, which falls outside the zero-copy profile.
        let clip = File::from(memfd_create("wlr-video-two-tracks", MemfdFlags::CLOEXEC).unwrap());
        let encoded = Command::new("/usr/bin/ffmpeg")
            .args([
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=red:s=640x360:r=30:d=0.1,setsar=1,\
                 setparams=range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
                "-f",
                "lavfi",
                "-i",
                "color=blue:s=640x360:r=30:d=0.1,setsar=1,\
                 setparams=range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
                "-map",
                "0:v:0",
                "-map",
                "1:v:0",
                "-disposition:v:0",
                "0",
                "-disposition:v:1",
                "default",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-threads",
                "1",
                "-chroma_sample_location",
                "left",
                "-f",
                "matroska",
                "/proc/self/fd/1",
            ])
            .stdout(Stdio::from(clip.try_clone().unwrap()))
            .output()
            .unwrap();
        assert!(
            encoded.status.success(),
            "{}",
            String::from_utf8_lossy(&encoded.stderr)
        );
        clip
    }

    /// FFmpeg offers MPEG-4 through VA-API whether or not the driver decodes it
    /// and finds out only while setting the hardware up. That refusal must be the
    /// codec's, so that the next interface is tried, not a decoding fault.
    #[test]
    #[ignore = "requires FFmpeg with libx264 and VA-API H.264 decode"]
    fn refused_hardware_setup_is_an_unsupported_codec() {
        let node = wlr_host_env::drm::select_render_node()
            .expect("selecting a DRM render node for the VA-API test")
            .expect("the VA-API test requires a DRM render node");
        let clip = File::from(memfd_create("wlr-video-mpeg4", MemfdFlags::CLOEXEC).unwrap());
        let encoded = Command::new("/usr/bin/ffmpeg")
            .args(["-nostdin", "-loglevel", "error", "-f", "lavfi", "-i"])
            .args(["testsrc2=s=640x360:r=30:d=0.1", "-c:v", "mpeg4"])
            .args(["-f", "matroska", "-y", "/proc/self/fd/1"])
            .stdout(Stdio::from(clip.try_clone().unwrap()))
            .status()
            .unwrap();
        assert!(encoded.success());
        let path = format!("/proc/self/fd/{}", clip.as_raw_fd());
        let ffmpeg = Ffmpeg::load().expect("loading the system FFmpeg libraries");
        let first = HwDecoder::open(
            ffmpeg,
            &path,
            wlr_video::hw::FORMATS,
            &node,
            super::Interface::Vaapi,
            1,
        )
        .and_then(|(mut decoder, _)| decoder.next().map(|frame| frame.is_some()));
        assert!(
            matches!(first, Ok(true) | Err(super::ShimError::Codec)),
            "{first:?}"
        );
    }

    #[test]
    #[ignore = "requires FFmpeg with libx264 and VA-API H.264 decode"]
    fn vaapi_and_cpu_decode_first_video_track_even_when_second_is_default() {
        let node = wlr_host_env::drm::select_render_node()
            .expect("selecting a DRM render node for the VA-API test")
            .expect("the VA-API test requires a DRM render node");
        let clip = two_color_tracks();
        let path = format!("/proc/self/fd/{}", clip.as_raw_fd());
        let ffmpeg = Ffmpeg::load().expect("loading the system FFmpeg libraries");
        let (mut hw, _) = HwDecoder::open(
            ffmpeg,
            &path,
            wlr_video::hw::FORMATS,
            &node,
            super::Interface::Vaapi,
            1,
        )
        .unwrap_or_else(|error| {
            panic!(
                "opening the VA-API decoder on {}: {error:?}",
                node.display()
            )
        });
        let id = hw
            .next()
            .expect("decoding the first H.264 frame with VA-API")
            .expect("VA-API decoder reached EOF before returning the first frame")
            .id();
        let mut actual = [0; 3];
        // SAFETY: `hw` owns the live decoder, `id` identifies its held frame,
        // and `actual` has space for the three bytes written by the shim.
        let result =
            unsafe { (ffmpeg.shim.test_read_nv12_sample)(hw.raw, id, actual.as_mut_ptr()) };
        assert_eq!(result, OK, "reading back VA-API frame");

        let mut cpu = VideoDecoder::open_with_output(
            clip,
            VideoDecodePolicy::Software,
            VideoOutput::Yuv420 { p010: false },
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let frame = loop {
            match cpu.poll_frame().unwrap() {
                DecodePoll::Yuv420Frame(frame) => break frame,
                DecodePoll::Pending if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(2));
                }
                event => panic!("expected a CPU NV12 frame, got {event:?}"),
            }
        };
        cpu.stop().unwrap();
        let uv = frame.width as usize * frame.height as usize;
        let expected = [frame.bytes[0], frame.bytes[uv], frame.bytes[uv + 1]];
        assert!(
            expected[1] < 128 && expected[2] > 180,
            "expected red, got {expected:?}"
        );
        assert!(
            actual.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 2),
            "VA-API YCbCr {actual:?} differs from CPU YCbCr {expected:?}"
        );
    }
}
