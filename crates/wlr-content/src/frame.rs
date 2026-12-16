use std::time::Duration;

use crate::{ContentError, invalid};

/// Byte order of a four-byte encoded SDR pixel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// Red, green, blue, alpha.
    Rgba8,
    /// Blue, green, red, alpha.
    Bgra8,
}

/// How stored RGB relates to the alpha channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlphaMode {
    /// Alpha bytes are ignored and output is fully opaque.
    Opaque,
    /// Stored RGB is independent of alpha.
    Straight,
    /// Stored RGB has already been multiplied by alpha in encoded space.
    Premultiplied,
}

/// Supported transfer/color interpretation for CPU media frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorSpace {
    /// Encoded SDR sRGB primaries and transfer; no HDR or linear float input.
    Srgb,
}

/// Borrowed CPU pixels; upload completes its borrow before the adapter reuses memory.
#[derive(Debug, Clone, Copy)]
pub struct CpuFrameView<'a> {
    /// Top row first, with optional bytes of padding after each visible row.
    pub pixels: &'a [u8],
    /// Visible pixel width.
    pub width: u32,
    /// Visible pixel height.
    pub height: u32,
    /// Byte distance between consecutive row starts.
    pub stride: usize,
    /// Source timestamp used by the host scheduler, never rewritten by rendering.
    pub timestamp: Duration,
    /// Stored channel order.
    pub format: PixelFormat,
    /// Stored alpha convention.
    pub alpha: AlphaMode,
    /// Stored color interpretation.
    pub color: ColorSpace,
}
impl CpuFrameView<'_> {
    /// Checks dimensions, row arithmetic, backing length and a 128 MiB frame budget.
    ///
    /// The last row need not include trailing padding. Padding is never a pixel.
    ///
    /// # Errors
    /// Returns an input error before any GPU upload for invalid or excessive buffers.
    pub fn validate(&self) -> Result<(), ContentError> {
        const MAX_BYTES: usize = 128 << 20;
        if self.width == 0 || self.height == 0 || self.width > 8192 || self.height > 8192 {
            return Err(invalid("CPU frame", "extent outside 1..8192"));
        }
        let row = (self.width as usize)
            .checked_mul(4)
            .ok_or_else(|| invalid("CPU frame", "row size overflow"))?;
        if self.stride < row || self.stride > u32::MAX as usize {
            return Err(invalid("CPU frame", "stride outside supported row range"));
        }
        let end = (self.height as usize - 1)
            .checked_mul(self.stride)
            .and_then(|last| last.checked_add(row))
            .ok_or_else(|| invalid("CPU frame", "row offset overflow"))?;
        if end > self.pixels.len() || end > MAX_BYTES || self.pixels.len() > MAX_BYTES {
            return Err(invalid(
                "CPU frame",
                "truncated buffer or frame exceeds 128 MiB",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_last_visible_byte_without_requiring_last_row_padding() {
        let pixels = [0; 20];
        let frame = CpuFrameView {
            pixels: &pixels,
            width: 2,
            height: 2,
            stride: 12,
            timestamp: Duration::ZERO,
            format: PixelFormat::Rgba8,
            alpha: AlphaMode::Opaque,
            color: ColorSpace::Srgb,
        };
        frame
            .validate()
            .expect("two padded rows, last padding absent");
        for bad in [
            CpuFrameView {
                pixels: &pixels[..19],
                ..frame
            },
            CpuFrameView { stride: 7, ..frame },
            CpuFrameView { width: 0, ..frame },
            CpuFrameView {
                height: 8193,
                ..frame
            },
            CpuFrameView {
                stride: usize::MAX,
                ..frame
            },
        ] {
            assert!(bad.validate().is_err(), "invalid frame {bad:?}");
        }
    }
}

/// Memory layout of a two-plane 4:2:0 frame: a luma plane and one interleaved
/// Cb/Cr plane at half width and half height. The layout fixes the bit depth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Yuv420Format {
    /// 8-bit samples, one byte each.
    Nv12,
    /// 10-bit samples in the high bits of little-endian 16-bit words.
    P010,
}
impl Yuv420Format {
    /// Significant bits of each sample.
    pub const fn bit_depth(self) -> u32 {
        match self {
            Self::Nv12 => 8,
            Self::P010 => 10,
        }
    }

    /// Stored bytes of each sample.
    pub const fn sample_bytes(self) -> usize {
        match self {
            Self::Nv12 => 1,
            Self::P010 => 2,
        }
    }
}

/// Y'CbCr to R'G'B' matrix of a source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YuvMatrix {
    /// ITU-R BT.601 (`smpte170m` and `bt470bg` share its coefficients).
    Bt601,
    /// ITU-R BT.709.
    Bt709,
    /// ITU-R BT.2020 non-constant luminance.
    Bt2020Ncl,
}

/// Code range of a source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YuvRange {
    /// Studio swing: luma 16..235, chroma 16..240 (scaled for higher depths).
    Limited,
    /// Every code is a level.
    Full,
}

