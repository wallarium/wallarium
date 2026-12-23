use anyhow::{Context, Result, bail};
use std::{
    fs::File,
    ops::Bound,
    sync::OnceLock,
    time::{Duration, Instant},
};
use wlr_content::{AlphaMode, ColorSpace, CpuFrameView, PixelFormat};
use wlr_render::shared_scene::Publication;
use wlr_video::{
    DecodePoll, HwdecSetting, VideoDecodePolicy, VideoDecoder, VideoFallbackReason, VideoFrame,
    VideoOutput,
};

/// Whether live Video may import dmabufs on this process's GPU; unset until a
/// live Video producer prepared (capture and inspection never set it).
static HW_DECODE: OnceLock<bool> = OnceLock::new();
/// The installation's `wlr-video-hwdec`, pinned for the life of the process:
/// its spawn path (a process-fd path on Linux) is valid only while held.
static HWDEC_HELPER: OnceLock<crate::trusted_worker::Executable> = OnceLock::new();

/// Admits `helper` (`--video-hwdec`, from the installation; decision
/// `video/vaapi-helper-install-binary`) as a trusted executable and names it
/// to the decoder. A refused helper is journaled and the process goes on:
/// eligible streams then decode on the CPU with `reason=no-helper`.
pub(crate) fn use_hwdec_helper(helper: &std::path::Path) {
    let pinned = crate::trusted_worker::Executable::open(helper).and_then(|executable| {
        let executable = HWDEC_HELPER.get_or_init(|| executable);
        wlr_video::use_hwdec_helper(executable.path().to_owned())?;
        Ok(())
    });
    if let Err(error) = pinned {
        eprintln!(
            "video hardware decode helper {} refused: {error:#}",
            helper.display()
        );
    }
}

/// Lets live Video on `gpu` take the zero-copy path. Whether a decode helper
/// was named is the decoder's to check: without one an eligible stream
/// journals `video-decode path=cpu reason=no-helper`.
pub(crate) fn enable_hw_decode(gpu: &wlr_render::Gpu) {
    HW_DECODE.get_or_init(|| {
        let dmabuf_import = gpu.dmabuf_import();
        if dmabuf_import
            && let Ok(decoder_node) = wlr_video::vaapi_render_node()
        {
            let info = gpu.adapter.get_info();
            let render_node = wlr_host_env::drm::render_node_for_gpu(&wlr_host_env::drm::GpuIdentity {
                pci_address: gpu.pci_address(),
                vendor: info.vendor,
                device: info.device,
            });
            if !render_node.as_ref().is_ok_and(|(node, _)| node == &decoder_node) {
                eprintln!(
                    "video hardware decode disabled: VA-API node {} does not match the renderer ({render_node:?})",
                    decoder_node.display(),
                );
                return false;
            }
        }
        dmabuf_import
    });
}

/// The decoder output this renderer converts: a 4:2:0 request keeps 10-bit
/// P010 only when the GPU samples 16-bit planes, otherwise 10-bit stays RGBA.
pub fn renderable_output(requested: VideoOutput, gpu: &wlr_render::Gpu) -> VideoOutput {
    match requested {
        VideoOutput::Yuv420 { p010 } => VideoOutput::Yuv420 {
            p010: p010 && gpu.yuv420_p010(),
        },
        VideoOutput::RgbaSrgb => VideoOutput::RgbaSrgb,
    }
}

/// Whether live Video of `output` may decode on the GPU in this process: a
/// hardware decoder keeps its driver threads awake while paused, so such a
/// display does not park (decision `manager/output-change-parked-processes`).
pub(crate) fn may_decode_in_hardware(output: VideoOutput) -> bool {
    !matches!(
        live_decode_policy(output),
        VideoDecodePolicy::Software
            | VideoDecodePolicy::ZeroCopy {
                setting: HwdecSetting::Off,
                ..
            }
    )
}

fn live_decode_policy(output: VideoOutput) -> VideoDecodePolicy {
    if output == VideoOutput::RgbaSrgb {
        return VideoDecodePolicy::Software;
    }
    let Some(dmabuf_import) = HW_DECODE.get().copied() else {
        return VideoDecodePolicy::Software;
    };
    let setting = HwdecSetting::from_env().unwrap_or_else(|error| {
        eprintln!("video hardware decode disabled: {error}");
        HwdecSetting::Off
    });
    VideoDecodePolicy::ZeroCopy {
        setting,
        dmabuf_import,
    }
}

/// Silent and audio-master routes publish packed RGBA, CPU NV12/P010 or DMA-BUF
/// NV12 according to the decoder's output.
pub enum LiveVideoPlayback {
    Silent(Box<VideoPlayback>),
    Grouped(Box<GroupedVideoPlayback>),
    Audio {
        session: Box<wlr_video::VideoAudioSession>,
        fallback: bool,
    },
}
impl LiveVideoPlayback {
    /// Media time now runs at `rate`: the silent decoders size their wall-time
    /// budgets for it; a route with sound stretches it (pitch kept) and its
    /// picture follows the audible media position.
    pub(crate) fn set_playback_rate(&mut self, rate: wlr_control::protocol::PlaybackRate) {
        match self {
            Self::Silent(playback) => playback.set_playback_rate(rate),
            Self::Grouped(playback) => {
                playback.rate = rate;
                playback.silent.set_playback_rate(rate);
                if let Some(active) = &mut playback.active {
                    active.set_playback_rate(rate);
                }
            }
            Self::Audio { session, .. } => session.set_playback_rate(rate.hundredths()),
        }
    }
    pub(crate) fn set_desktop_paused(&mut self, paused: bool) {
        match self {
            Self::Audio { session, .. } => {
                if paused {
                    session.pause();
                } else {
                    session.start();
                }
            }
            Self::Grouped(playback) => {
                if let Some(active) = &mut playback.active {
                    active.set_desktop_paused(paused);
                }
            }
            Self::Silent(_) => {}
        }
    }
    /// The wallpaper's volume changed live (gain in 0..=1); a silent route
    /// has nothing to scale.
    pub(crate) fn set_volume(&mut self, gain: f32) -> Result<()> {
        match self {
            Self::Audio { session, .. } => session.set_volume(gain)?,
            Self::Grouped(playback) => {
                playback.options.volume = gain;
                if let Some(active) = &mut playback.active {
                    active.set_volume(gain)?;
                }
            }
            Self::Silent(_) => {}
        }
        Ok(())
    }
    /// Desktop mute or the wallpaper's mute: the playback stays open and silent.
    pub(crate) fn set_desktop_muted(&mut self, muted: bool) {
        match self {
            Self::Audio { session, .. } => session.set_muted(muted),
            Self::Grouped(playback) => {
                playback.options.muted = muted;
                if let Some(active) = &mut playback.active {
                    active.set_desktop_muted(muted);
                }
            }
            Self::Silent(_) => {}
        }
    }
    #[cfg(test)]
    pub fn new(input: File, options: Option<wlr_audio::PlaybackOptions>) -> Result<Self> {
        Self::new_with_output(input, options, wlr_video::VideoOutput::RgbaSrgb)
    }
    /// `output` is a preference: streams outside the 4:2:0 profile stay RGBA on every route.
    pub fn new_with_output(
        input: File,
        options: Option<wlr_audio::PlaybackOptions>,
        output: wlr_video::VideoOutput,
    ) -> Result<Self> {
        let policy = live_decode_policy(output);
        let Some(options) = options else {
            return Ok(Self::Silent(Box::new(VideoPlayback::new_with_output(
                input, output, policy,
            )?)));
        };
        // Both descriptors retain the same verified inode. Keep one because open
        // consumes its File even when the actual media has no audio stream.
        let silent_input = input
            .try_clone()
            .context("retaining verified video for NoAudio")?;
        match wlr_video::VideoAudioSession::open_with_output_and_policy(
            input, options, output, policy,
        )? {
            wlr_video::VideoAudioOpen::NoAudio => {
                eprintln!("video has no audio stream; using silent playback");
                Ok(Self::Silent(Box::new(VideoPlayback::new_with_output(
                    silent_input,
                    output,
                    policy,
                )?)))
            }
            wlr_video::VideoAudioOpen::Session(session) => Ok(Self::Audio {
                session,
                fallback: false,
            }),
        }
    }
    pub fn new_grouped(
        input: File,
        options: wlr_audio::PlaybackOptions,
        group: crate::audio::GroupClient,
        output: wlr_video::VideoOutput,
    ) -> Result<Self> {
        let policy = live_decode_policy(output);
        let prepared_input = input
            .try_clone()
            .context("retaining verified video inode for audio preparation")?;
        let cancel = wlr_video::PrepareCancel::new();
        // One shared cancellation/deadline owner prevents another probe after retirement.
        let worker_cancel = cancel.clone();
        let prepare = crate::preparation::Preparation::spawn("video-audio-prepare", move || {
            Ok(
                wlr_video::VideoAudioSession::prepare_cancellable_with_output_and_policy(
                    prepared_input,
                    &worker_cancel,
                    output,
                    policy,
                )?,
            )
        })?;
        let silent = match VideoPlayback::new_with_output(input, output, policy) {
            Ok(silent) => silent,
            // The sound of a refused video has no owner: end its preparation.
            Err(primary) => {
                cancel.cancel();
                return Err(crate::cleanup::failed(primary, retire_refused(prepare)));
            }
        };
        Ok(Self::Grouped(Box::new(GroupedVideoPlayback {
            silent,
            prepare: Some(prepare),
            prepared: None,
            missing_audio_track: false,
            cancel,
            active: None,
            group,
            options,
            epoch: None,
            retiring_silent: false,
            selected_phase: None,
            handoff: VideoHandoff::default(),
            silent_retired: false,
            silent_import_failed: false,
            prepare_cleanup: None,
            rate: wlr_control::protocol::PlaybackRate::NORMAL,
        })))
    }
    /// RGBA-only consumers (tests); a 4:2:0 publication is an explicit error.
    #[cfg(test)]
    pub fn poll(&mut self, elapsed: Duration) -> Result<Option<VideoFrame>> {
        self.poll_output(elapsed, None)?
            .map(PresentedVideoFrame::into_rgba)
            .transpose()
    }
    pub(crate) fn poll_output(
        &mut self,
        elapsed: Duration,
        publication: Option<Publication>,
    ) -> Result<Option<PresentedVideoFrame>> {
        match self {
            Self::Silent(playback) => playback.poll_output(elapsed),
            Self::Grouped(playback) => playback.poll(elapsed, publication),
            Self::Audio { session, fallback } => match session.tick_output() {
                Ok(frame) => {
                    if *fallback && !session.video_only() {
                        *fallback = false;
                    }
                    Ok(frame.map(PresentedVideoFrame::from))
                }
                // A timed-out retirement may be retryable for explicit owner cleanup,
                // but its INITIAL failure must never silently become automatic fallback.
                Err(error @ wlr_video::VideoAudioError::Cleanup(_)) => Err(error.into()),
                Err(error) if !*fallback => {
                    eprintln!(
                        "video audio Unavailable: {error}; retiring audio before video fallback"
                    );
                    session
                        .enter_video_fallback()
                        .with_context(|| format!("retiring failed video audio ({error})"))?;
                    *fallback = true;
                    eprintln!(
                        "continuing video from last valid audio clock after successful audio retirement"
                    );
                    Ok(None)
                }
                Err(error) => Err(error.into()),
            },
        }
    }

