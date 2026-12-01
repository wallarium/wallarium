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

/// Borrowed NV12 planes for the opt-in opaque BT.709 limited-range GPU profile.
/// Values are Y'CbCr, NOT encoded sRGB. The conversion uses the source 420 block
/// reconstruction before nonlinear transfer and before presentation filtering.
#[derive(Debug, Clone, Copy)]
pub struct CpuNv12FrameView<'a> {
    /// Luma bytes, top row first. Last-row padding is optional.
    pub y: &'a [u8],
    /// Interleaved Cb/Cr bytes, width bytes per visible row and height/2 rows.
    pub uv: &'a [u8],
    /// Even visible luma width.
    pub width: u32,
    /// Even visible luma height.
    pub height: u32,
    /// Luma row pitch.
    pub y_stride: usize,
    /// Chroma row pitch.
    pub uv_stride: usize,
    /// Source scheduler timestamp; rendering never rewrites it.
    pub timestamp: Duration,
}
impl CpuNv12FrameView<'_> {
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
            return Err(invalid("NV12 frame", "even extent / pixel budget"));
        }
        let mut total = 0usize;
        for (bytes, stride, rows) in [
            (self.y, self.y_stride, self.height),
            (self.uv, self.uv_stride, self.height / 2),
        ] {
            if stride < self.width as usize || stride > u32::MAX as usize {
                return Err(invalid("NV12 frame", "plane stride"));
            }
            let end = (rows as usize - 1)
                .checked_mul(stride)
                .and_then(|n| n.checked_add(self.width as usize))
                .ok_or_else(|| invalid("NV12 frame", "plane arithmetic"))?;
            total = total
                .checked_add(bytes.len())
                .ok_or_else(|| invalid("NV12 frame", "byte arithmetic"))?;
            if bytes.len() < end || total > 32 << 20 {
                return Err(invalid("NV12 frame", "truncated or excessive planes"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod nv12_tests {
    use super::*;
    #[test]
    fn nv12_view_checks_last_visible_bytes_and_independent_padding() {
        let y = [16; 11];
        let uv = [128; 4];
        let v = CpuNv12FrameView {
            y: &y,
            uv: &uv,
            width: 4,
            height: 2,
            y_stride: 7,
            uv_stride: 4,
            timestamp: Duration::ZERO,
        };
        v.validate().unwrap();
        assert!(CpuNv12FrameView { y: &y[..10], ..v }.validate().is_err());
        assert!(CpuNv12FrameView { uv: &uv[..3], ..v }.validate().is_err());
        assert!(CpuNv12FrameView { width: 3, ..v }.validate().is_err());
        assert!(CpuNv12FrameView { uv_stride: 3, ..v }.validate().is_err());
    }
}
