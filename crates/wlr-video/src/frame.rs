//! Narrow owned 4:2:0 output; never confused with packed encoded-sRGB pixels.
use std::time::Duration;

use crate::{FrameBuffer, ResolvedYuvColor, VideoError};

/// Explicit output request. Existing constructors always use `RgbaSrgb`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum VideoOutput {
    /// Existing complete CPU SDR conversion, square-pixel RGBA8.
    #[default]
    RgbaSrgb,
    /// Opt-in GPU-conversion input: 8-bit 4:2:0 sources as NV12 and, when the
    /// consumer takes P010 (`p010`), 10-bit ones as P010, in any admitted SDR
    /// color. Ineligible streams select the existing RGBA path before worker
    /// creation.
    Yuv420 {
        /// The consumer converts 10-bit P010 frames; otherwise 10-bit stays RGBA.
        p010: bool,
    },
}

/// Output the decoder actually produces for one stream, fixed at open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DecodeOutput {
    /// Packed encoded-sRGB RGBA8 after the CPU color graph.
    Rgba,
    /// Unconverted 4:2:0 planes in the stream's resolved color.
    Yuv420 {
        format: Yuv420Format,
        color: ResolvedYuvColor,
    },
}

#[cfg(test)]
impl DecodeOutput {
    /// The strict zero-copy profile: 8-bit BT.709 limited.
    pub(crate) const NV12_BT709_LIMITED: Self = Self::Yuv420 {
        format: Yuv420Format::Nv12,
        color: ResolvedYuvColor::BT709_LIMITED,
    };
}

/// Memory layout of a [`VideoYuv420Frame`]: a luma plane, then one interleaved
/// Cb/Cr plane at half width and half height. The layout fixes the bit depth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Yuv420Format {
    /// 8-bit samples, one byte each (FFmpeg `nv12`).
    Nv12,
    /// 10-bit samples in the high bits of little-endian 16-bit words (FFmpeg `p010le`).
    P010,
}

impl Yuv420Format {
    /// FFmpeg pixel format name of the raw output.
    pub(crate) const fn ffmpeg_name(self) -> &'static str {
        match self {
            Self::Nv12 => "nv12",
            Self::P010 => "p010le",
        }
    }

    /// Stored bytes of each sample.
    pub const fn sample_bytes(self) -> usize {
        match self {
            Self::Nv12 => 1,
            Self::P010 => 2,
        }
    }

    /// Exact payload of one tightly packed frame: luma plus half-height chroma.
    pub(crate) fn frame_bytes(self, width: u32, height: u32) -> Result<usize, VideoError> {
        let pixels = u64::from(width) * u64::from(height);
        if width == 0
            || height == 0
            || !width.is_multiple_of(2)
            || !height.is_multiple_of(2)
            || width > 8192
            || height > 8192
            || pixels > crate::probe::MAX_PIXELS
        {
            return Err(VideoError::Limit("YUV 4:2:0 even extent / pixel budget"));
        }
        usize::try_from((pixels + pixels / 2) * self.sample_bytes() as u64)
            .map_err(|_| VideoError::Limit("YUV 4:2:0 byte count"))
    }
}