    pub(crate) fn upload_frame(
        &mut self,
        frame: PresentedVideoFrame,
        renderer: &mut wlr_render::FrameRenderer,
        gpu: &wlr_render::Gpu,
    ) -> Result<bool, wlr_render::RenderError> {
        let dmabuf = matches!(&frame, PresentedVideoFrame::Dmabuf(_));
        let (pts, source_pts) = (frame.pts(), frame.source_pts());
        let publication = renderer.publication();
        match frame.upload(renderer, gpu) {
            Ok(()) => Ok(true),
            Err(error) if dmabuf => {
                eprintln!("video DMA-BUF import failed: {error}");
                self.fall_back_to_cpu(pts, source_pts, publication)
                    .map_err(|error| wlr_render::RenderError::Input(format!("{error:#}")))?;
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    fn fall_back_to_cpu(
        &mut self,
        pts: Duration,
        source_pts: i64,
        publication: Option<Publication>,
    ) -> Result<()> {
        // The renderer belongs to the visual timeline across audio handoff.
        let start = if publication.is_some() {
            Bound::Excluded(source_pts)
        } else {
            Bound::Included(source_pts)
        };
        match self {
            Self::Silent(playback) => playback.fall_back_to_cpu(pts, start),
            Self::Grouped(playback) if playback.handoff.committed => playback
                .active
                .as_mut()
                .context("committed video audio route is absent")?
                .fall_back_to_cpu(pts, source_pts, publication),
            Self::Grouped(playback) => {
                playback.silent.fall_back_to_cpu(pts, start)?;
                playback.silent_import_failed = true;
                Ok(())
            }
            Self::Audio { session, .. } => {
                session.fall_back_to_cpu(VideoFallbackReason::ImportFailure, pts, start)?;
                Ok(())
            }
        }
    }
    pub fn playback_snapshot(&self) -> Option<wlr_audio::PlaybackSnapshot> {
        match self {
            Self::Silent(_) => None,
            Self::Audio { session, .. } => Some(session.playback_snapshot()),
            Self::Grouped(playback) => playback
                .active
                .as_ref()
                .and_then(|active| active.playback_snapshot()),
        }
    }
    pub fn media_generation(&self) -> Option<u64> {
        match self {
            Self::Silent(_) => None,
            Self::Audio { session, .. } => Some(session.playback_snapshot().generation),
            Self::Grouped(playback) => {
                if playback.handoff.committed {
                    playback.active.as_ref().and_then(|active| {
                        active
                            .playback_snapshot()
                            .map(|snapshot| snapshot.generation)
                    })
                } else {
                    None
                }
            }
        }
    }
    pub fn has_audio_master(&self) -> bool {
        matches!(self, Self::Audio { .. } | Self::Grouped(_))
    }
    pub(crate) fn missing_audio_track(&self) -> bool {
        matches!(self, Self::Grouped(playback) if playback.missing_audio_track)
    }
    /// `waker` is woken when the group's audio preparation ends, so a paused
    /// source takes its result without polling.
    pub(crate) fn set_preparation_waker(&self, waker: &std::task::Waker) {
        if let Self::Grouped(playback) = self
            && let Some(prepare) = &playback.prepare
        {
            prepare.set_waker(waker);
        }
    }
    pub(crate) fn poll_audio_preparation(&mut self) -> Result<()> {
        if let Self::Grouped(playback) = self {
            playback.poll_preparation()?;
        }
        Ok(())
    }
    pub fn stop(&mut self) -> Result<()> {
        match self {
            Self::Silent(playback) => playback.stop(),
            Self::Grouped(playback) => playback.stop(),
            Self::Audio { session, .. } => Ok(session.stop()?),
        }
    }
    pub fn loop_origin(&self) -> Duration {
        match self {
            Self::Silent(playback) => playback.loop_origin(),
            Self::Grouped(playback) => {
                if playback.handoff.committed {
                    playback
                        .active
                        .as_ref()
                        .map_or(Duration::ZERO, |active| active.loop_origin())
                } else {
                    playback.silent.loop_origin()
                }
            }
            Self::Audio { .. } => Duration::ZERO,
        }
    }
    pub fn future_pts(&self) -> Option<Duration> {
        match self {
            Self::Silent(playback) => playback.future_pts(),
            Self::Grouped(playback) => {
                if playback.handoff.committed {
                    playback
                        .active
                        .as_ref()
                        .and_then(|active| active.future_pts())
                } else {
                    playback.silent.future_pts()
                }
            }
            Self::Audio { .. } => None,
        }
    }
}

#[derive(Clone, Copy)]
struct SourcePhase {
    source_ns: i128,
    at: Duration,
    valid_until: Duration,
}
impl SourcePhase {
    fn from_frame(frame: &PresentedVideoFrame, origin: Duration, elapsed: Duration) -> Self {
        let due = origin.saturating_add(frame.pts());
        let advance = elapsed.saturating_sub(due);
        Self {
            source_ns: i128::from(frame.source_pts()) + advance.as_nanos() as i128,
            at: elapsed,
            valid_until: due.saturating_add(frame.duration()),
        }
    }
    fn is_current(self, elapsed: Duration) -> bool {
        elapsed >= self.at && elapsed < self.valid_until
    }
    fn at(self, elapsed: Duration) -> Result<i64> {
        anyhow::ensure!(
            self.is_current(elapsed),
            "selected video frame phase expired"
        );
        let delta = elapsed
            .checked_sub(self.at)
            .context("video source phase moved backwards")?;
        i64::try_from(self.source_ns + delta.as_nanos() as i128)
            .context("video source phase overflow")
    }
}

/// One live visual timeline survives ownership contention; decoder preparation never
/// opens Pulse, and the former silent decoder retires before the audio-master route.
#[derive(Default)]
struct VideoHandoff {
    settled: bool,
    committed: bool,
}
impl VideoHandoff {
    fn needs_hint(&self) -> bool {
        !self.settled
    }
    fn observe(&mut self, healthy: bool, has_frame: bool) {
        self.settled |= healthy;
        self.committed |= healthy && has_frame;
    }
}
/// Joins the cancelled sound preparation of a refused video and stops what it
/// prepared. Its own refusal adds nothing: only a decoder it could not retire
/// is a failure.
fn retire_refused(
    prepare: crate::preparation::Preparation<Result<Option<wlr_video::PreparedVideoAudio>>>,
) -> Result<()> {
    match prepare
        .join()
        .map_err(|_| anyhow::anyhow!("video audio preparation panicked"))?
    {
        Ok(Some(mut prepared)) => Ok(prepared.stop()?),
        Err(error) if crate::cleanup::left_running(&error) => Err(error),
        Ok(None) | Err(_) => Ok(()),
    }
}

pub struct GroupedVideoPlayback {
    silent: VideoPlayback,
    prepare: Option<crate::preparation::Preparation<Result<Option<wlr_video::PreparedVideoAudio>>>>,
    prepared: Option<wlr_video::PreparedVideoAudio>,
    missing_audio_track: bool,
    cancel: wlr_video::PrepareCancel,
    active: Option<Box<LiveVideoPlayback>>,
    group: crate::audio::GroupClient,
    options: wlr_audio::PlaybackOptions,
    epoch: Option<Duration>,
    retiring_silent: bool,
    selected_phase: Option<SourcePhase>,
    handoff: VideoHandoff,
    silent_retired: bool,
    /// The audio route may have prepared its first hardware frame concurrently.
    silent_import_failed: bool,
    prepare_cleanup: Option<std::sync::Arc<str>>,
    /// Playback rate the sound session starts at once the group permits it.
    rate: wlr_control::protocol::PlaybackRate,
}
impl GroupedVideoPlayback {
    fn poll_preparation(&mut self) -> Result<()> {
        if let Some(fault) = &self.prepare_cleanup {
            return Err(wlr_video::VideoAudioError::Cleanup(std::sync::Arc::clone(fault)).into());
        }
        if let Some(worker) = self.prepare.take_if(|worker| worker.ended()) {
            let result = worker
                .join()
                .map_err(|_| anyhow::anyhow!("video audio preparation panicked"))?;
            match result {
                Ok(prepared) => {
                    self.missing_audio_track = prepared.is_none();
                    self.prepared = prepared;
                }
                Err(error) => {
                    if let Some(wlr_video::VideoAudioError::Cleanup(fault)) =
                        error.downcast_ref::<wlr_video::VideoAudioError>()
                    {
                        self.prepare_cleanup = Some(std::sync::Arc::clone(fault));
                    }
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    fn poll(
        &mut self,
        elapsed: Duration,
        publication: Option<Publication>,
    ) -> Result<Option<PresentedVideoFrame>> {
        self.poll_preparation()?;
        let epoch = *self.epoch.get_or_insert(elapsed);
        let silent_frame = if !self.handoff.committed {
            self.silent.poll_output(elapsed)?
        } else {
            None
        };
        if let Some(frame) = &silent_frame {
            self.selected_phase = Some(SourcePhase::from_frame(
                frame,
                self.silent.returned_frame_origin(),
                elapsed,
            ));
        }
        if self.active.is_none()
            && self.prepared.is_some()
            && self
                .selected_phase
                .is_some_and(|phase| phase.is_current(elapsed))
            && let Some(token) = self.group.poll(Instant::now())?
        {
            let session = self
                .prepared
                .as_mut()
                .expect("prepared video audio")
                .activate(self.options.clone(), Some(token.to_owned()))?;
            let mut session = session;
            session.set_playback_rate(self.rate.hundredths());
            self.active = Some(Box::new(LiveVideoPlayback::Audio {
                session: Box::new(session),
                fallback: false,
            }));
            self.prepared = None;
        }
        if let Some(active) = &mut self.active {
            if self.handoff.needs_hint()
                && !self
                    .selected_phase
                    .is_some_and(|phase| phase.is_current(elapsed))
            {
                // Unknown EOF/wrap: keep the live silent decoder scheduling until
                // an actual selected-due source frame defines the new phase.
                return Ok(silent_frame);
            }
            if self.handoff.needs_hint()
                && let Some(phase) = self.selected_phase
                && let LiveVideoPlayback::Audio { session, .. } = active.as_mut()
            {
                // The backend coalesces these same-instant media/source pairs until
                // first PCM commit. Source wrap is never inferred from an A/V modulo.
                session.seek_to_source_at(elapsed.saturating_sub(epoch), phase.at(elapsed)?)?;
            }
            let frame = match active.poll_output(elapsed, publication)? {
                Some(PresentedVideoFrame::Dmabuf(frame)) if self.silent_import_failed => {
                    let (pts, source_pts) = (frame.pts, frame.source_pts);
                    drop(frame);
                    active.fall_back_to_cpu(pts, source_pts, publication)?;
                    None
                }
                frame => frame,
            };
            let healthy = match active.as_ref() {
                LiveVideoPlayback::Audio { session, fallback } => {
                    !fallback
                        && !session.recovery_snapshot().recovering
                        && session.playback_snapshot().state == wlr_audio::PlaybackState::Playing
                }
                _ => false,
            };
            // Native health may settle before a decoded frame becomes due.
            // Once settled, another phase hint would perform an explicit seek
            // on an already healthy backend and restart its native generation.
            self.handoff.observe(healthy, frame.is_some());
            if self.handoff.committed {
                self.retiring_silent = true;
                if !self.silent_retired {
                    self.silent_retired = self.silent.decoder.poll_stop()?;
                }
                // Silent decoder retirement runs alongside the new frames;
                // it is not a native-audio barrier and must not freeze the image.
                return Ok(frame);
            }
        }
        Ok(silent_frame)
    }
    fn stop(&mut self) -> Result<()> {
        self.cancel.cancel();
        let active = self.active.as_mut().map_or(Ok(()), |active| active.stop());
        let silent = self.silent.stop();
        let worker = self.prepare.take().map_or(Ok(()), |worker| {
            match worker
                .join()
                .map_err(|_| anyhow::anyhow!("video audio preparation panicked"))?
            {
                Ok(prepared) => {
                    self.prepared = prepared;
                    Ok(())
                }
                Err(error)
                    if matches!(
                        error.downcast_ref::<wlr_video::VideoAudioError>(),
                        Some(wlr_video::VideoAudioError::Decode(
                            wlr_video::VideoError::Cancelled
                        ))
                    ) =>
                {
                    Ok(())
                }
                Err(error) => Err(error),
            }
        });
        let prepared = self
            .prepared
            .as_mut()
            .map_or(Ok(()), |prepared| Ok(prepared.stop()?));
        if prepared.is_ok() {
            self.prepared = None;
        }
        let result = crate::web::finish(
            crate::web::finish(active, silent),
            crate::web::finish(worker, prepared),
        );
        if let Err(error) = &result
            && let Some(wlr_video::VideoAudioError::Cleanup(fault)) =
                error.downcast_ref::<wlr_video::VideoAudioError>()
        {
            self.prepare_cleanup
                .get_or_insert_with(|| std::sync::Arc::clone(fault));
        }
        let result = if let Some(fault) = &self.prepare_cleanup {
            crate::web::finish(
                Err(wlr_video::VideoAudioError::Cleanup(std::sync::Arc::clone(fault)).into()),
                result,
            )
        } else {
            result
        };
        self.group.finish(result.is_err());
        result
    }
}

#[derive(Debug, Default)]
struct Schedule {
    origin: Duration,
    end: Option<Duration>,
    eof: bool,
    stopped: bool,
}
impl Schedule {
    fn relative(&self, elapsed: Duration) -> Duration {
        elapsed.saturating_sub(self.origin)
    }
    fn is_due(&self, pts: Duration, elapsed: Duration) -> bool {
        pts <= self.relative(elapsed)
    }
    fn observe(&mut self, pts: Duration, duration: Duration) -> Result<()> {
        // The first CPU frame may repeat a selected frame whose upload failed.
        self.end = Some(
            pts.checked_add(duration)
                .context("video frame end overflow")?,
        );
        Ok(())
    }
    fn restart_due(&mut self, elapsed: Duration) -> bool {
        if self.stopped || !self.eof {
            return false;
        }
        let Some(end) = self.end else { return false };
        if self.relative(elapsed) < end {
            return false;
        }
        self.origin = self.origin.saturating_add(end);
        self.end = None;
        self.eof = false;
        true
    }
}

/// One owned publication; plane storage never masquerades as packed RGB.
pub enum PresentedVideoFrame {
    Rgba(VideoFrame),
    Yuv420(wlr_video::VideoYuv420Frame),
    Dmabuf(wlr_video::VideoDmabufFrame),
}
impl From<wlr_video::MediaFrame> for PresentedVideoFrame {
    fn from(frame: wlr_video::MediaFrame) -> Self {
        match frame {
            wlr_video::MediaFrame::Rgba(frame) => Self::Rgba(frame),
            wlr_video::MediaFrame::Yuv420(frame) => Self::Yuv420(frame),
            wlr_video::MediaFrame::Dmabuf(frame) => Self::Dmabuf(frame),
        }
    }
}
impl PresentedVideoFrame {
    pub fn output_label(&self) -> &'static str {
        match self {
            Self::Rgba(_) => "rgba",
            Self::Yuv420(frame) => match frame.format {
                wlr_video::Yuv420Format::Nv12 => "yuv420-8",
                wlr_video::Yuv420Format::P010 => "yuv420-10",
            },
            Self::Dmabuf(frame) => match frame.format {
                wlr_video::Yuv420Format::Nv12 => "dmabuf-nv12",
                wlr_video::Yuv420Format::P010 => "dmabuf-p010",
            },
        }
    }

    fn from_event(event: DecodePoll) -> Result<Self> {
        match event {
            DecodePoll::Frame(frame) => Ok(Self::Rgba(frame)),
            DecodePoll::Yuv420Frame(frame) => Ok(Self::Yuv420(frame)),
            DecodePoll::DmabufFrame(frame) => Ok(Self::Dmabuf(frame)),
            _ => bail!("expected complete Video publication"),
        }
    }
    pub fn into_event(self) -> DecodePoll {
        match self {
            Self::Rgba(frame) => DecodePoll::Frame(frame),
            Self::Yuv420(frame) => DecodePoll::Yuv420Frame(frame),
            Self::Dmabuf(frame) => DecodePoll::DmabufFrame(frame),
        }
    }
    #[cfg(test)]
    fn into_rgba(self) -> Result<VideoFrame> {
        match self {
            Self::Rgba(frame) => Ok(frame),
            Self::Yuv420(_) | Self::Dmabuf(_) => bail!("RGBA-only consumer received YUV 4:2:0"),
        }
    }
    pub fn pts(&self) -> Duration {
        match self {
            Self::Rgba(f) => f.pts,
            Self::Yuv420(f) => f.pts,
            Self::Dmabuf(f) => f.pts,
        }
    }
    pub fn duration(&self) -> Duration {
        match self {
            Self::Rgba(f) => f.duration,
            Self::Yuv420(f) => f.duration,
            Self::Dmabuf(f) => f.duration,
        }
    }
    pub fn source_pts(&self) -> i64 {
        match self {
            Self::Rgba(f) => f.source_pts,
            Self::Yuv420(f) => f.source_pts,
            Self::Dmabuf(f) => f.source_pts,
        }
    }
    pub fn extent(&self) -> [u32; 2] {
        match self {
            Self::Rgba(f) => [f.width, f.height],
            Self::Yuv420(f) => [f.width, f.height],
            Self::Dmabuf(f) => [f.width, f.height],
        }
    }
    pub fn upload(
        self,
        renderer: &mut wlr_render::FrameRenderer,
        gpu: &wlr_render::Gpu,
    ) -> std::result::Result<(), wlr_render::RenderError> {
        match self {
            Self::Rgba(f) => renderer.upload(gpu, view(&f)),
            Self::Yuv420(f) => {
                let view = yuv420_view(&f)
                    .map_err(|error| wlr_render::RenderError::Input(error.to_string()))?;
                renderer.upload_yuv420(gpu, view)
            }
            #[cfg(target_os = "linux")]
            Self::Dmabuf(frame) => upload_dmabuf(renderer, gpu, frame),
            #[cfg(not(target_os = "linux"))]
            Self::Dmabuf(_) => Err(wlr_render::RenderError::Input(
                "DMA-BUF is only available on Linux".into(),
            )),
        }
    }
}

#[cfg(target_os = "linux")]
#[allow(
    unsafe_code,
    reason = "passes a completed VA-API surface and its lease to Vulkan"
)]
fn upload_dmabuf(
    renderer: &mut wlr_render::FrameRenderer,
    gpu: &wlr_render::Gpu,
    frame: wlr_video::VideoDmabufFrame,
) -> Result<(), wlr_render::RenderError> {
    use std::sync::Arc;
    use wlr_render::{DmabufPlane, DmabufYuv420, RenderError};

    // The local reference borrows fds during import; the renderer takes a
    // reference to the same lease so the VA surface outlives the GPU pass.
    let frame = Arc::new(frame);
    let plane = |index: usize| {
        let fd = frame
            .plane_fd(index)
            .ok_or_else(|| RenderError::Input(format!("DMA-BUF plane {index} has no fd")))?;
        let layout = frame.planes[index];
        Ok::<_, RenderError>(DmabufPlane {
            fd,
            offset: layout.offset,
            pitch: layout.pitch,
        })
    };
    let view = DmabufYuv420 {
        extent: [frame.width, frame.height],
        format: yuv420_format(frame.format),
        modifier: frame.modifier,
        planes: [plane(0)?, plane(1)?],
        color: yuv420_color(frame.color),
    };
    // SAFETY: These are the unmodified layouts exported by the VA-API helper
    // after av_hwframe_map synchronizes decode. The same frame owns the Release
    // guard until Vulkan has completed read-only sampling on the rendering GPU.
    unsafe { renderer.upload_yuv420_dmabuf(gpu, view, Box::new(Arc::clone(&frame))) }
}
/// Where eligible video is converted to packed RGB. `Gpu` (default) asks the decoder
/// for 4:2:0 planes (NV12, or P010 when the GPU samples 16-bit planes) and converts
/// in a shader; the decoder itself keeps CPU RGBA for any stream outside the 8/10-bit
/// SDR 4:2:0 profile, and the actual output is logged.
/// `Cpu` always converts on the CPU (FFmpeg colorspace/swscale).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VideoColor {
    #[default]
    Gpu,
    Cpu,
}
impl VideoColor {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "gpu" => Ok(Self::Gpu),
            "cpu" => Ok(Self::Cpu),
            _ => bail!("video color must be gpu or cpu"),
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Gpu => "gpu",
            Self::Cpu => "cpu",
        }
    }
    /// The commands whose Video playback has a 4:2:0-capable route.
    pub fn applies_to(command: &str) -> bool {
        matches!(
            command,
            "capture" | "preview" | "background" | "mirror-preview" | "mirror-background"
        )
    }
}

/// Whether this run requests 4:2:0 output, with or without the audio-master clock.
pub fn gpu_color_mode(color: VideoColor, command: &str, is_video: bool) -> bool {
    color == VideoColor::Gpu && is_video && VideoColor::applies_to(command)
}

pub struct VideoPlayback {
    decoder: VideoDecoder,
    future: Option<PresentedVideoFrame>,
    schedule: Schedule,
    started: bool,
    returned_origin: Duration,
    /// Playback rate in hundredths; converts media lateness to wall time for
    /// the bench counters.
    rate_hundredths: u16,
}
impl VideoPlayback {
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn reject_import_for_test(&mut self, frame: VideoFrame) -> PresentedVideoFrame {
        PresentedVideoFrame::Dmabuf(self.decoder.reject_import_for_test(frame))
    }

