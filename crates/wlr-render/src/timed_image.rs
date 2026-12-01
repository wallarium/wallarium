//! Per-GPU-usage immutable source ownership and active-clock upload selection.
use std::time::Duration;

use wlr_content::{DecodedImage, RawImageSource};

use super::{Gpu, ImageTarget, RenderError, authored};

/// Validates every retained canvas before any GPU allocation. CPU retained bytes
/// are owned/accounted by Content; each GPU usage reserves only one canvas.
pub(super) fn reservation(source: &RawImageSource) -> Result<u64, RenderError> {
    let extent = source.extent();
    let canvas = authored::rgba_bytes(extent)?;
    let mut count = 0usize;
    let mut bytes = 0u64;
    for frame in source.frames() {
        if [frame.width, frame.height] != extent || frame.rgba.len() as u64 != canvas {
            return Err(RenderError::Input(
                "raw frame dimensions/bytes disagree with canvas".into(),
            ));
        }
        count += 1;
        if count > 512 {
            return Err(RenderError::Input(
                "raw image exceeds 512 retained frames".into(),
            ));
        }
        bytes = bytes
            .checked_add(canvas)
            .ok_or_else(|| RenderError::Input("raw retained bytes overflow".into()))?;
    }
    if count == 0 || count != source.frame_count() || bytes != source.decoded_bytes() as u64 {
        return Err(RenderError::Input(
            "raw retained frame count/bytes disagree".into(),
        ));
    }
    Ok(canvas)
}

#[derive(Debug)]
pub(super) struct TimedSource {
    source: RawImageSource,
    uploaded: usize,
    /// Script-owned animation position (`ITextureAnimation` detached from
    /// the shared clock, decision `scene/get-texture-animation`); `None` follows the scene clock.
    clock: Option<Duration>,
}
impl TimedSource {
    /// Initial GPU preparation uploads frame zero. The first render still selects
    /// its actual active timestamp before draws, including reconnect/seek.
    pub(super) fn new(source: &RawImageSource) -> Self {
        Self {
            // Scene and each output renderer have independent lifetimes. Only
            // immutable decoded pixels are shared, never GPU upload state.
            source: source.clone(),
            uploaded: 0,
            clock: None,
        }
    }

    pub(super) fn is_animated(&self) -> bool {
        self.source.frame_count() > 1
    }

    /// Pins frame selection to a script-owned position, or returns it to the
    /// scene clock with `None`. Takes effect on the next update.
    pub(super) fn set_clock(&mut self, clock: Option<Duration>) {
        self.clock = clock;
    }

    fn upload_if_changed(&mut self, time: Duration, upload: impl FnOnce(&DecodedImage)) -> bool {
        let time = self.clock.unwrap_or(time);
        let index = self.source.frame_index(time);
        if index == self.uploaded {
            return false;
        }
        upload(self.source.frame_at(time));
        self.uploaded = index;
        true
    }

    pub(super) fn update(&mut self, gpu: &Gpu, target: &ImageTarget, time: Duration) {
        self.upload_if_changed(time, |frame| target.write_source(gpu, 0, frame));
    }
}

#[cfg(test)]
#[path = "timed_image_tests.rs"]
mod tests;
