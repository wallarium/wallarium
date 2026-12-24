//! Per-GPU-usage frame sources of timed image targets: immutable compressed
//! frames selected by the active clock, or frames the host decodes from a
//! scene video out of process (decision `text/video-in-tex-out-of-process`).
use std::time::Duration;

use wlr_content::{
    CpuFrameView, FrameStore, RawImage, RawImageSource, TexelLayout, TextureAddress, TextureFilter,
    TextureSampling, VideoTextureBinding, VideoTextureId,
};

use super::{Gpu, ImageTarget, RenderError, authored};

/// The native level an animated frame is uploaded in before the GPU copies its
/// canvas out of it, when the device samples the stored layout.
fn native_level(source: &RawImageSource, bc: bool) -> Option<&FrameStore> {
    match source.image() {
        RawImage::Animated(frames)
            if frames.texels().is_block_compressed()
                && authored::upload_texels(frames.texels(), frames.storage(), false, bc)
                    == frames.texels() =>
        {
            Some(frames)
        }
        _ => None,
    }
}

/// Bytes one GPU usage of an imported picture or animation holds: its canvas
/// and, for block-compressed frames, the level each shown frame is copied from.
/// The pixels themselves are owned and accounted by Content.
pub(super) fn reservation(source: &RawImageSource, bc: bool) -> Result<u64, RenderError> {
    let canvas = authored::rgba_bytes(source.extent())?;
    if let RawImage::Static(image) = source.image()
        && image.rgba.len() as u64 != canvas
    {
        return Err(RenderError::Input(
            "raw image bytes disagree with its canvas".into(),
        ));
    }
    let Some(frames) = native_level(source, bc) else {
        return Ok(canvas);
    };
    // Also checks the level against the texture limits.
    authored::rgba_bytes(frames.storage())?;
    frames
        .texels()
        .level_bytes(frames.storage())
        .and_then(|bytes| bytes.checked_add(canvas + authored::COPY_UNIFORM_BYTES))
        .ok_or_else(|| RenderError::Input("animated frame level bytes overflow".into()))
}

/// Creates the canvas of an imported source and what updates it. A still picture
/// is uploaded here; an animation writes its first canvas before the first draw.
pub(super) fn prepare(
    gpu: &Gpu,
    source: &RawImageSource,
) -> Result<(ImageTarget, TimedSource), RenderError> {
    reservation(source, gpu.bc_textures())?;
    let target = match source.image() {
        RawImage::Static(image) => authored::checked(gpu, || ImageTarget::upload(gpu, image))?,
        _ => authored::new_target(gpu, source.extent())?,
    };
    let mut frames = RetainedFrames::new(source);
    frames.crop = native_level(source, gpu.bc_textures())
        .map(|frames| FrameCrop::new(gpu, frames).map(Box::new))
        .transpose()?;
    Ok((target, TimedSource::Retained(frames)))
}

/// A video usage reserves one canvas of its logical extent; the host's
/// frames are never retained by the renderer.
pub(super) fn video_reservation(binding: &VideoTextureBinding) -> Result<u64, RenderError> {
    authored::rgba_bytes(binding.extent())
}

/// Where a timed target's frames come from.
#[derive(Debug)]
pub(super) enum TimedSource {
    /// Immutable compressed frames, selected by the scene clock or a script-owned position.
    Retained(RetainedFrames),
    /// Frames the host decodes from a scene video and hands to the renderer.
    Video(VideoFrames),
}

#[derive(Debug)]
pub(super) struct RetainedFrames {
    source: RawImageSource,
    /// Frame the canvas holds; `None` until an animation's first update.
    shown: Option<usize>,
    /// The expanded frame, kept to reuse its memory.
    level: Vec<u8>,
    crop: Option<Box<FrameCrop>>,
    /// Script-owned animation position (`ITextureAnimation` detached from
    /// the shared clock, decision `scene/get-texture-animation`); `None` follows the scene clock.
    clock: Option<Duration>,
}

/// Copies the canvas out of an uploaded block-compressed level: a frame may start
/// inside a block, which neither an upload nor a texture copy can express.
#[derive(Debug)]
struct FrameCrop {
    level: ImageTarget,
    copy: authored::CropCopy,
}

impl FrameCrop {
    fn new(gpu: &Gpu, frames: &FrameStore) -> Result<Self, RenderError> {
        authored::checked(gpu, || {
            let [width, height] = frames.storage();
            let format = authored::texture_format(frames.texels());
            let level = ImageTarget::upload_only(gpu, width, height, format)?;
            // Texels map one to one, so no neighbour may leak into the canvas.
            let nearest = TextureSampling {
                address: TextureAddress::ClampToEdge,
                mag: TextureFilter::Nearest,
                min: TextureFilter::Nearest,
                mip: TextureFilter::Nearest,
            };
            let copy =
                authored::CropCopy::new(gpu, &level, frames.extent(), frames.storage(), nearest)?;
            Ok(Self { level, copy })
        })
    }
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

    /// Puts the frame active at `time` into the canvas, recording into `encoder`
    /// when the GPU copies it; a video target keeps the host's last frame.
    pub(super) fn update(
        &mut self,
        gpu: &Gpu,
        encoder: &mut wgpu::CommandEncoder,
        target: &ImageTarget,
        time: Duration,
    ) {
        match self {
            Self::Retained(frames) => frames.update(gpu, encoder, target, time),
            Self::Video(_) => {}
        }
    }

    /// Makes the next update write the canvas again: the frame it recorded last
    /// may never have reached the queue.
    pub(super) fn forget_frame(&mut self) {
        if let Self::Retained(frames) = self
            && matches!(frames.source.image(), RawImage::Animated(_))
        {
            frames.shown = None;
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
            // immutable pixels are shared, never GPU upload state.
            source: source.clone(),
            shown: matches!(source.image(), RawImage::Static(_)).then_some(0),
            level: Vec::new(),
            crop: None,
            clock: None,
        }
    }

    fn is_animated(&self) -> bool {
        self.source.frame_count() > 1
    }

    /// The frame to put into the canvas for `time`, unless it already holds it.
    fn select(&mut self, time: Duration) -> Option<usize> {
        let index = self.source.frame_index(self.clock.unwrap_or(time));
        (self.shown.replace(index) != Some(index)).then_some(index)
    }

    fn update(
        &mut self,
        gpu: &Gpu,
        encoder: &mut wgpu::CommandEncoder,
        target: &ImageTarget,
        time: Duration,
    ) {
        let Some(index) = self.select(time) else {
            return;
        };
        // A still picture is uploaded by its preparation and never changes.
        let RawImage::Animated(frames) = self.source.image() else {
            return;
        };
        if let Some(crop) = &self.crop {
            frames.expand(index, &mut self.level);
            let storage = frames.storage();
            crop.level
                .write_source_pixels(gpu, 0, storage, &self.level, frames.texels());
            crop.copy
                .draw_from(gpu, encoder, &target.view, frames.offset(index));
            target.source_uploads.record();
        } else if frames.texels() == TexelLayout::Rgba8 {
            frames.expand(index, &mut self.level);
            target.write_source_pixels(gpu, 0, frames.extent(), &self.level, TexelLayout::Rgba8);
        } else {
            target.write_source(gpu, 0, &frames.rgba(index));
        }
    }
}

#[cfg(test)]
#[path = "timed_image_tests.rs"]
mod tests;
