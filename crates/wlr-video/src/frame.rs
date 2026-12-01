//! Narrow owned NV12 output; never confused with packed encoded-sRGB pixels.
use std::time::Duration;

use crate::{FrameBuffer, VideoError};

/// Explicit output request. Existing constructors always use `RgbaSrgb`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum VideoOutput {
    /// Existing complete CPU SDR conversion, square-pixel RGBA8.
    #[default]
    RgbaSrgb,
    /// Opt-in GPU-conversion input, only for explicitly proven BT.709 limited 420.
    /// Ineligible metadata selects the existing RGBA path before worker creation.
    Nv12Bt709Limited,
}

/// Owned top-left, even-extent, tightly packed NV12 bytes. No RGB conversion occurred.
/// Y occupies width*height bytes; interleaved U/V follows with width-byte rows.
/// The color contract is BT.709 matrix/primaries/transfer, limited range,
/// opaque progressive source, identity SAR/rotation and left chroma location.
#[derive(Debug)]
pub struct VideoNv12Frame {
    /// One retained allocation containing both planes, without per-plane clones.
    /// Dropping the frame recycles the storage into its decoder.
    pub bytes: FrameBuffer,
    /// Even coded width, also the square-pixel display width in this first profile.
    pub width: u32,
    /// Even coded height.
    pub height: u32,
    /// Presentation time relative to the first decoded frame of the loop.
    pub pts: Duration,
    /// Actual signed source timestamp, unchanged by rendering.
    pub source_pts: i64,
    /// Actual output duration in the demux encoder timebase.
    pub duration: Duration,
}

/// One plane of a [`VideoDmabufFrame`]: which object, byte offset, row pitch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DmabufPlane {
    /// Index into the frame's objects.
    pub object: usize,
    /// Byte offset of the plane in its object.
    pub offset: u32,
    /// Row pitch in bytes.
    pub pitch: u32,
}

/// An NV12 frame decoded by VA-API and still in GPU memory (decision
/// `video/vaapi-decode`): luma plane `R8`, chroma plane interleaved `RG8` at half
/// extent, both with [`Self::modifier`]. The color contract is the one of
/// [`VideoNv12Frame`]. Dropping the frame returns its surface to the decoder, so
/// a renderer keeps it until the GPU finished reading the planes.
#[derive(Debug)]
pub struct VideoDmabufFrame {
    /// Even coded width.
    pub width: u32,
    /// Even coded height.
    pub height: u32,
    /// Presentation time relative to the first decoded frame of the loop.
    pub pts: Duration,
    /// Actual signed source timestamp.
    pub source_pts: i64,
    /// Actual output duration.
    pub duration: Duration,
    /// DRM format modifier of every object.
    pub modifier: u64,
    /// Luma, then chroma.
    pub planes: [DmabufPlane; 2],
    #[cfg(unix)]
    pub(crate) objects: Vec<std::os::fd::OwnedFd>,
    #[cfg(target_os = "linux")]
    #[expect(
        dead_code,
        reason = "the guard returns the surface when the frame drops"
    )]
    pub(crate) release: Option<crate::hw::release::Release>,
}

impl VideoDmabufFrame {
    /// The dmabuf of plane `index` (0 luma, 1 chroma), borrowed from the frame.
    #[cfg(unix)]
    pub fn plane_fd(&self, index: usize) -> Option<std::os::fd::BorrowedFd<'_>> {
        use std::os::fd::AsFd;
        let plane = self.planes.get(index)?;
        self.objects.get(plane.object).map(AsFd::as_fd)
    }
}

/// One decoded publication in the format the decoder actually produced. The
/// audio-master session stages frames in their original format.
#[derive(Debug)]
pub enum MediaFrame {
    Rgba(crate::VideoFrame),
    Nv12(VideoNv12Frame),
    Dmabuf(VideoDmabufFrame),
}

#[derive(Debug)]
pub(crate) enum FrameUnavailable {
    Pending,
    Eof,
}

