//! Video source of a Shared group: one decoder, one media clock and at most
//! one sound for every output of the group.
//!
//! A decoded frame is uploaded once ([`VideoProducer::produce`]) and composed
//! into each output at the output's own extent with the same placement as
//! an independent Video session ([`wlr_render::FrameRenderer::compose`]). The
//! frame is chosen by the group's media time, so every output shows the frame
//! with the same PTS; only the output's own present schedule differs.
use crate::cleanup::Cleanup;
use crate::video::{LiveVideoPlayback, PresentedVideoFrame};
use std::time::Duration;
use wlr_render::{
    FrameRenderer, Gpu, ProductionStatistics, RenderError, shared_scene::Publication,
};

/// Everything a Video group needs before its first surface chooses the format.
pub(crate) struct VideoStart<'source> {
    /// The verified video entry of the project.
    pub input: std::fs::File,
    /// Preferred decoder output, narrowed to what the group's GPU converts;
    /// streams outside the 4:2:0 profile stay RGBA.
    pub output: wlr_video::VideoOutput,
    /// The group's single sound: playback options and its playback group.
    /// `None` plays silently (volume 0, or the manager hosts no Video audio).
    pub sound: Option<(wlr_audio::PlaybackOptions, crate::audio::GroupClient)>,
    pub management: Option<&'source crate::manager::WorkerControl>,
    pub stop: &'source wlr_platform::StopToken,
    /// Fit and position of the frame on every output.
    pub placement: wlr_render::Placement,
}

/// The decoder, its staged frame and the one GPU upload all outputs compose.
pub(crate) struct VideoProducer {
    renderer: FrameRenderer,
    playback: Box<LiveVideoPlayback>,
    /// Frame selected by the media clock, not yet uploaded.
    staged: Option<PresentedVideoFrame>,
    /// PTS of the uploaded frame (tests prove what every output composes).
    #[cfg(test)]
    shown: Option<Duration>,
    desktop_paused: bool,
    /// Desktop mute or the wallpaper's mute, as last applied.
    desktop_muted: bool,
    /// The wallpaper's volume as last applied; `None` until the first sync.
    gain: Option<f32>,
    reported_missing_audio: bool,
    /// Media time of the latest service: the next frame deadline is relative to it.
    elapsed: Duration,
    statistics: ProductionStatistics,
    logged_output: bool,
    /// The group's playback rate: the service sleep is wall time.
    rate: wlr_control::protocol::PlaybackRate,
}

impl VideoProducer {
    pub(super) fn media_generation(&self) -> Option<u64> {
        self.playback.media_generation()
    }
    /// The video plays against an audio master (its own or a group's sound).
    pub(super) fn has_audio_master(&self) -> bool {
        self.playback.has_audio_master()
    }
    pub(crate) fn prepare(
        gpu: &Gpu,
        format: wgpu::TextureFormat,
        start: VideoStart<'_>,
    ) -> Result<Self, Cleanup> {
        let mut renderer = FrameRenderer::new(gpu, format).map_err(Cleanup::confirmed)?;
        let VideoStart {
            input,
            output,
            sound,
            placement,
            management,
            stop,
        } = start;
        renderer.set_placement(placement);
        let output = crate::video::renderable_output(output, gpu);
        let playback = match sound {
            Some((options, group)) => {
                LiveVideoPlayback::new_grouped(input, options, group, output, stop)
            }
            None => LiveVideoPlayback::new_with_output(
                input,
                None,
                output,
                &wlr_video::PrepareCancel::stopped_by(stop.shared_flag()),
            ),
        }
        .map_err(|error| Cleanup::of_preparation(&error))?;
        let mut producer = Self::new(renderer, playback);
        if let Some(control) = management {
            producer.sync_sound(control);
        }
        Ok(producer)
    }

    pub(super) fn new(renderer: FrameRenderer, playback: LiveVideoPlayback) -> Self {
        Self {
            renderer,
            playback: Box::new(playback),
            staged: None,
            #[cfg(test)]
            shown: None,
            desktop_paused: false,
            desktop_muted: false,
            gain: None,
            reported_missing_audio: false,
            elapsed: Duration::ZERO,
            statistics: ProductionStatistics::default(),
            logged_output: false,
            rate: wlr_control::protocol::PlaybackRate::NORMAL,
        }
    }

    /// Plays the group's media time at `rate` (the clock is scaled by the
    /// source; budgets and the service sleep follow here).
    pub(crate) fn set_playback_rate(&mut self, rate: wlr_control::protocol::PlaybackRate) {
        self.rate = rate;
        self.playback.set_playback_rate(rate);
    }

    pub(crate) fn set_desktop_paused(&mut self, paused: bool) {
        if self.desktop_paused == paused {
            return;
        }
        self.playback.set_desktop_paused(paused);
        // The uploaded frame stays valid on the frozen media timeline. Before the first
        // upload the staged one is all there is to show.
        if self.renderer.publication().is_some() {
            self.staged = None;
        }
        self.desktop_paused = paused;
    }

    /// Applies the manager's desktop mute and the wallpaper's live volume
    /// and mute (decision `audio/sound-belongs-to-wallpaper`). A volume the
    /// playback refuses keeps the previous one, reported once.
    pub(super) fn sync_sound(&mut self, control: &crate::manager::WorkerControl) {
        self.set_desktop_muted(control.playback_muted());
        let gain = control.wallpaper_gain();
        if self.gain != Some(gain) {
            if let Err(error) = self.playback.set_volume(gain) {
                eprintln!("video: live volume change failed: {error:#}");
            }
            self.gain = Some(gain);
        }
    }