    pub fn new(input: File) -> Result<Self> {
        Self::new_with_output(input, VideoOutput::RgbaSrgb, VideoDecodePolicy::Software)
    }
    pub fn new_with_output(
        input: File,
        output: VideoOutput,
        policy: VideoDecodePolicy,
    ) -> Result<Self> {
        Ok(Self {
            decoder: VideoDecoder::open_with_output(input, policy, output)?,
            future: None,
            schedule: Schedule::default(),
            started: false,
            returned_origin: Duration::ZERO,
            rate_hundredths: 100,
        })
    }

    fn fall_back_to_cpu(&mut self, pts: Duration, start: Bound<i64>) -> Result<()> {
        self.future = None;
        let start = if self.returned_origin == self.schedule.origin {
            start
        } else {
            Bound::Unbounded
        };
        self.decoder
            .fall_back_to_cpu(VideoFallbackReason::ImportFailure, start, Some(pts))?;
        self.schedule.eof = false;
        Ok(())
    }
    pub fn info(&self) -> &wlr_video::VideoInfo {
        self.decoder.info()
    }
    /// Media time runs at `rate` of the presenter's wall time.
    pub(crate) fn set_playback_rate(&mut self, rate: wlr_control::protocol::PlaybackRate) {
        self.rate_hundredths = rate.hundredths();
        self.decoder.set_playback_rate(rate.hundredths());
    }
    #[cfg(test)]
    pub fn poll(&mut self, elapsed: Duration) -> Result<Option<VideoFrame>> {
        self.poll_output(elapsed)?
            .map(PresentedVideoFrame::into_rgba)
            .transpose()
    }
    pub fn poll_output(&mut self, elapsed: Duration) -> Result<Option<PresentedVideoFrame>> {
        if self.schedule.stopped {
            return Ok(None);
        }
        if !self.started {
            self.schedule.origin = elapsed;
            self.started = true;
        }
        let mut latest = None;
        let mut latest_origin = self.schedule.origin;
        // Bound decode work per presentation tick, retaining at most one future frame.
        for _ in 0..64 {
            if self.schedule.restart_due(elapsed) {
                self.decoder.restart()?;
            }
            if let Some(frame) = self.future.take() {
                if !self.schedule.is_due(frame.pts(), elapsed) {
                    self.future = Some(frame);
                    break;
                }
                latest_origin = self.schedule.origin;
                if latest.replace(frame).is_some() {
                    wlr_platform::bench::count(wlr_platform::bench::Counter::VideoFramesSuperseded);
                }
            }
            if self.schedule.eof {
                break;
            }
            match self.decoder.poll_frame()? {
                DecodePoll::Pending => break,
                event @ (DecodePoll::Frame(_)
                | DecodePoll::Yuv420Frame(_)
                | DecodePoll::DmabufFrame(_)) => {
                    let frame = PresentedVideoFrame::from_event(event)?;
                    wlr_platform::bench::count(wlr_platform::bench::Counter::VideoFramesDecoded);
                    self.schedule.observe(frame.pts(), frame.duration())?;
                    if !self.schedule.is_due(frame.pts(), elapsed) {
                        self.future = Some(frame);
                        break;
                    }
                    latest_origin = self.schedule.origin;
                    if latest.replace(frame).is_some() {
                        wlr_platform::bench::count(
                            wlr_platform::bench::Counter::VideoFramesSuperseded,
                        );
                    }
                }
                DecodePoll::Eof => {
                    if self.schedule.end.is_none() {
                        bail!("video ended without a frame")
                    }
                    self.schedule.eof = true;
                }
            }
        }
        if let Some(frame) = &latest {
            self.returned_origin = latest_origin;
            self.count_selection(frame.pts(), elapsed.saturating_sub(latest_origin));
        }
        Ok(latest)
    }
    /// Bench counters of one selected frame: its wall-time lateness against
    /// the media position `relative` (no-op without the `bench` feature).
    fn count_selection(&self, pts: Duration, relative: Duration) {
        use wlr_platform::bench::{Counter, add, count, video_lag_bucket};
        let media_lag = relative.saturating_sub(pts);
        let wall_lag = media_lag.as_nanos() * 100 / u128::from(self.rate_hundredths.max(1));
        let wall_lag = u64::try_from(wall_lag).unwrap_or(u64::MAX);
        count(Counter::VideoFramesSelected);
        add(Counter::VideoLagNanos, wall_lag);
        count(video_lag_bucket(wall_lag));
    }
    pub(crate) fn returned_frame_origin(&self) -> Duration {
        self.returned_origin
    }
    pub(crate) fn loop_origin(&self) -> Duration {
        self.schedule.origin
    }
    pub(crate) fn future_pts(&self) -> Option<Duration> {
        self.future.as_ref().map(PresentedVideoFrame::pts)
    }
    pub fn stop(&mut self) -> Result<()> {
        self.schedule.stopped = true;
        self.future = None;
        self.decoder.stop()?;
        Ok(())
    }
    /// Capture uses a bounded sequential decode of the first loop; times past EOF hold last.
    pub fn capture_output(&mut self, time: Duration) -> Result<PresentedVideoFrame> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut selected = None;
        loop {
            match self.decoder.poll_frame()? {
                DecodePoll::Pending => std::thread::sleep(Duration::from_millis(2)),
                event @ (DecodePoll::Frame(_) | DecodePoll::Yuv420Frame(_)) => {
                    let frame = PresentedVideoFrame::from_event(event)?;
                    if frame.pts() > time {
                        return selected.context("no video frame at requested time");
                    }
                    selected = Some(frame);
                }
                DecodePoll::Eof => return selected.context("video ended without a frame"),
                DecodePoll::DmabufFrame(_) => bail!("capture received a hardware video frame"),
            }
            if Instant::now() >= deadline {
                bail!("video capture exceeded five-second decode budget")
            }
        }
    }
}
impl Drop for VideoPlayback {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

pub fn view(frame: &VideoFrame) -> CpuFrameView<'_> {
    CpuFrameView {
        pixels: &frame.rgba,
        width: frame.width,
        height: frame.height,
        stride: frame.stride,
        timestamp: frame.pts,
        format: PixelFormat::Rgba8,
        alpha: match frame.alpha {
            wlr_video::VideoAlphaMode::Opaque => AlphaMode::Opaque,
            wlr_video::VideoAlphaMode::Straight => AlphaMode::Straight,
        },
        color: ColorSpace::Srgb,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// The sound preparation of a refused video ends with it. The same broken
    /// file refuses the sound too; that is no failed cleanup.
    #[test]
    fn a_refused_video_ends_its_sound_preparation() {
        use wlr_video::{VideoAudioError, VideoError};
        let refused = |error: fn() -> VideoError| {
            let ended = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let work = std::sync::Arc::clone(&ended);
            let prepare = crate::preparation::Preparation::spawn("prepare-test", move || {
                std::thread::sleep(Duration::from_millis(20));
                work.store(true, std::sync::atomic::Ordering::Release);
                Err(VideoAudioError::Decode(error()).into())
            })
            .unwrap();
            let result = retire_refused(prepare);
            assert!(ended.load(std::sync::atomic::Ordering::Acquire), "joined");
            result
        };
        refused(|| VideoError::Unreadable("moov atom not found".into())).unwrap();
        refused(|| VideoError::Cancelled).unwrap();
        refused(|| VideoError::Cleanup("still running".into())).unwrap_err();
    }
    #[test]
    fn healthy_handoff_without_due_frame_stops_hints_before_visual_commit() {
        let mut handoff = VideoHandoff::default();
        assert!(handoff.needs_hint(), "mandatory initial source hint");
        handoff.observe(false, false);
        assert!(handoff.needs_hint(), "pending wrap hints remain enabled");
        handoff.observe(true, false);
        assert!(
            !handoff.needs_hint(),
            "healthy no-frame must not seek again"
        );
        assert!(!handoff.committed, "silent visual remains until AV frame");
        handoff.observe(false, false);
        assert!(
            !handoff.needs_hint(),
            "transient state never reopens handoff"
        );
        handoff.observe(true, true);
        assert!(handoff.committed);
    }
    #[test]
    fn selected_source_phase_preserves_signed_source_and_never_extrapolates_unknown_eof() {
        let frame = VideoFrame {
            rgba: Vec::new().into(),
            alpha: wlr_video::VideoAlphaMode::Opaque,
            width: 1,
            height: 1,
            stride: 4,
            pts: Duration::from_millis(100),
            source_pts: -500_000_000,
            duration: Duration::from_millis(40),
        };
        let origin = Duration::from_secs(5);
        let selected_at = origin + Duration::from_millis(110);
        let phase = SourcePhase::from_frame(&PresentedVideoFrame::Rgba(frame), origin, selected_at);
        assert_eq!(phase.at(selected_at).unwrap(), -490_000_000);
        assert_eq!(
            phase.at(selected_at + Duration::from_millis(20)).unwrap(),
            -470_000_000
        );
        assert!(!phase.is_current(origin + Duration::from_millis(140)));
        assert!(phase.at(origin + Duration::from_millis(140)).is_err());
        assert!(phase.at(selected_at - Duration::from_nanos(1)).is_err());
        // At a video-only2s wrap, source1s at live5s stays1s; no modulo
        // with a hypothetical3s audio/video cycle can turn it into source2s.
        let wrapped = PresentedVideoFrame::Rgba(VideoFrame {
            rgba: Vec::new().into(),
            alpha: wlr_video::VideoAlphaMode::Opaque,
            width: 1,
            height: 1,
            stride: 4,
            pts: Duration::from_secs(1),
            source_pts: 1_000_000_000,
            duration: Duration::from_millis(40),
        });
        let phase =
            SourcePhase::from_frame(&wrapped, Duration::from_secs(4), Duration::from_secs(5));
        assert_eq!(phase.at(Duration::from_secs(5)).unwrap(), 1_000_000_000);
    }
    #[test]
    fn actual_playback_updates_between_sparse_callbacks_keep_vfr_loop_epochs() {
        let dir = tempfile::tempdir().expect("fixture directory");
        let generator = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/video/generate.py");
        assert!(
            std::process::Command::new("python3")
                .arg(generator)
                .arg(dir.path())
                .status()
                .unwrap()
                .success()
        );
        // An explicit audio request on truly silent media must retain the verified
        // file and route back to the established silent scheduler without a device.
        let mut no_audio = LiveVideoPlayback::new(
            wlr_content::open_project_file(dir.path(), "clip.mkv").unwrap(),
            Some(wlr_audio::PlaybackOptions {
                sink: Some("must-not-open-a-sink-for-no-audio".to_owned()),
                volume: 0.2,
                muted: false,
            }),
        )
        .unwrap();
        assert!(!no_audio.has_audio_master());
        no_audio.stop().unwrap();
        let mut playback =
            VideoPlayback::new(wlr_content::open_project_file(dir.path(), "clip.mkv").unwrap())
                .unwrap();
        let mut staged = None;
        let mut callbacks = Vec::new();
        for millis in (0..=3000).step_by(100) {
            let elapsed = Duration::from_millis(millis);
            let deadline = Instant::now() + Duration::from_secs(2);
            // Hold a controlled source time until the asynchronous decoder exposes
            // the next future frame/EOF. This tests real poll selection, not nominal FPS.
            loop {
                if let Some(frame) = playback.poll(elapsed).unwrap() {
                    staged = Some((playback.returned_frame_origin(), frame));
                }
                if playback.future.is_some() || playback.schedule.eof {
                    break;
                }
                assert!(Instant::now() < deadline, "bounded update at {millis}ms");
                std::thread::sleep(Duration::from_millis(1));
            }
            let (origin, frame) = staged.as_ref().expect("at least one due frame");
            assert!(
                *origin + frame.pts <= elapsed,
                "no future upload at {millis}ms"
            );
            let within = millis % 1000;
            let expected = if within < 100 {
                0
            } else if within < 400 {
                100
            } else if within < 900 {
                400
            } else {
                900
            };
            assert_eq!(
                frame.pts,
                Duration::from_millis(expected),
                "VFR source time {millis}ms"
            );
            if millis % 1000 == 0 {
                // A compositor callback only once a second still receives that loop's
                // first frame; the source was serviced on intervening dispatches.
                callbacks.push((*origin, frame.pts));
                assert_eq!(*origin, elapsed);
                assert_eq!(frame.pts, Duration::ZERO);
            }
        }
        assert_eq!(callbacks.len(), 4);
        playback.stop().unwrap();
        assert!(
            playback.poll(Duration::from_secs(100)).unwrap().is_none(),
            "stop remains terminal under source updates"
        );
    }

    #[test]
    fn eof_holds_last_frame_until_end_then_resets_three_loops_and_stop_is_terminal() {
        let mut clock = Schedule::default();
        for loop_index in 0..3 {
            clock
                .observe(Duration::from_millis(700), Duration::from_millis(300))
                .unwrap();
            clock.eof = true;
            assert!(
                !clock.restart_due(Duration::from_millis(loop_index * 1000 + 999)),
                "last frame cut early"
            );
            assert!(clock.restart_due(Duration::from_millis(loop_index * 1000 + 1000)));
            assert_eq!(
                clock.relative(Duration::from_millis(loop_index * 1000 + 1100)),
                Duration::from_millis(100)
            );
        }
        clock
            .observe(Duration::ZERO, Duration::from_secs(1))
            .unwrap();
        clock.eof = true;
        clock.stopped = true;
        assert!(
            !clock.restart_due(Duration::from_secs(100)),
            "stop must not restart"
        );
    }
    #[test]
    fn unequal_frame_boundaries_choose_latest_due_and_only_one_future() {
        let clock = Schedule::default();
        let pts = [0, 100, 400, 900].map(Duration::from_millis);
        for (millis, expected) in [
            (0, 0),
            (99, 0),
            (100, 1),
            (399, 1),
            (400, 2),
            (899, 2),
            (900, 3),
        ] {
            let due = pts
                .iter()
                .rposition(|pts| clock.is_due(*pts, Duration::from_millis(millis)));
            assert_eq!(due, Some(expected), "time {millis}");
        }
        let mut clock = Schedule::default();
        for (pts, duration) in [(0, 100), (100, 300), (400, 500), (900, 200)] {
            clock
                .observe(Duration::from_millis(pts), Duration::from_millis(duration))
                .unwrap();
        }
        clock.eof = true;
        assert!(!clock.restart_due(Duration::from_millis(1099)));
        assert!(clock.restart_due(Duration::from_millis(1100)));
    }
    #[test]
    fn late_tick_retains_media_timeline_instead_of_accumulating_loop_delay() {
        let mut clock = Schedule::default();
        clock
            .observe(Duration::from_millis(800), Duration::from_millis(200))
            .unwrap();
        clock.eof = true;
        assert!(clock.restart_due(Duration::from_millis(1250)));
        assert_eq!(
            clock.relative(Duration::from_millis(1250)),
            Duration::from_millis(250)
        );
    }
}

#[cfg(test)]
mod measurements {
    use super::*;
    use std::io::Write;