/// SDR transfer characteristics of a source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YuvTransfer {
    /// ITU-R BT.709.
    Bt709,
    /// SMPTE 170M.
    Smpte170m,
    /// ITU-R BT.470 System B/G, a pure 2.8 gamma (`bt470bg`).
    Gamma28,
    /// IEC 61966-2-1 sRGB.
    Srgb,
    /// ITU-R BT.2020 for 10-bit systems.
    Bt2020_10,
    /// ITU-R BT.2020 for 12-bit systems.
    Bt2020_12,
}

/// Colour primaries of a source; all of them share the D65 white point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YuvPrimaries {
    /// ITU-R BT.709.
    Bt709,
    /// SMPTE 170M.
    Smpte170m,
    /// ITU-R BT.470 System B/G.
    Bt470bg,
    /// ITU-R BT.2020.
    Bt2020,
}

/// Resolved colour interpretation of a 4:2:0 frame. The HDR transfers of
/// ITU-R BT.2100 come only with its BT.2020 non-constant-luminance matrix and
/// BT.2020 primaries, so they carry neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Yuv420Color {
    /// SDR: any admitted matrix, transfer and primaries.
    Sdr {
        /// Y'CbCr matrix.
        matrix: YuvMatrix,
        /// Code range.
        range: YuvRange,
        /// Transfer characteristics.
        transfer: YuvTransfer,
        /// Colour primaries.
        primaries: YuvPrimaries,
    },
    /// BT.2100 PQ (SMPTE ST 2084).
    Pq {
        /// Code range.
        range: YuvRange,
        /// Static peak luminance of the content in cd/m², the start of the tone
        /// curve; at or below the 203 cd/m² reference white the curve is the identity.
        source_peak: u16,
    },
    /// BT.2100 HLG (ARIB STD-B67), displayed at its 1000 cd/m² nominal peak.
    Hlg {
        /// Code range.
        range: YuvRange,
    },
}
impl Yuv420Color {
    /// BT.709 matrix, transfer and primaries in limited range.
    pub const BT709_LIMITED: Self = Self::Sdr {
        matrix: YuvMatrix::Bt709,
        range: YuvRange::Limited,
        transfer: YuvTransfer::Bt709,
        primaries: YuvPrimaries::Bt709,
    };

    /// Code range of the samples.
    pub const fn range(self) -> YuvRange {
        match self {
            Self::Sdr { range, .. } | Self::Pq { range, .. } | Self::Hlg { range } => range,
        }
    }
}

