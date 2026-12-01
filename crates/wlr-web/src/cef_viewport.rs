use crate::{Viewport, WebError};

/// Requested logical DIP size and compositor scale, bounded from physical paint bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CefViewport {
    css: [u32; 2],
    scale120: u32,
    physical: [u32; 2],
}
impl CefViewport {
    /// Validates requested logical DIP dimensions and scale expressed in120ths.
    /// Physical dimensions follow CEF135 ScaleToCeiledSize, which can exceed the
    /// compositor nearest-pixel extent by one pixel on fractional dimensions.
    ///
    /// # Errors
    /// Rejects zero/excessive dimensions or scale, and physical paints over64MiB.
    pub fn new(css: [u32; 2], scale120: u32) -> Result<Self, WebError> {
        if css.into_iter().any(|n| n == 0 || n > 8192) || !(30..=960).contains(&scale120) {
            return Err(WebError::Limit(
                "CEF CSS extent must be1..8192 and scale30..960/120",
            ));
        }
        let scale = scale120 as f32 / 120.0;
        let physical = css.map(|n| (n as f32 * scale).ceil() as u32);
        if physical.into_iter().any(|n| n == 0 || n > 8192)
            || u64::from(physical[0]) * u64::from(physical[1]) > 16 * 1024 * 1024
        {
            return Err(WebError::Limit(
                "CEF physical paint exceeds8192axis/16MiPixel budget",
            ));
        }
        Ok(Self {
            css,
            scale120,
            physical,
        })
    }
    /// Requested logical DIP dimensions passed to CEF GetViewRect.
    /// Fractional device scaling can quantize Blink's integer DOM metrics; see
    /// [`Self::dom_inner_size`]. This is never a reduced-resolution fit.
    pub fn css_size(self) -> [u32; 2] {
        self.css
    }
    /// Predicted unzoomed window.innerWidth/innerHeight for pinned Chromium135.
    ///
    /// CEF first ceils DIP×f32 scale into physical pixels. Blink AdjustInt adds
    /// half a physical pixel for scale>1 before dividing, then its imprecise
    /// integer conversion adds0.01 and truncates. This is distinct from rounding
    /// physical/scale to nearest. Pages changing browser zoom need another contract.
    /// Source: Chromium9ba7e609d28c509a8ce9265c2247065d8d251173,
    /// core/layout/adjust_for_absolute_zoom.h45–57 and core/css/css_primitive_value.h47–52.
    pub fn dom_inner_size(self) -> [u32; 2] {
        let scale = self.scale120 as f32 / 120.0;
        self.physical.map(|pixels| {
            if scale == 1.0 {
                return pixels;
            }
            let adjusted = pixels as f32 + if scale > 1.0 { 0.5 } else { 0.0 };
            (f64::from(adjusted / scale) + 0.01) as u32
        })
    }
    /// Expected physical width/height in the CEF OnPaint callback.
    pub fn physical_size(self) -> [u32; 2] {
        self.physical
    }
    /// Compositor device scale in120ths (150 means1.25).
    pub fn scale120(self) -> u32 {
        self.scale120
    }
}
impl From<Viewport> for CefViewport {
    fn from(value: Viewport) -> Self {
        // Generic Viewport is already nonzero and <=2048 peraxis, at scale1.
        Self {
            css: [value.width(), value.height()],
            scale120: 120,
            physical: [value.width(), value.height()],
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fractional_scale_preserves_css_and_actual_output_pixels() {
        let viewport = CefViewport::new([2304, 1440], 150).expect("actual125percent output");
        assert_eq!(viewport.css_size(), [2304, 1440]);
        assert_eq!(viewport.physical_size(), [2880, 1800]);
        assert_eq!(
            CefViewport::new([701, 503], 150).unwrap().physical_size(),
            [877, 629]
        );
    }
    #[test]
    fn oversized_or_empty_paints_fail_before_browser_allocation() {
        for (css, scale) in [
            ([0, 1], 120),
            ([8193, 100], 120),
            ([4096, 4096], 240),
            ([100, 100], 0),
        ] {
            assert!(CefViewport::new(css, scale).is_err());
        }
        assert!(CefViewport::new([3840, 2160], 120).is_ok());
    }
    #[test]
    fn blink_integer_dom_quantization_is_separate_from_requested_dips() {
        for (css, scale, physical, dom) in [
            ([701, 503], 150, [877, 629], [702, 503]),
            ([2304, 1440], 150, [2880, 1800], [2304, 1440]),
            ([1440, 2304], 150, [1800, 2880], [1440, 2304]),
            ([5, 7], 144, [6, 9], [5, 7]),
            ([701, 503], 120, [701, 503], [701, 503]),
            ([701, 503], 30, [176, 126], [704, 504]),
            ([701, 503], 60, [351, 252], [702, 504]),
            ([101, 73], 960, [808, 584], [101, 73]),
        ] {
            let viewport = CefViewport::new(css, scale).unwrap();
            assert_eq!(viewport.css_size(), css);
            assert_eq!(viewport.physical_size(), physical);
            assert_eq!(viewport.dom_inner_size(), dom);
        }
    }
}
