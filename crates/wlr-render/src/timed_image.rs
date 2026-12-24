//! Per-GPU-usage frame sources of timed image targets: immutable compressed
//! frames selected by the active clock, or frames the host decodes from a
//! scene video out of process (decision `text/video-in-tex-out-of-process`).
use std::time::Duration;

use wlr_content::{
    CpuFrameView, FrameStore, RawImage, RawImageSource, TextureAddress, TextureFilter,
    TextureSampling, VideoTextureBinding, VideoTextureId,
};

use super::{
    Gpu, ImageTarget, RenderError, authored,
    frame_upload::{FrameUploads, UploadLayout},
};

/// How frames are uploaded: in the stored layout, or as the canvas when the GPU
/// cannot sample it.
fn upload_layout(frames: &FrameStore, bc: bool) -> UploadLayout {
    let texels = authored::upload_texels(frames.texels(), frames.storage(), false, bc);
    let extent = if texels == frames.texels() {
        frames.storage()
    } else {
        frames.extent()
    };
    UploadLayout { texels, extent }
}

/// Bytes one GPU usage of an imported picture or animation holds: its canvas,
/// the upload buffers of an animation and, for block-compressed frames, the
/// level each shown frame is copied from.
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
    let RawImage::Animated(frames) = source.image() else {
        return Ok(canvas);
    };
    let layout = upload_layout(frames, bc);
    // Also checks the level against the texture limits.
    authored::rgba_bytes(layout.extent)?;
    let level = if layout.texels.is_block_compressed() {
        layout
            .texels
            .level_bytes(layout.extent)
            .and_then(|bytes| bytes.checked_add(authored::COPY_UNIFORM_BYTES))
    } else {
        Some(0)
    };
    level
        .and_then(|bytes| bytes.checked_add(canvas))
        .and_then(|bytes| bytes.checked_add(layout.reservation()))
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
    if let RawImage::Animated(store) = source.image()
        && upload_layout(store, gpu.bc_textures())
            .texels
            .is_block_compressed()
    {
        frames.crop = Some(Box::new(FrameCrop::new(gpu, store)?));
    }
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
    /// Position and frame of the production being recorded; the canvas holds the
    /// frame once that production is submitted.
    recorded: Option<(Duration, usize)>,
    /// Position of the last submitted update.
    position: Option<Duration>,
    uploads: FrameUploads,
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

    /// Forgets what a production that was never submitted recorded.
    pub(super) fn begin_production(&mut self) {
        if let Self::Retained(frames) = self {
            frames.recorded = None;
        }
    }

    /// Takes the recorded frame as shown and prepares the next one.
    pub(super) fn production_submitted(&mut self, gpu: &Gpu) {
        if let Self::Retained(frames) = self {
            frames.submitted(gpu);
        }
    }

    /// Frees the upload buffers of a display that stops for long.
    pub(super) fn release_uploads(&mut self) {
        if let Self::Retained(frames) = self {
            frames.uploads = FrameUploads::default();
        }
    }

    pub(super) fn upload_buffers(&self) -> usize {
        match self {
            Self::Retained(frames) => frames.uploads.buffers(),
            Self::Video(_) => 0,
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
            recorded: None,
            position: None,
            uploads: FrameUploads::default(),
            crop: None,
            clock: None,
        }
    }

    fn is_animated(&self) -> bool {
        self.source.frame_count() > 1
    }

    /// The frame to put into the canvas for `time`, unless it already holds it.
    fn select(&mut self, time: Duration) -> Option<usize> {
        let position = self.clock.unwrap_or(time);
        let index = self.source.frame_index(position);
        self.recorded = Some((position, index));
        // The canvas counts as written only after the submission.
        (self.shown.take() != Some(index)).then_some(index)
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
        let layout = upload_layout(frames, gpu.bc_textures());
        let level = self.crop.as_ref().map_or(target, |crop| &crop.level);
        if self.uploads.copy(encoder, index, layout, &level.texture) {
            level.source_uploads.record();
        } else if layout.texels == frames.texels() {
            let mut pixels = Vec::new();
            frames.expand(index, &mut pixels);
            level.write_source_pixels(gpu, 0, layout.extent, &pixels, layout.texels);
        } else {
            level.write_source(gpu, 0, &frames.rgba(index));
        }
        if let Some(crop) = &self.crop {
            crop.copy
                .draw_from(gpu, encoder, &target.view, frames.offset(index));
            target.source_uploads.record();
        }
    }

    fn submitted(&mut self, gpu: &Gpu) {
        let Some((position, index)) = self.recorded.take() else {
            return;
        };
        self.shown = Some(index);
        let step = self
            .position
            .replace(position)
            .map_or(Duration::ZERO, |last| position.saturating_sub(last));
        let RawImage::Animated(frames) = self.source.image() else {
            return;
        };
        self.uploads.submitted(gpu);
        // The next production comes a step later; a slower one skips frames.
        let expected = frames.frame_index(position.saturating_add(step));
        let next = if expected == index {
            frames.following(position)
        } else {
            Some(expected)
        };
        if let Some(next) = next {
            let layout = upload_layout(frames, gpu.bc_textures());
            self.uploads.prepare(gpu, &self.source, next, layout);
        }
    }
}

#[cfg(test)]
#[path = "timed_image_tests.rs"]
mod tests;