/// Borrowed two-plane 4:2:0 frame. Values are Y'CbCr, NOT encoded sRGB. The
/// conversion uses the source 420 block reconstruction before the nonlinear
/// transfer and before presentation filtering.
#[derive(Debug, Clone, Copy)]
pub struct CpuYuv420FrameView<'a> {
    /// Luma samples, top row first. Last-row padding is optional.
    pub y: &'a [u8],
    /// Interleaved Cb/Cr samples, `width` samples per visible row and height/2 rows.
    pub uv: &'a [u8],
    /// Even visible luma width.
    pub width: u32,
    /// Even visible luma height.
    pub height: u32,
    /// Luma row pitch in bytes.
    pub y_stride: usize,
    /// Chroma row pitch in bytes.
    pub uv_stride: usize,
    /// Source scheduler timestamp; rendering never rewrites it.
    pub timestamp: Duration,
    /// Sample layout and bit depth.
    pub format: Yuv420Format,
    /// Colour interpretation.
    pub color: Yuv420Color,
}
impl CpuYuv420FrameView<'_> {
    /// Check the two planes independently without reading padding or allocating.
    /// # Errors
    /// Rejects malformed pitch, backing length, odd extents and the 8M-pixel cap.
    pub fn validate(&self) -> Result<(), ContentError> {
        if self.width == 0
            || self.height == 0
            || !self.width.is_multiple_of(2)
            || !self.height.is_multiple_of(2)
            || self.width > 8192
            || self.height > 8192
            || u64::from(self.width) * u64::from(self.height) > 8_388_608
        {
            return Err(invalid("YUV 4:2:0 frame", "even extent / pixel budget"));
        }
        let sample = self.format.sample_bytes();
        // Both planes carry `width` samples per row: luma, or Cb/Cr pairs at half width.
        let row = self.width as usize * sample;
        let mut total = 0usize;
        for (bytes, stride, rows) in [
            (self.y, self.y_stride, self.height),
            (self.uv, self.uv_stride, self.height / 2),
        ] {
            if stride < row || stride > u32::MAX as usize || !stride.is_multiple_of(sample) {
                return Err(invalid("YUV 4:2:0 frame", "plane stride"));
            }
            let end = (rows as usize - 1)
                .checked_mul(stride)
                .and_then(|n| n.checked_add(row))
                .ok_or_else(|| invalid("YUV 4:2:0 frame", "plane arithmetic"))?;
            total = total
                .checked_add(bytes.len())
                .ok_or_else(|| invalid("YUV 4:2:0 frame", "byte arithmetic"))?;
            if bytes.len() < end || total > 32 << 20 {
                return Err(invalid("YUV 4:2:0 frame", "truncated or excessive planes"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod yuv420_tests {
    use super::*;
    #[test]
    fn nv12_view_checks_last_visible_bytes_and_independent_padding() {
        let y = [16; 11];
        let uv = [128; 4];
        let v = CpuYuv420FrameView {
            y: &y,
            uv: &uv,
            width: 4,
            height: 2,
            y_stride: 7,
            uv_stride: 4,
            timestamp: Duration::ZERO,
            format: Yuv420Format::Nv12,
            color: Yuv420Color::BT709_LIMITED,
        };
        v.validate().unwrap();
        assert!(CpuYuv420FrameView { y: &y[..10], ..v }.validate().is_err());
        assert!(CpuYuv420FrameView { uv: &uv[..3], ..v }.validate().is_err());
        assert!(CpuYuv420FrameView { width: 3, ..v }.validate().is_err());
        assert!(CpuYuv420FrameView { uv_stride: 3, ..v }.validate().is_err());
    }

    #[test]
    fn p010_view_requires_two_bytes_per_sample_and_word_aligned_pitch() {
        // 4x2 luma: 8 bytes per row; the second row starts at the 10-byte pitch.
        let y = [0; 18];
        let uv = [0; 8];
        let v = CpuYuv420FrameView {
            y: &y,
            uv: &uv,
            width: 4,
            height: 2,
            y_stride: 10,
            uv_stride: 8,
            timestamp: Duration::ZERO,
            format: Yuv420Format::P010,
            color: Yuv420Color::BT709_LIMITED,
        };
        v.validate().unwrap();
        assert_eq!(Yuv420Format::P010.bit_depth(), 10);
        assert!(CpuYuv420FrameView { y: &y[..17], ..v }.validate().is_err());
        assert!(CpuYuv420FrameView { uv: &uv[..7], ..v }.validate().is_err());
        // An NV12-sized pitch holds only half of each 16-bit row.
        assert!(CpuYuv420FrameView { y_stride: 4, ..v }.validate().is_err());
        assert!(CpuYuv420FrameView { uv_stride: 7, ..v }.validate().is_err());
        assert!(CpuYuv420FrameView { y_stride: 9, ..v }.validate().is_err());
        // The same bytes read as NV12 are a valid 8-bit frame.
        CpuYuv420FrameView {
            format: Yuv420Format::Nv12,
            ..v
        }
        .validate()
        .unwrap();
    }
}