    #[test]
    #[ignore = "bounded real-video scheduling measurement; requires WLR_MEASURE_VIDEO_ROOT"]
    fn actual_decoder_and_callback_gated_host_timeline() {
        let root = std::env::var_os("WLR_MEASURE_VIDEO_ROOT")
            .expect("explicit real video project required");
        let root = std::path::Path::new(&root);
        let project = wlr_content::load_project(root).unwrap();
        let output = std::env::var_os("WLR_MEASURE_VIDEO_LOG")
            .expect("private measurement CSV path required");
        let mut log = std::fs::File::create(output).unwrap();
        writeln!(log,"mode,wall_ms,elapsed_ms,origin_ms,selected_origin_ms,selected_pts_ms,lag_ms,future_pts_ms,eof").unwrap();
        let mut decoder =
            VideoDecoder::open(wlr_content::open_project_file(root, project.file()).unwrap())
                .unwrap();
        let begin = Instant::now();
        let mut frames = 0;
        let mut pending = 0;
        let mut last_pts = Duration::ZERO;
        loop {
            match decoder.poll_frame().unwrap() {
                DecodePoll::Yuv420Frame(_) | DecodePoll::DmabufFrame(_) => {
                    panic!("RGBA-only test received YUV 4:2:0")
                }
                DecodePoll::Pending => {
                    pending += 1;
                    std::thread::sleep(Duration::from_micros(250));
                }
                DecodePoll::Frame(frame) => {
                    frames += 1;
                    last_pts = frame.pts;
                }
                DecodePoll::Eof => break,
            }
            assert!(
                begin.elapsed() < Duration::from_secs(10),
                "bounded decoder measurement"
            );
        }
        decoder.stop().unwrap();
        println!(
            "tight decoder: frames={frames}, last_pts_ms={}, wall_ms={}, pending={pending}",
            last_pts.as_millis(),
            begin.elapsed().as_millis()
        );
        for (mode, interval, total) in [
            (
                "frequent",
                Duration::from_millis(5),
                Duration::from_millis(8500),
            ),
            (
                "callback_1hz",
                Duration::from_secs(1),
                Duration::from_secs(14),
            ),
        ] {
            let mut playback =
                VideoPlayback::new(wlr_content::open_project_file(root, project.file()).unwrap())
                    .unwrap();
            let begin = Instant::now();
            let mut selected = None;
            let mut returned = 0;
            let mut restarts = 0;
            let mut old_origin = Duration::ZERO;
            while begin.elapsed() < total {
                let elapsed = begin.elapsed();
                if let Some(frame) = playback.poll(elapsed).unwrap() {
                    selected = Some((playback.returned_frame_origin(), frame.pts));
                    returned += 1;
                }
                if playback.schedule.origin != old_origin {
                    if old_origin != Duration::ZERO
                        && playback.schedule.origin > Duration::from_secs(1)
                    {
                        restarts += 1;
                    }
                    old_origin = playback.schedule.origin;
                }
                let (selected_origin, pts) = selected.unwrap_or_default();
                let lag = elapsed.saturating_sub(selected_origin).saturating_sub(pts);
                writeln!(
                    log,
                    "{mode},{},{},{},{},{},{},{},{}",
                    begin.elapsed().as_millis(),
                    elapsed.as_millis(),
                    playback.schedule.origin.as_millis(),
                    selected_origin.as_millis(),
                    pts.as_millis(),
                    lag.as_millis(),
                    playback
                        .future
                        .as_ref()
                        .map_or(-1, |f| f.pts().as_millis() as i128),
                    playback.schedule.eof
                )
                .unwrap();
                std::thread::sleep(interval);
            }
            playback.stop().unwrap();
            println!(
                "{mode}: returned={returned}, restarts={restarts}, origin_ms={}, wall_ms={}",
                playback.schedule.origin.as_millis(),
                begin.elapsed().as_millis()
            );
        }
    }
}

#[cfg(test)]
#[path = "video_audio_tests.rs"]
mod audio_tests;

/// The renderer's colour contract for a decoded stream: the one mapping from the
/// decoder's colour vocabulary to the renderer's.
fn yuv420_color(color: wlr_video::ResolvedYuvColor) -> wlr_content::Yuv420Color {
    use wlr_content::{Yuv420Color, YuvMatrix, YuvPrimaries, YuvRange, YuvTransfer};
    use wlr_video::{HdrYuvColor, ResolvedYuvColor, SdrYuvColor};
    let range = |range| match range {
        wlr_video::YuvRange::Limited => YuvRange::Limited,
        wlr_video::YuvRange::Full => YuvRange::Full,
    };
    match color {
        ResolvedYuvColor::Sdr(SdrYuvColor {
            matrix,
            transfer,
            primaries,
            range: code_range,
        }) => Yuv420Color::Sdr {
            matrix: match matrix {
                wlr_video::YuvMatrix::Bt709 => YuvMatrix::Bt709,
                wlr_video::YuvMatrix::Smpte170m | wlr_video::YuvMatrix::Bt470bg => YuvMatrix::Bt601,
                wlr_video::YuvMatrix::Bt2020Ncl => YuvMatrix::Bt2020Ncl,
            },
            range: range(code_range),
            transfer: match transfer {
                wlr_video::YuvTransfer::Bt709 => YuvTransfer::Bt709,
                wlr_video::YuvTransfer::Smpte170m => YuvTransfer::Smpte170m,
                wlr_video::YuvTransfer::Gamma28 => YuvTransfer::Gamma28,
                wlr_video::YuvTransfer::Srgb => YuvTransfer::Srgb,
                wlr_video::YuvTransfer::Bt2020_10 => YuvTransfer::Bt2020_10,
                wlr_video::YuvTransfer::Bt2020_12 => YuvTransfer::Bt2020_12,
            },
            primaries: match primaries {
                wlr_video::YuvPrimaries::Bt709 => YuvPrimaries::Bt709,
                wlr_video::YuvPrimaries::Smpte170m => YuvPrimaries::Smpte170m,
                wlr_video::YuvPrimaries::Bt470bg => YuvPrimaries::Bt470bg,
                wlr_video::YuvPrimaries::Bt2020 => YuvPrimaries::Bt2020,
            },
        },
        ResolvedYuvColor::Hdr(HdrYuvColor::Pq {
            range: code_range,
            source_peak,
        }) => Yuv420Color::Pq {
            range: range(code_range),
            source_peak,
        },
        ResolvedYuvColor::Hdr(HdrYuvColor::Hlg { range: code_range }) => Yuv420Color::Hlg {
            range: range(code_range),
        },
    }
}

/// The renderer's sample layout for a decoded 4:2:0 format.
fn yuv420_format(format: wlr_video::Yuv420Format) -> wlr_content::Yuv420Format {
    match format {
        wlr_video::Yuv420Format::Nv12 => wlr_content::Yuv420Format::Nv12,
        wlr_video::Yuv420Format::P010 => wlr_content::Yuv420Format::P010,
    }
}

/// Borrow both validated planes without copying or treating YUV as encoded RGB.
/// This is used only by callers explicitly selecting the GPU-color output mode.
pub fn yuv420_view(
    frame: &wlr_video::VideoYuv420Frame,
) -> Result<wlr_content::CpuYuv420FrameView<'_>> {
    frame.validate()?;
    let format = yuv420_format(frame.format);
    let row = frame.width as usize * format.sample_bytes();
    let (y, uv) = frame.bytes.split_at(row * frame.height as usize);
    Ok(wlr_content::CpuYuv420FrameView {
        y,
        uv,
        width: frame.width,
        height: frame.height,
        y_stride: row,
        uv_stride: row,
        timestamp: frame.pts,
        format,
        color: yuv420_color(frame.color),
    })
}