    pub(super) fn set_desktop_muted(&mut self, muted: bool) {
        if self.desktop_muted != muted {
            self.playback.set_desktop_muted(muted);
            self.desktop_muted = muted;
        }
    }

    /// See [`LiveVideoPlayback::set_preparation_waker`].
    pub(super) fn set_preparation_waker(&self, waker: &std::task::Waker) {
        self.playback.set_preparation_waker(waker);
    }

    pub(super) fn report_missing_audio(&mut self, control: &crate::manager::WorkerControl) {
        if !self.reported_missing_audio && self.playback.missing_audio_track() {
            self.reported_missing_audio = control.video_without_audio().is_ok();
        }
    }

    /// A video changes only when a new frame is due: never continuous.
    pub(crate) fn continuous(&self) -> bool {
        false
    }

    /// Ready once a frame exists to show (uploaded or staged).
    pub(crate) fn ready(&self) -> bool {
        self.renderer.publication().is_some() || self.staged.is_some()
    }

    /// Polls the decoder at the group's media time once per source service.
    /// Returns whether a new frame was staged (the source changed).
    pub(crate) fn update(&mut self, elapsed: Duration) -> Result<bool, RenderError> {
        self.elapsed = elapsed;
        #[cfg(target_os = "linux")]
        self.renderer.poll_dmabuf();
        if self.desktop_paused {
            self.playback
                .poll_audio_preparation()
                .map_err(|error| RenderError::Input(format!("{error:#}")))?;
            return Ok(false);
        }
        let generation = self.playback.media_generation();
        let frame = self
            .playback
            .poll_output(elapsed, self.renderer.publication())
            .map_err(|error| RenderError::Input(format!("{error:#}")))?;
        if generation != self.playback.media_generation() {
            self.staged = None;
        }
        Ok(match frame {
            Some(frame) => {
                self.staged = Some(frame);
                true
            }
            None => false,
        })
    }

    /// Service cadence: the next frame's PTS (or the audio master's bound),
    /// exactly as an independent Video session paces its updates.
    pub(crate) fn update_interval(&self) -> Duration {
        let audio = self.playback.has_audio_master();
        crate::presentation::video_service_interval(
            self.elapsed,
            (!audio)
                .then(|| self.playback.future_pts())
                .flatten()
                .map(|pts| self.playback.loop_origin().saturating_add(pts)),
            audio,
            self.rate,
        )
    }

    /// Uploads the staged frame, if any, once for the whole group; returns
    /// the publication every output composes. Without a new frame the current
    /// upload is published again. If the first import fails, the CPU pass
    /// will provide the first publication on a later service tick.
    pub(crate) fn produce(&mut self, gpu: &Gpu) -> Result<Option<Publication>, RenderError> {
        if let Some(frame) = self.staged.take() {
            if !self.logged_output {
                eprintln!("video-color actual_output={}", frame.output_label());
                self.logged_output = true;
            }
            #[cfg(test)]
            let pts = frame.pts();
            if !self.playback.upload_frame(frame, &mut self.renderer, gpu)? {
                return Ok(self.renderer.publication());
            }
            #[cfg(test)]
            {
                self.shown = Some(pts);
            }
            self.statistics.productions = self.statistics.productions.saturating_add(1);
            wlr_platform::bench::count(wlr_platform::bench::Counter::Productions);
        }
        self.renderer
            .publication()
            .map(Some)
            .ok_or_else(|| RenderError::Input("no video frame decoded yet".into()))
    }

    /// The uploaded frame [`Self::compose`] takes, if there is one.
    pub(crate) fn publication(&self) -> Option<Publication> {
        self.renderer.publication()
    }

    /// Composes the uploaded frame into `output` at its own extent.
    pub(crate) fn compose(
        &mut self,
        gpu: &Gpu,
        output: &wgpu::Texture,
        publication: Publication,
    ) -> Result<(), RenderError> {
        self.renderer.compose(gpu, output, publication)?;
        self.statistics.compositions = self.statistics.compositions.saturating_add(1);
        self.statistics.outputs = self.statistics.outputs.saturating_add(1);
        Ok(())
    }

    pub(crate) fn statistics(&self) -> ProductionStatistics {
        self.statistics
    }

    /// PTS of the frame every output composes now.
    #[cfg(test)]
    pub(super) fn shown_pts(&self) -> Option<Duration> {
        self.shown
    }

    /// PTS of the frame staged for the next upload.
    #[cfg(test)]
    pub(super) fn staged_pts(&self) -> Option<Duration> {
        self.staged.as_ref().map(PresentedVideoFrame::pts)
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn reject_staged_import_for_test(&mut self) {
        let LiveVideoPlayback::Silent(playback) = self.playback.as_mut() else {
            panic!("test clip must be silent");
        };
        let Some(PresentedVideoFrame::Rgba(frame)) = self.staged.take() else {
            panic!("test clip must have a staged RGBA frame");
        };
        self.staged = Some(playback.reject_import_for_test(frame));
    }

    pub(crate) fn uploads(&self) -> u64 {
        self.statistics.productions
    }

    pub(crate) fn shutdown(&mut self) -> Result<(), RenderError> {
        self.staged = None;
        self.playback
            .stop()
            .map_err(|error| RenderError::Initialization(format!("video shutdown: {error:#}")))
    }
}