impl MediaFrame {
    /// Presentation time; the audio-master session rewrites it to session time.
    pub fn pts(&self) -> Duration {
        match self {
            Self::Rgba(frame) => frame.pts,
            Self::Nv12(frame) => frame.pts,
            Self::Dmabuf(frame) => frame.pts,
        }
    }
    pub(crate) fn set_pts(&mut self, pts: Duration) {
        match self {
            Self::Rgba(frame) => frame.pts = pts,
            Self::Nv12(frame) => frame.pts = pts,
            Self::Dmabuf(frame) => frame.pts = pts,
        }
    }
    /// Actual signed source timestamp, unchanged by scheduling.
    pub fn source_pts(&self) -> i64 {
        match self {
            Self::Rgba(frame) => frame.source_pts,
            Self::Nv12(frame) => frame.source_pts,
            Self::Dmabuf(frame) => frame.source_pts,
        }
    }
    pub fn duration(&self) -> Duration {
        match self {
            Self::Rgba(frame) => frame.duration,
            Self::Nv12(frame) => frame.duration,
            Self::Dmabuf(frame) => frame.duration,
        }
    }
    /// Retained pixel bytes, counted against the session staging budget. A
    /// dmabuf frame counts as its RGBA size, so the staging depth stays the one
    /// of the CPU path and within the surfaces the decoder holds for it.
    pub fn byte_len(&self) -> usize {
        match self {
            Self::Rgba(frame) => frame.rgba.len(),
            Self::Nv12(frame) => frame.bytes.len(),
            Self::Dmabuf(frame) => frame.width as usize * frame.height as usize * 4,
        }
    }
    /// Frame events only; Pending/EOF are not publications.
    pub(crate) fn from_poll(event: crate::DecodePoll) -> Result<Self, FrameUnavailable> {
        match event {
            crate::DecodePoll::Frame(frame) => Ok(Self::Rgba(frame)),
            crate::DecodePoll::Nv12Frame(frame) => Ok(Self::Nv12(frame)),
            crate::DecodePoll::DmabufFrame(frame) => Ok(Self::Dmabuf(frame)),
            crate::DecodePoll::Pending => Err(FrameUnavailable::Pending),
            crate::DecodePoll::Eof => Err(FrameUnavailable::Eof),
        }
    }
}

pub(crate) fn nv12_bytes(width: u32, height: u32) -> Result<usize, VideoError> {
    let pixels = u64::from(width) * u64::from(height);
    if width == 0
        || height == 0
        || !width.is_multiple_of(2)
        || !height.is_multiple_of(2)
        || width > 8192
        || height > 8192
        || pixels > crate::probe::MAX_PIXELS
    {
        return Err(VideoError::Limit("NV12 even extent / pixel budget"));
    }
    usize::try_from(pixels + pixels / 2).map_err(|_| VideoError::Limit("NV12 byte count"))
}

impl VideoNv12Frame {
    /// Validate both complete planes before exposing or uploading their contents.
    /// # Errors
    /// Rejects odd/zero/excessive extents and truncated or extra payload bytes.
    pub fn validate(&self) -> Result<(), VideoError> {
        if self.bytes.len() != nv12_bytes(self.width, self.height)? {
            return Err(VideoError::Protocol("NV12 payload length"));
        }
        Ok(())
    }
}

/// Payload checksums are verified on the first frame of every FFmpeg process and
/// then on every `CHECKSUM_INTERVAL`-th frame.
///
/// The check guards transport framing only: stdout bytes and the framecrc line on
/// stderr come from the same tee packet, and sizes are already enforced per frame,
/// so it cannot detect a wrong pixel format or decode error. The only failure it
/// catches is a stdout/stderr desync (lost or duplicated bytes), and that state is
/// persistent: every later frame stays shifted. A periodic sample therefore detects
/// it within `CHECKSUM_INTERVAL` frames, while the scalar sum over every 12 MB 4K
/// frame cost about 3.6 ms of decode-thread CPU per frame.
pub(crate) const CHECKSUM_INTERVAL: u64 = 32;

/// Whether the frame with this zero-based per-process index has its payload verified.
pub(crate) fn verify_payload(published: u64) -> bool {
    published.is_multiple_of(CHECKSUM_INTERVAL)
}

/// FFmpeg framecrc rawvideo uses Adler32 with initial value zero.
pub(crate) fn payload_adler32(bytes: &[u8]) -> u32 {
    let (mut a, mut b) = (0_u32, 0_u32);
    for chunk in bytes.chunks(5552) {
        for &byte in chunk {
            a += u32::from(byte);
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nv12_payload_shape_is_exact_and_bounded() {
        assert_eq!(VideoOutput::default(), VideoOutput::RgbaSrgb);
        let mut frame = VideoNv12Frame {
            bytes: vec![128; 12].into(),
            width: 4,
            height: 2,
            pts: Duration::ZERO,
            source_pts: -20,
            duration: Duration::from_millis(20),
        };
        frame.validate().unwrap();
        frame.bytes = vec![128; 11].into();
        assert!(frame.validate().is_err());
        frame.bytes = vec![128; 13].into();
        assert!(frame.validate().is_err());
        for (w, h) in [(0, 2), (3, 2), (4, 3), (8192, 8192)] {
            assert!(nv12_bytes(w, h).is_err());
        }
        assert_eq!(nv12_bytes(3840, 2160).unwrap(), 12_441_600);
    }

    #[test]
    fn payload_checksum_matches_reference_adler32_and_sampling_starts_each_process() {
        // zlib.adler32(b"Wikipedia", 0) — the reference vector with FFmpeg's zero seed.
        assert_eq!(payload_adler32(b"Wikipedia"), 0x11dd_0397);
        assert_eq!(payload_adler32(&[]), 0);
        // Long input crosses several 5552-byte reduction blocks with maximal bytes.
        assert_eq!(payload_adler32(&[255; 20_000]), 0x5131_d663);
        assert!(verify_payload(0));
        assert!(!verify_payload(1));
        assert!(!verify_payload(CHECKSUM_INTERVAL - 1));
        assert!(verify_payload(CHECKSUM_INTERVAL));
    }
}