/// Owned top-left, even-extent, tightly packed 4:2:0 planes. No RGB conversion
/// occurred. Y occupies width*height samples; interleaved Cb/Cr follows with
/// width samples per row. The source is opaque and progressive with identity
/// SAR/rotation and left chroma location; [`Self::color`] is its resolved SDR color.
#[derive(Debug)]
pub struct VideoYuv420Frame {
    /// One retained allocation containing both planes, without per-plane clones.
    /// Dropping the frame recycles the storage into its decoder.
    pub bytes: FrameBuffer,
    /// Sample layout and bit depth.
    pub format: Yuv420Format,
    /// Resolved color interpretation of the stream.
    pub color: ResolvedYuvColor,
    /// Even coded width, also the square-pixel display width.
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

/// A 4:2:0 frame decoded by VA-API and still in GPU memory (decision
/// `video/vaapi-decode`): a luma plane and an interleaved Cb,Cr plane at half
/// extent, both with [`Self::modifier`] — `R8`/`RG8` for NV12, `R16`/`RG16` with
/// the samples in the high bits for P010. The geometry contract is the one of
/// [`VideoYuv420Frame`]; [`Self::color`] is the stream's resolved color. Dropping
/// the frame returns its surface to the decoder, so a renderer keeps it until the
/// GPU finished reading the planes.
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
    /// Sample layout and bit depth of both planes.
    pub format: Yuv420Format,
    /// Resolved color interpretation of the stream.
    pub color: ResolvedYuvColor,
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
    Yuv420(VideoYuv420Frame),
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
            Self::Yuv420(frame) => frame.pts,
            Self::Dmabuf(frame) => frame.pts,
        }
    }
    pub(crate) fn set_pts(&mut self, pts: Duration) {
        match self {
            Self::Rgba(frame) => frame.pts = pts,
            Self::Yuv420(frame) => frame.pts = pts,
            Self::Dmabuf(frame) => frame.pts = pts,
        }
    }
    /// Actual signed source timestamp, unchanged by scheduling.
    pub fn source_pts(&self) -> i64 {
        match self {
            Self::Rgba(frame) => frame.source_pts,
            Self::Yuv420(frame) => frame.source_pts,
            Self::Dmabuf(frame) => frame.source_pts,
        }
    }
    pub fn duration(&self) -> Duration {
        match self {
            Self::Rgba(frame) => frame.duration,
            Self::Yuv420(frame) => frame.duration,
            Self::Dmabuf(frame) => frame.duration,
        }
    }
    /// Retained pixel bytes, counted against the session staging budget. A
    /// dmabuf frame counts as its RGBA size, so the staging depth stays the one
    /// of the CPU path and within the surfaces the decoder holds for it.
    pub fn byte_len(&self) -> usize {
        match self {
            Self::Rgba(frame) => frame.rgba.len(),
            Self::Yuv420(frame) => frame.bytes.len(),
            Self::Dmabuf(frame) => frame.width as usize * frame.height as usize * 4,
        }
    }
    /// Frame events only; Pending/EOF are not publications.
    pub(crate) fn from_poll(event: crate::DecodePoll) -> Result<Self, FrameUnavailable> {
        match event {
            crate::DecodePoll::Frame(frame) => Ok(Self::Rgba(frame)),
            crate::DecodePoll::Yuv420Frame(frame) => Ok(Self::Yuv420(frame)),
            crate::DecodePoll::DmabufFrame(frame) => Ok(Self::Dmabuf(frame)),
            crate::DecodePoll::Pending => Err(FrameUnavailable::Pending),
            crate::DecodePoll::Eof => Err(FrameUnavailable::Eof),
        }
    }
}

impl VideoYuv420Frame {
    /// Validate both complete planes before exposing or uploading their contents.
    /// # Errors
    /// Rejects odd/zero/excessive extents and truncated or extra payload bytes.
    pub fn validate(&self) -> Result<(), VideoError> {
        if self.bytes.len() != self.format.frame_bytes(self.width, self.height)? {
            return Err(VideoError::Protocol("YUV 4:2:0 payload length"));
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
    fn yuv420_payload_shape_is_exact_and_bounded_per_format() {
        assert_eq!(VideoOutput::default(), VideoOutput::RgbaSrgb);
        for (format, bytes) in [(Yuv420Format::Nv12, 12), (Yuv420Format::P010, 24)] {
            let mut frame = VideoYuv420Frame {
                bytes: vec![128; bytes].into(),
                format,
                color: ResolvedYuvColor::BT709_LIMITED,
                width: 4,
                height: 2,
                pts: Duration::ZERO,
                source_pts: -20,
                duration: Duration::from_millis(20),
            };
            frame.validate().unwrap();
            frame.bytes = vec![128; bytes - 1].into();
            assert!(frame.validate().is_err());
            frame.bytes = vec![128; bytes + 1].into();
            assert!(frame.validate().is_err());
            for (w, h) in [(0, 2), (3, 2), (4, 3), (8192, 8192)] {
                assert!(format.frame_bytes(w, h).is_err());
            }
        }
        assert_eq!(
            Yuv420Format::Nv12.frame_bytes(3840, 2160).unwrap(),
            12_441_600
        );
        assert_eq!(
            Yuv420Format::P010.frame_bytes(3840, 2160).unwrap(),
            24_883_200
        );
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
