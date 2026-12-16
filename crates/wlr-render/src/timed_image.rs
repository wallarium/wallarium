//! Per-GPU-usage frame sources of timed image targets: immutable retained
//! frames selected by the active clock, or frames the host decodes from a
//! scene video out of process (decision `text/video-in-tex-out-of-process`).
use std::time::Duration;

use wlr_content::{
    CpuFrameView, DecodedImage, RawImageSource, VideoTextureBinding, VideoTextureId,
};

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

/// A video usage reserves one canvas of its logical extent; the host's
/// frames are never retained by the renderer.
pub(super) fn video_reservation(binding: &VideoTextureBinding) -> Result<u64, RenderError> {
    authored::rgba_bytes(binding.extent())
}

/// Where a timed target's frames come from.
#[derive(Debug)]
pub(super) enum TimedSource {
    /// Immutable decoded frames, selected by the scene clock or a script-owned position.
    Retained(RetainedFrames),
    /// Frames the host decodes from a scene video and hands to the renderer.
    Video(VideoFrames),
}

#[derive(Debug)]
pub(super) struct RetainedFrames {
    source: RawImageSource,
    uploaded: usize,
    /// Script-owned animation position (`ITextureAnimation` detached from
    /// the shared clock, decision `scene/get-texture-animation`); `None` follows the scene clock.
    clock: Option<Duration>,
}

#[derive(Debug)]
pub(super) struct VideoFrames {
    id: VideoTextureId,
    extent: [u32; 2],
    /// Whether the host has written a frame into the target yet; an empty
    /// canvas is never shown.
    received: bool,
}

impl TimedSource {
    /// Initial GPU preparation uploads frame zero. The first render still selects
    /// its actual active timestamp before draws, including reconnect/seek.
    pub(super) fn new(source: &RawImageSource) -> Self {
        Self::Retained(RetainedFrames::new(source))
    }

    /// A target of the binding's extent that waits for the host's first frame.
    pub(super) fn video(binding: &VideoTextureBinding) -> Self {
        Self::Video(VideoFrames {
            id: binding.id(),
            extent: binding.extent(),
            received: false,
        })
    }

    /// Video frames change with the host's playback, retained ones with the clock.
    pub(super) fn is_animated(&self) -> bool {
        match self {
            Self::Retained(frames) => frames.is_animated(),
            Self::Video(_) => true,
        }
    }

    /// Pins frame selection to a script-owned position, or returns it to the
    /// scene clock with `None`. Takes effect on the next update.
    ///
    /// # Errors
    /// A video has no `ITextureAnimation` position; its playback belongs to the host.
    pub(super) fn set_clock(&mut self, clock: Option<Duration>) -> Result<(), RenderError> {
        match self {
            Self::Retained(frames) => {
                frames.clock = clock;
                Ok(())
            }
            Self::Video(video) => Err(RenderError::Input(format!(
                "video texture {} has no texture animation position",
                video.id
            ))),
        }
    }

    /// Uploads the retained frame active at `time`; a video target keeps the
    /// host's last frame.
    pub(super) fn update(&mut self, gpu: &Gpu, target: &ImageTarget, time: Duration) {
        match self {
            Self::Retained(frames) => {
                frames.upload_if_changed(time, |frame| target.write_source(gpu, 0, frame));
            }
            Self::Video(_) => {}
        }
    }

    /// The video id of a target that has not received a frame yet.
    pub(super) fn missing_frame(&self) -> Option<VideoTextureId> {
        match self {
            Self::Video(video) if !video.received => Some(video.id),
            Self::Retained(_) | Self::Video(_) => None,
        }
    }

    /// The scene video this target shows, if any.
    pub(super) fn video_id(&self) -> Option<VideoTextureId> {
        match self {
            Self::Video(video) => Some(video.id),
            Self::Retained(_) => None,
        }
    }

    /// Writes a host frame into the target when it shows video `id`; `Ok(false)`
    /// when it shows another source. Every binding of one video shares its
    /// extent, so a mismatch is refused before the first target is written.
    ///
    /// # Errors
    /// A frame whose extent differs from the video's logical extent.
    pub(super) fn write_video_frame(
        &mut self,
        gpu: &Gpu,
        target: &ImageTarget,
        id: VideoTextureId,
        frame: CpuFrameView<'_>,
    ) -> Result<bool, RenderError> {
        match self {
            Self::Video(video) if video.id == id => {
                let [width, height] = video.extent;
                if [frame.width, frame.height] != video.extent {
                    return Err(RenderError::Input(format!(
                        "video texture {id} frame {}x{} differs from its {width}x{height} extent",
                        frame.width, frame.height
                    )));
                }
                target.write_source_frame(gpu, frame);
                video.received = true;
                Ok(true)
            }
            Self::Retained(_) | Self::Video(_) => Ok(false),
        }
    }
}

impl RetainedFrames {
    fn new(source: &RawImageSource) -> Self {
        Self {
            // Scene and each output renderer have independent lifetimes. Only
            // immutable decoded pixels are shared, never GPU upload state.
            source: source.clone(),
            uploaded: 0,
            clock: None,
        }
    }

    fn is_animated(&self) -> bool {
        self.source.frame_count() > 1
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
}

#[cfg(test)]
#[path = "timed_image_tests.rs"]
mod tests;
