//! Scene video textures (MP4 inside TEX): decodes each shown video out of
//! process and gives the renderer the frame of the active scene clock
//! (decisions `text/video-in-tex-out-of-process`, `text/video-texture-audio-muted`).
//!
//! Each distinct video plays through one [`VideoPlayback`] with RGBA software
//! output; the decoder never reads the audio track.
//!
//! Live presentation anchors each loop at the scene media time of the service
//! that collects its first frame: zero on the local active clock, the current
//! position on a hosted sound clock. It then shows the newest frame whose PTS
//! is at most the time since that anchor, modulo the loop. The live loop
//! period is the decoded end of a pass (last PTS plus its duration), the one
//! `VideoPlayback` uses for video wallpapers; offline capture takes the exact
//! frame at `time mod` the probed duration of the video stream. For a
//! constant-rate stream both periods are equal.
use std::{fs::File, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use wlr_content::{Scene, SceneVideoTexture, VideoTextureId};
use wlr_render::{Gpu, SceneRenderer};
use wlr_video::{PrepareCancel, PrepareStage, VideoDecodePolicy, VideoFrame, VideoOutput};

use crate::{
    media_snapshot::MediaSnapshotBatch,
    video::{PresentedVideoFrame, VideoPlayback},
};

/// The decoders of one scene's video textures, owned for the scene's lifetime.
/// A scene without video textures holds an empty set.
pub(crate) struct SceneVideos {
    videos: Vec<SceneVideo>,
    /// One budget of all the videos: the spool copy, every probe and the wait for the
    /// first frames. The stop request of the source ends it, for the copy and the probes
    /// block the presenting thread.
    preparation: PrepareCancel,
}

struct SceneVideo {
    id: VideoTextureId,
    /// Relative TEX asset path, for diagnostics.
    name: String,
    /// Non-zero duration of the video stream: the loop period of capture.
    duration: Duration,
    playback: VideoPlayback,
    first: FirstFrame,
}

/// How far a video is from being shown.
enum FirstFrame {
    /// No frame decoded yet.
    Waiting,
    /// The frame at time zero, held until the next production writes it.
    Staged(VideoFrame),
    /// The renderer holds a frame of this video.
    Written,
}

impl SceneVideos {
    /// Copies each video `renderer` shows into one spool batch and opens one
    /// decoder per video, checking the stream against its TEX. The first
    /// frames arrive through [`Self::service`] within `preparation`.
    ///
    /// # Errors
    /// Spool or decoder failure, a stream whose size disagrees with its TEX or
    /// that has no duration, cancellation or the preparation deadline.
    /// Decoders opened before a failure are stopped.
    pub(crate) fn open(
        scene: &Scene,
        renderer: &SceneRenderer,
        preparation: PrepareCancel,
    ) -> Result<Self> {
        let mut videos = Self {
            videos: Vec::new(),
            preparation,
        };
        let shown = renderer.video_textures();
        if shown.is_empty() {
            return Ok(videos);
        }
        let textures = scene.video_textures();
        let textures = shown
            .iter()
            .map(|id| {
                textures
                    .iter()
                    .find(|texture| texture.id == *id)
                    .map(Arc::clone)
                    .with_context(|| format!("renderer shows video texture {id} the scene lacks"))
            })
            .collect::<Result<Vec<_>>>()?;
        let lengths: Vec<_> = textures
            .iter()
            .map(|texture| texture.source.len())
            .collect();
        let control = &videos.preparation;
        let mut batch = MediaSnapshotBatch::open(&lengths, control)
            .context("snapshotting scene video textures")?;
        for texture in &textures {
            let video = control
                .check(PrepareStage::Snapshot)
                .map_err(anyhow::Error::from)
                .and_then(|()| batch.snapshot(&texture.source, control))
                .and_then(|file| SceneVideo::open(texture, file, control))
                .with_context(|| format!("scene video texture {}", texture.name));
            match video {
                Ok(video) => {
                    control.progress();
                    videos.videos.push(video);
                }
                Err(error) => return Err(videos.fail(error)),
            }
        }
        Ok(videos)
    }

    /// Whether every video has a frame to show: the scene may be activated.
    pub(crate) fn ready(&self) -> bool {
        self.videos
            .iter()
            .all(|video| !matches!(video.first, FirstFrame::Waiting))
    }

    /// Collects the first frame of every video still waiting for one, without
    /// blocking; the next production writes it. The first poll anchors the
    /// video's loop at scene media `time`.
    ///
    /// # Errors
    /// Decoder failure, a non-RGBA frame, or cancellation or the preparation
    /// deadline while a video still waits after this poll; every decoder is
    /// stopped then. A frame decoded before a late service still counts.
    pub(crate) fn service(&mut self, time: Duration) -> Result<()> {
        if self.ready() {
            return Ok(());
        }
        let result = self.videos.iter_mut().try_for_each(|video| {
            video
                .poll_first(time, &self.preparation)
                .with_context(|| format!("scene video texture {}", video.name))
        });
        let result = result.and_then(|()| {
            if self.ready() {
                Ok(())
            } else {
                self.preparation
                    .check(PrepareStage::FirstFrame)
                    .map_err(anyhow::Error::from)
            }
        });
        result
            .context("waiting for the first scene video frames")
            .map_err(|error| self.fail(error))
    }

    /// Writes every pending first frame, then the newest frame due at active
    /// scene `time` of every video that has a new one. A video still without
    /// a frame leaves the renderer to refuse the production.
    ///
    /// # Errors
    /// As [`Self::service`], or a decoder failure or a frame the renderer rejects.
    pub(crate) fn update(
        &mut self,
        renderer: &mut SceneRenderer,
        gpu: &Gpu,
        time: Duration,
    ) -> Result<()> {
        self.service(time)?;
        for video in &mut self.videos {
            if matches!(video.first, FirstFrame::Waiting) {
                continue;
            }
            if let FirstFrame::Staged(frame) =
                std::mem::replace(&mut video.first, FirstFrame::Written)
            {
                video.write(renderer, gpu, &frame)?;
            }
            let frame = video
                .playback
                .poll_output(time)
                .and_then(|frame| frame.map(rgba).transpose())
                .with_context(|| format!("scene video texture {}", video.name))?;
            if let Some(frame) = frame {
                video.write(renderer, gpu, &frame)?;
            }
        }
        Ok(())
    }

    /// Writes the exact frame at `time mod duration` of every video: the
    /// deterministic frame of an offline capture.
    ///
    /// # Errors
    /// A decoder failure, the capture decode budget, or a rejected frame.
    pub(crate) fn capture(
        &mut self,
        renderer: &mut SceneRenderer,
        gpu: &Gpu,
        time: Duration,
    ) -> Result<()> {
        for video in &mut self.videos {
            let frame = video
                .playback
                .capture_output(loop_time(time, video.duration))
                .and_then(rgba)
                .with_context(|| format!("scene video texture {}", video.name))?;
            video.write(renderer, gpu, &frame)?;
            video.first = FirstFrame::Written;
        }
        Ok(())
    }

    /// Media time now runs at `rate` of the presenter's wall time.
    pub(crate) fn set_playback_rate(&mut self, rate: wlr_control::protocol::PlaybackRate) {
        for video in &mut self.videos {
            video.playback.set_playback_rate(rate);
        }
    }

    /// Stops and reaps every decoder; the first failure is returned after all
    /// were stopped. Repeated calls are harmless.
    ///
    /// # Errors
    /// A decoder whose teardown failed.
    pub(crate) fn stop(&mut self) -> Result<()> {
        let mut first = None;
        for video in &mut self.videos {
            if let Err(error) = video.playback.stop() {
                first.get_or_insert(
                    error.context(format!("stopping scene video texture {}", video.name)),
                );
            }
        }
        first.map_or(Ok(()), Err)
    }

    /// Stops every decoder after `primary` failed, keeping both errors.
    fn fail(&mut self, primary: anyhow::Error) -> anyhow::Error {
        crate::web::finish(Err::<(), _>(primary), self.stop())
            .expect_err("a failed preparation stays failed after cleanup")
    }
}

/// The loop length of a stream that fits its TEX.
fn loop_duration(texture: &SceneVideoTexture, info: &wlr_video::VideoInfo) -> Result<Duration> {
    let [width, height] = texture.extent;
    ensure!(
        [info.width, info.height] == texture.extent,
        "stream is {}x{}, the TEX declares {width}x{height}",
        info.width,
        info.height,
    );
    // The video stream's own duration, not the container's: an audio
    // track (never played) can outlast the frames.
    info.stream_duration
        .filter(|duration| !duration.is_zero())
        .context("video stream has no finite non-zero duration")
}

impl SceneVideo {
    fn open(texture: &SceneVideoTexture, file: File, control: &PrepareCancel) -> Result<Self> {
        let mut playback = VideoPlayback::new_with_output(
            file,
            VideoOutput::RgbaSrgb,
            VideoDecodePolicy::Software,
            control,
        )?;
        let duration = match loop_duration(texture, playback.info()) {
            Ok(duration) => duration,
            Err(refusal) => return Err(crate::cleanup::failed(refusal, playback.stop())),
        };
        Ok(Self {
            id: texture.id,
            name: texture.name.clone(),
            duration,
            playback,
            first: FirstFrame::Waiting,
        })
    }

    /// Stages the first frame once the decoder has it. `VideoPlayback` anchors
    /// its loop at the time of its first poll.
    fn poll_first(&mut self, time: Duration, preparation: &PrepareCancel) -> Result<()> {
        if matches!(self.first, FirstFrame::Waiting)
            && let Some(frame) = self.playback.poll_output(time)?
        {
            self.first = FirstFrame::Staged(rgba(frame)?);
            preparation.progress();
        }
        Ok(())
    }

    fn write(&self, renderer: &mut SceneRenderer, gpu: &Gpu, frame: &VideoFrame) -> Result<()> {
        renderer
            .set_video_frame(gpu, self.id, crate::video::view(frame))
            .with_context(|| format!("scene video texture {}", self.name))
    }
}

/// The packed RGBA frame `VideoOutput::RgbaSrgb` decoders publish.
fn rgba(frame: PresentedVideoFrame) -> Result<VideoFrame> {
    match frame {
        PresentedVideoFrame::Rgba(frame) => Ok(frame),
        other => bail!("decoder published {} instead of RGBA", other.output_label()),
    }
}

/// Position of `time` inside a loop of `duration` (non-zero).
fn loop_time(time: Duration, duration: Duration) -> Duration {
    const NANOS: u128 = 1_000_000_000;
    let offset = time.as_nanos() % duration.as_nanos();
    // The remainder is below `duration`, so its whole seconds fit a Duration.
    Duration::new(
        u64::try_from(offset / NANOS).expect("seconds below a Duration's fit u64"),
        u32::try_from(offset % NANOS).expect("sub-second nanoseconds fit u32"),
    )
}

#[cfg(test)]
#[path = "../tests/scene_video/fixture.rs"]
pub(crate) mod fixture;

#[cfg(test)]
#[path = "scene_video_tests.rs"]
pub(crate) mod tests;