/// Uploads software-decoded video for capture and offscreen checks.
/// Returns false for Pending/EOF without uploading any invented frame.
pub fn upload_decoded_frame(
    renderer: &mut wlr_render::FrameRenderer,
    gpu: &wlr_render::Gpu,
    event: &wlr_video::DecodePoll,
) -> Result<bool> {
    match event {
        DecodePoll::Frame(frame) => renderer.upload(gpu, view(frame))?,
        DecodePoll::Yuv420Frame(frame) => renderer.upload_yuv420(gpu, yuv420_view(frame)?)?,
        DecodePoll::DmabufFrame(_) => bail!("capture received a hardware video frame"),
        DecodePoll::Pending | DecodePoll::Eof => return Ok(false),
    }
    Ok(true)
}

#[cfg(test)]
mod gpu_color_proof {
    use super::*;
    use std::{
        io::Write,
        path::{Path, PathBuf},
        process::{Command, Stdio},
    };

    const EXPECTED: [[[u8; 3]; 4]; 2] = [
        [
            [228, 108, 35],
            [28, 149, 213],
            [128, 128, 128],
            [185, 118, 60],
        ],
        [[202, 81, 8], [1, 123, 186], [101, 101, 101], [159, 91, 34]],
    ];
    #[test]
    fn gpu_color_is_default_for_silent_video_and_cpu_opts_out() {
        assert_eq!(VideoColor::default(), VideoColor::Gpu);
        assert_eq!(VideoColor::parse("gpu").unwrap(), VideoColor::Gpu);
        assert_eq!(VideoColor::parse("cpu").unwrap(), VideoColor::Cpu);
        assert!(VideoColor::parse("auto").is_err());
        // Mirror commands show Video through a Shared group (decision `video/shared-group-single-decoder`).
        for command in [
            "capture",
            "preview",
            "background",
            "mirror-preview",
            "mirror-background",
        ] {
            assert!(gpu_color_mode(VideoColor::Gpu, command, true));
            assert!(!gpu_color_mode(VideoColor::Cpu, command, true));
            assert!(!gpu_color_mode(VideoColor::Gpu, command, false));
        }
        assert!(!VideoColor::applies_to("inspect"));
        assert!(!gpu_color_mode(VideoColor::Gpu, "inspect", true));
    }
    #[test]
    fn gpu_color_publication_moves_planes_without_relabeling() {
        let bytes = vec![17; 6];
        let address = bytes.as_ptr();
        let event = DecodePoll::Yuv420Frame(wlr_video::VideoYuv420Frame {
            bytes: bytes.into(),
            format: wlr_video::Yuv420Format::Nv12,
            color: wlr_video::ResolvedYuvColor::BT709_LIMITED,
            width: 2,
            height: 2,
            pts: Duration::from_millis(20),
            source_pts: -10_000_000,
            duration: Duration::from_millis(20),
        });
        let frame = PresentedVideoFrame::from_event(event).unwrap();
        assert_eq!(frame.pts(), Duration::from_millis(20));
        assert_eq!(frame.source_pts(), -10_000_000);
        let event = frame.into_event();
        let DecodePoll::Yuv420Frame(frame) = event else {
            panic!("wrong publication format")
        };
        assert_eq!(frame.bytes.as_ptr(), address);
        assert!(PresentedVideoFrame::Yuv420(frame).into_rgba().is_err());
        assert!(PresentedVideoFrame::from_event(DecodePoll::Eof).is_err());
    }
    fn collect(decoder: &mut VideoDecoder) -> Result<Vec<DecodePoll>> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut frames = Vec::new();
        loop {
            match decoder.poll_frame()? {
                DecodePoll::Pending => std::thread::sleep(Duration::from_millis(1)),
                DecodePoll::Eof => return Ok(frames),
                frame => {
                    if frames.len() >= 2 {
                        bail!("more than two authored frames");
                    }
                    frames.push(frame);
                }
            }
            if Instant::now() >= deadline {
                bail!("GPU-color finite fixture decode deadline");
            }
        }
    }
    fn check_rgb(rgba: &[u8], index: usize) {
        assert_eq!(rgba.len(), 64 * 64 * 4);
        for y in 0..64 {
            for x in 0..64 {
                let pi = if y < 32 { x / 16 } else { 3 - x / 16 };
                let pixel = &rgba[(y * 64 + x) * 4..][..4];
                for c in 0..3 {
                    assert!(
                        pixel[c].abs_diff(EXPECTED[index][pi][c]) <= 3,
                        "frame {index} ({x},{y}): {pixel:?} != {:?}",
                        EXPECTED[index][pi]
                    );
                }
                assert_eq!(pixel[3], 255);
            }
        }
    }

    fn h264_fixture(dir: &Path) -> Result<PathBuf> {
        let ffmpeg = wlr_video::trusted_ffmpeg()?;
        let path = dir.join("gpu-color.mp4");
        let chroma = [[84, 184], [168, 72], [128, 128], [96, 160]];
        let mut raw = Vec::with_capacity(2 * (64 * 64 + 2 * 32 * 32));
        for luma in [126, 103] {
            raw.extend(std::iter::repeat_n(luma, 64 * 64));
            for component in [0, 1] {
                for row in 0..32 {
                    for x in 0..32 {
                        let patch = if row < 16 { x / 8 } else { 3 - x / 8 };
                        raw.push(chroma[patch][component]);
                    }
                }
            }
        }

        let mut encoder = Command::new(ffmpeg)
            .args([
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "rawvideo",
                "-pixel_format",
                "yuv420p",
                "-video_size",
                "64x64",
                "-framerate",
                "50",
                "-i",
                "pipe:0",
                "-frames:v",
                "2",
                "-an",
                // Tag the raw frames as well as the output for FFmpeg 9.
                "-vf",
                "setparams=range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
                "-c:v",
                "libx264",
                "-qp",
                "0",
                "-bf",
                "0",
                "-pix_fmt",
                "yuv420p",
                "-color_range",
                "tv",
                "-colorspace",
                "bt709",
                "-color_trc",
                "bt709",
                "-color_primaries",
                "bt709",
                "-threads",
                "1",
                "-y",
            ])
            .arg(&path)
            .stdin(Stdio::piped())
            .spawn()?;
        let written = encoder
            .stdin
            .take()
            .expect("piped FFmpeg stdin")
            .write_all(&raw);
        let status = encoder.wait()?;
        if !status.success() {
            bail!("FFmpeg H.264 fixture encoding failed: {status}");
        }
        written.context("write authored H.264 fixture frames")?;

        let decoded = Command::new(ffmpeg)
            .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-i"])
            .arg(&path)
            .args(["-f", "rawvideo", "-pix_fmt", "yuv420p", "pipe:1"])
            .output()?;
        if !decoded.status.success() {
            bail!(
                "FFmpeg H.264 fixture roundtrip: {}",
                String::from_utf8_lossy(&decoded.stderr)
            );
        }
        if decoded.stdout != raw {
            bail!("H.264 fixture roundtrip changed the authored YUV bytes");
        }
        Ok(path)
    }

    #[test]
    #[ignore = "requires FFmpeg with libx264 and Vulkan; App presenter PTS, EOF, restart, seek and default output"]
    fn gpu_color_actual_container_presenter_pts_eof_restart_seek_and_default() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = h264_fixture(dir.path())?;
        let gpu = wlr_render::Gpu::new(wlr_render::Gpu::instance(), None)?;
        let mut renderer = wlr_render::FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm)?;
        for output in [
            wlr_video::VideoOutput::Yuv420 { p010: false },
            wlr_video::VideoOutput::RgbaSrgb,
        ] {
            let mut decoder = VideoDecoder::open_with_output(
                File::open(&path)?,
                wlr_video::VideoDecodePolicy::Software,
                output,
            )?;
            let result = (|| -> Result<()> {
                for cycle in 0..3 {
                    if cycle == 1 {
                        decoder.restart()?;
                    }
                    if cycle == 2 {
                        decoder.seek_to_source(20_000_000)?;
                    }
                    let frames = collect(&mut decoder)?;
                    assert_eq!(frames.len(), if cycle == 2 { 1 } else { 2 });
                    for (index, event) in frames.iter().enumerate() {
                        let authored = if cycle == 2 { 1 } else { index };
                        let (pts, source, duration) = match event {
                            DecodePoll::Yuv420Frame(frame) => {
                                assert_eq!(output, wlr_video::VideoOutput::Yuv420 { p010: false });
                                frame.validate()?;
                                assert_eq!(frame.bytes.len(), 6144);
                                assert_eq!(
                                    &frame.bytes[..4096],
                                    &[if authored == 0 { 126 } else { 103 }; 4096]
                                );
                                let palette = [[84, 184], [168, 72], [128, 128], [96, 160]];
                                for row in 0..32 {
                                    for x in 0..32 {
                                        let pi = if row < 16 { x / 8 } else { 3 - x / 8 };
                                        assert_eq!(
                                            &frame.bytes[4096 + (row * 32 + x) * 2..][..2],
                                            &palette[pi]
                                        );
                                    }
                                }
                                (frame.pts, frame.source_pts, frame.duration)
                            }
                            DecodePoll::Frame(frame) => {
                                assert_eq!(output, wlr_video::VideoOutput::RgbaSrgb);
                                check_rgb(&frame.rgba, authored);
                                (frame.pts, frame.source_pts, frame.duration)
                            }
                            _ => bail!("non-frame in bounded collection"),
                        };
                        assert_eq!(pts, Duration::from_millis(index as u64 * 20));
                        assert_eq!(source, authored as i64 * 20_000_000);
                        assert_eq!(duration, Duration::from_millis(20));
                        assert!(upload_decoded_frame(&mut renderer, &gpu, event)?);
                        check_rgb(&renderer.capture(&gpu, [64, 64])?, authored);
                    }
                }
                assert!(!upload_decoded_frame(
                    &mut renderer,
                    &gpu,
                    &DecodePoll::Pending
                )?);
                assert!(!upload_decoded_frame(
                    &mut renderer,
                    &gpu,
                    &DecodePoll::Eof
                )?);
                Ok(())
            })();
            let stopped = decoder.stop();
            stopped?;
            result?;
        }
        let mut live = LiveVideoPlayback::new_with_output(
            File::open(&path)?,
            None,
            wlr_video::VideoOutput::Yuv420 { p010: false },
        )?;
        let result = (|| -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut count = 0;
            while count < 2 {
                if let Some(frame) =
                    live.poll_output(Duration::from_millis(count * 20), renderer.publication())?
                {
                    assert!(matches!(&frame, PresentedVideoFrame::Yuv420(_)));
                    assert!(live.upload_frame(frame, &mut renderer, &gpu)?);
                    check_rgb(&renderer.capture(&gpu, [64, 64])?, count as usize);
                    count += 1;
                }
                if Instant::now() >= deadline {
                    bail!("ordinary GPU-color scheduler deadline");
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        })();
        let stopped = live.stop();
        stopped?;
        result?;
        // The unmodified constructor is independently required to remain packed RGBA.
        let mut default = VideoDecoder::open(File::open(&path)?)?;
        let frames = collect(&mut default);
        let stopped = default.stop();
        stopped?;
        let frames = frames?;
        assert_eq!(frames.len(), 2);
        assert!(frames.iter().all(|f| matches!(f, DecodePoll::Frame(_))));
        Ok(())
    }
}
