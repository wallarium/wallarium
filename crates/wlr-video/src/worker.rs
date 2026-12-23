//! An owned decode worker decouples transport draining from presentation deadlines.

use std::{
    collections::VecDeque,
    fs::File,
    ops::Bound,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crate::{
    CpuReason, DecodePath, DecodePoll, Decoder, HwdecEnvironment, HwdecSetting, LoopPeriod,
    VideoError, VideoInfo, VideoOutput, buffer::FramePool, frame::DecodeOutput, hw,
    prepare::PrepareStage, probe, tools,
};

/// Read-ahead is bounded by both frame count and bytes, even for 4K source frames.
const QUEUED_BYTES: usize = 64 << 20;
const QUEUED_FRAMES: usize = 16;
/// Read-ahead of a standby pass until it takes over: enough to present the
/// first frames of the next loop while its queue refills (decision `video/stream-loop-with-spare-pass`).
const STANDBY_FRAMES: usize = 3;
/// How long before the expected end of a non-looping pass its standby starts.
/// Cold start to the first frame measured 57-343 ms (1080p) and 126-145 ms
/// (2160p) on a loaded desktop; the lead covers several times the worst.
const STANDBY_LEAD: Duration = Duration::from_secs(2);

/// [`STANDBY_LEAD`] in media time when media runs at `hundredths / 100` of
/// wall time: never below the wall-time lead.
fn standby_lead(hundredths: u16) -> Duration {
    let factor = u32::from(hundredths.max(100));
    STANDBY_LEAD * factor / 100
}

// Private matched-build selector. The baseline build changes only this constant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaitPolicy {
    Polling250us,
    Readiness2ms,
}
const MATCHED_READINESS: bool = true;
pub(crate) const WAIT_POLICY: WaitPolicy = if MATCHED_READINESS {
    WaitPolicy::Readiness2ms
} else {
    WaitPolicy::Polling250us
};
impl WaitPolicy {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Polling250us => "polling250us",
            Self::Readiness2ms => "readiness2ms",
        }
    }
}

type Event = Result<DecodePoll, VideoError>;

/// One queued publication of a worker.
#[derive(Debug)]
enum Item {
    Event(Event),
    /// A looping pass finished one loop; the frames after it start the next.
    Wrap,
}

#[derive(Debug, Default)]
struct State {
    frames: VecDeque<Item>,
    cancelled: bool,
    backend: Option<VideoBackendStatus>,
    /// Read-ahead cap of a standby pass, lifted when it takes over.
    limit: Option<usize>,
    /// The worker published its final event (EOF or error).
    ended: bool,
    /// The active helper reported that more output needs a surface release.
    #[cfg(target_os = "linux")]
    held_frame_wait: Option<crate::HeldFrameLimit>,
    /// Loop length measured by a clean pass from the first frame.
    period: Option<LoopPeriod>,
    /// A looping pass disagreed with its period and ended at a loop boundary.
    loop_broken: bool,
    /// Test hook: nothing is popped until the test clock reaches the frame.
    #[cfg(test)]
    release_at: Option<(Arc<std::sync::atomic::AtomicU64>, u64)>,
}

#[derive(Debug, Default)]
struct Queue {
    state: Mutex<State>,
    space: Condvar,
    #[cfg(test)]
    wait_observer: Option<std::sync::mpsc::SyncSender<()>>,
    #[cfg(all(test, target_os = "linux"))]
    worker_ids: Mutex<Option<WorkerIds>>,
}

#[cfg(all(test, target_os = "linux"))]
#[derive(Debug, Clone, Copy)]
struct WorkerIds {
    tid: rustix::thread::Pid,
    child_pid: u32,
}

impl Queue {
    fn cancelled(&self) -> bool {
        self.state
            .lock()
            .expect("video queue lock poisoned")
            .cancelled
    }
    fn cancel(&self) {
        let mut state = self.state.lock().expect("video queue lock poisoned");
        state.cancelled = true;
        state.frames.clear();
        #[cfg(target_os = "linux")]
        {
            state.held_frame_wait = None;
        }
        self.space.notify_all();
    }
    fn deliver(
        &self,
        frame: Event,
        capacity: usize,
        trace: &mut Option<crate::transport_trace::Counters>,
    ) -> bool {
        self.deliver_item(Item::Event(frame), capacity, trace)
    }
    fn deliver_item(
        &self,
        frame: Item,
        capacity: usize,
        trace: &mut Option<crate::transport_trace::Counters>,
    ) -> bool {
        let mut state = self.state.lock().expect("video queue lock poisoned");
        while state.frames.len() >= state.limit.map_or(capacity, |limit| limit.min(capacity))
            && !state.cancelled
        {
            let started = trace.as_ref().map(|_| Instant::now());
            #[cfg(test)]
            if let Some(observer) = &self.wait_observer {
                let _ = observer.try_send(());
            }
            state = self.space.wait(state).expect("video queue lock poisoned");
            if let (Some(started), Some(stats)) = (started, trace.as_mut()) {
                stats.waited(started.elapsed(), true);
            }
        }
        if state.cancelled {
            return false;
        }
        #[cfg(target_os = "linux")]
        {
            state.held_frame_wait = None;
        }
        if matches!(frame, Item::Event(Ok(DecodePoll::Eof) | Err(_))) {
            state.ended = true;
        }
        state.frames.push_back(frame);
        true
    }
    fn pop_item(&self) -> Option<Item> {
        let mut state = self.state.lock().expect("video queue lock poisoned");
        #[cfg(test)]
        if state
            .release_at
            .as_ref()
            .is_some_and(|(clock, at)| clock.load(std::sync::atomic::Ordering::Acquire) < *at)
        {
            return None;
        }
        let frame = state.frames.pop_front();
        if frame.is_some() {
            self.space.notify_one();
        }
        frame
    }
    #[cfg(test)]
    fn pop(&self) -> Option<Event> {
        self.pop_item().map(|item| match item {
            Item::Event(event) => event,
            Item::Wrap => panic!("unexpected loop wrap"),
        })
    }
    #[cfg(test)]
    fn withheld(&self) -> bool {
        let state = self.state.lock().expect("video queue lock poisoned");
        state
            .release_at
            .as_ref()
            .is_some_and(|(clock, at)| clock.load(std::sync::atomic::Ordering::Acquire) < *at)
    }
    /// Lift the standby queue cap at handover. A running helper keeps its startup limit.
    fn lift_limit(&self) {
        self.state.lock().expect("video queue lock poisoned").limit = None;
        self.space.notify_all();
    }
    fn note_fallback(&self, reason: VideoFallbackReason) {
        if let Some(status) = self
            .state
            .lock()
            .expect("video queue lock poisoned")
            .backend
            .as_mut()
        {
            status.fallback_reason = Some(reason);
        }
    }
}

/// Backend preference for a newly opened video owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoDecodePolicy {
    /// Preserve the existing CPU decoder and its timing policy.
    #[default]
    Software,
    /// Try bounded VAAPI startup for proven H264 8-bit 4:2:0 progressive input,
    /// then retire it before at most one software attempt. No midstream fallback.
    HardwarePreferred,
    /// Use the VA-API helper for zero-copy eligible 4:2:0 output and recover with CPU decoding.
    ZeroCopy {
        /// The host's hardware decode setting.
        setting: HwdecSetting,
        /// Whether the renderer can import the helper's dmabufs.
        dmabuf_import: bool,
    },
}

/// Command backend selected for an owned native attempt; device use needs external evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoBackend {
    /// Existing software FFmpeg path.
    Software,
    /// Explicit VAAPI initialization and hardware-frame download path.
    Vaapi,
    /// The VA-API helper delivers dmabuf-backed NV12/P010 frames.
    VaapiDmabuf,
}

/// Bounded reason why the worker selected or proposed a software attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoFallbackReason {
    /// Source metadata did not prove the narrow supported hardware profile.
    MetadataNotEligible,
    /// Native initialization/command creation failed before a decoder was available.
    StartFailure,
    /// No first frame was accepted within the one-second hardware subdeadline.
    FirstFrameTimeout,
    /// The original shared preparation budget expired; no fresh CPU budget is granted.
    StartupBudgetExpired,
    /// Native decoding, empty EOF or frame protocol failed before any published frame.
    DecodeFailure,
    /// The VA-API helper could not decode this codec or profile in hardware.
    CodecUnsupported,
    /// The system has no FFmpeg libraries of a major the VA-API helper was built for.
    FfmpegLibraries,
    /// The VA-API helper failed after publishing a frame.
    Midstream,
    /// The renderer could not import a published DMA-BUF frame.
    ImportFailure,
}

impl VideoFallbackReason {
    fn for_helper_error(self, error: &VideoError) -> Self {
        let VideoError::Backend("vaapi-helper", code) = error else {
            return self;
        };
        match hw::protocol::Exit::from_code(*code) {
            Some(hw::protocol::Exit::CodecUnsupported) => Self::CodecUnsupported,
            Some(hw::protocol::Exit::FfmpegLibraries) => Self::FfmpegLibraries,
            _ => self,
        }
    }

    fn token(self) -> &'static str {
        match self {
            Self::MetadataNotEligible => CpuReason::Profile.token(),
            Self::StartFailure => CpuReason::StartFailure.token(),
            Self::FirstFrameTimeout => "first-frame-timeout",
            Self::StartupBudgetExpired => "startup-budget-expired",
            Self::DecodeFailure => "decode-failure",
            Self::CodecUnsupported => CpuReason::CodecUnsupported.token(),
            Self::FfmpegLibraries => "ffmpeg-libraries",
            Self::Midstream => CpuReason::Midstream.token(),
            Self::ImportFailure => "import-failure",
        }
    }
}

/// Bounded attempt/commit evidence; not a claim that hardware actually decoded pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoBackendStatus {
    /// Command path currently selected, including a failed last attempt.
    pub backend: VideoBackend,
    /// One initially; two after a retired hardware attempt and CPU fallback.
    pub attempt: u8,
    /// At least one frame from this attempt was admitted to the presentation queue.
    pub first_frame_published: bool,
    /// Hardware failure retained across CPU success, or metadata-only bypass.
    pub fallback_reason: Option<VideoFallbackReason>,
}

#[derive(Debug, Clone, Copy)]
enum RendererFallback {
    Available,
    Pending {
        reason: VideoFallbackReason,
        start: FallbackStart,
    },
    Handled,
}

#[derive(Debug, Clone, Copy)]
enum FallbackStart {
    Beginning,
    Resume(DecodeResume),
    Seek(i64),
}

#[cfg(test)]
type TestProducer = fn(Option<i64>, bool, Option<usize>) -> Decoder;

/// Decode local SDR video with bounded read-ahead and explicit worker/process ownership.
#[derive(Debug)]
pub struct VideoDecoder {
    input: File,
    info: VideoInfo,
    policy: VideoDecodePolicy,
    decode_path: DecodePath,
    /// Shared by the current and standby workers. Set by a helper fallback and
    /// cleared when a VAAPI retry publishes its first frame.
    hardware_failed: Arc<AtomicBool>,
    /// Whether a failed helper may be retried on a cold pass, shared with the workers.
    vaapi_retry: Arc<Mutex<VaapiRetry>>,
    /// Source timestamp corresponding to presentation zero in this DMA-BUF pass.
    dmabuf_origin: Option<i128>,
    renderer_fallback: RendererFallback,
    output: DecodeOutput,
    queue: Arc<Queue>,
    /// Frame storage recycled across workers, so loop restarts and seeks reuse it.
    pool: Arc<FramePool>,
    worker: Option<JoinHandle<Result<(), VideoError>>>,
    eof: bool,
    decoded_end: Duration,
    cycle_duration: Option<Duration>,
    cleanup_fault: Option<std::sync::Arc<str>>,
    retiring_since: Option<Instant>,
    /// The current pass repeats the source and publishes a wrap at each boundary.
    looping: bool,
    /// The latest EOF is a wrap of the looping pass, whose next loop is queued.
    at_wrap: bool,
    /// Where the current pass starts in its loop: zero, or the seek target.
    pass_start: Duration,
    /// Loop period learned from a clean pass from the first frame.
    period: Option<LoopPeriod>,
    /// Loop length in time, for when a standby starts.
    loop_length: Option<Duration>,
    /// A looping pass disagreed with its period: standbys no longer loop.
    loop_disabled: bool,
    /// Explicitly stopped: no standby starts until a restart or seek.
    halted: bool,
    /// The next loop's pass, started ahead of the end of a pass that does not loop.
    standby: Option<Standby>,
    /// [`STANDBY_LEAD`] in media time at the current playback rate.
    standby_lead: Duration,
    #[cfg(test)]
    start_delay: Option<(Arc<std::sync::atomic::AtomicU64>, u64)>,
    #[cfg(test)]
    test_producer: Option<TestProducer>,
    /// Workers started after open.
    #[cfg(test)]
    spawned: usize,
}

impl VideoDecoder {
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn open_test_dmabuf(
        input: File,
        width: u32,
        height: u32,
        producer: TestProducer,
    ) -> Result<Self, VideoError> {
        let mut video = retirement_tests::without_worker();
        video.input = input;
        video.info.width = width;
        video.info.height = height;
        video.decode_path = DecodePath::Vaapi("test-render-node".into());
        video.output = DecodeOutput::NV12_BT709_LIMITED;
        video.test_producer = Some(producer);
        video.halted = false;
        let (queue, worker) = video.spawn_pass(None, None, None, None)?;
        video.queue = queue;
        video.worker = Some(worker);
        Ok(video)
    }

    /// Probe a securely opened regular file and start one owned decode worker.
    ///
    /// The caller opens within its asset boundary, for example openat2 BENEATH and
    /// NO_SYMLINKS. Each tool gets its own description of the retained file as stdin
    /// (`ffmpeg_input::independent`) and opens only the fixed stdin path
    /// (`ffmpeg_input::stdin_path`), so probe, video and audio never share an offset.
    /// Probing ends by the limits of [`crate::PrepareCancel`]. Read-ahead is at most 16 frames / 64 MiB,
    /// plus one worker-held frame and one partial frame. A full queue sleeps until
    /// consumption or cancellation, without expiring the native progress deadline.
    ///
    /// # Errors
    /// Returns probe, input capability, resource or worker-creation errors.
    pub fn open(input: File) -> Result<Self, VideoError> {
        Self::open_cancellable(input, &crate::PrepareCancel::new())
    }
    /// Open with the same overall cancellation/deadline as other prepared media.
    /// # Errors
    /// Explicit cancellation, preparation deadline or decode/probe setup failure.
    pub fn open_cancellable(
        input: File,
        control: &crate::PrepareCancel,
    ) -> Result<Self, VideoError> {
        Self::open_cancellable_with_policy(input, control, VideoDecodePolicy::Software)
    }

    /// Open with an explicit backend preference; existing constructors remain software-only.
    /// # Errors
    /// Probe, cancellation, limits and worker creation failures.
    pub fn open_with_policy(input: File, policy: VideoDecodePolicy) -> Result<Self, VideoError> {
        Self::open_cancellable_with_policy(input, &crate::PrepareCancel::new(), policy)
    }

    /// Share the preparation deadline across probing and initial startup with
    /// hardware preferred or zero-copy selected. An initial software retry uses
    /// only the remaining preparation budget. Cleanup failure prohibits retry.
    /// Hardware first-frame acceptance has a one-second deadline on every pass.
    /// Later passes run outside the preparation budget.
    /// Use a 4:2:0 output preference to enable the zero-copy policy.
    /// # Errors
    /// Probe, cancellation, limits and worker creation failures.
    pub fn open_cancellable_with_policy(
        input: File,
        control: &crate::PrepareCancel,
        policy: VideoDecodePolicy,
    ) -> Result<Self, VideoError> {
        Self::open_cancellable_with_output(input, control, policy, VideoOutput::RgbaSrgb)
    }

    /// Explicit GPU-conversion preference, independent of decode backend. Ineligible
    /// metadata selects RGBA before spawning; eligible software/fallback retains 4:2:0.
    /// The returned event always declares its actual format.
    /// Zero-copy decoding can resume as software NV12/P010 after a helper failure.
    /// # Errors
    /// Same probe, resource, cancellation and retirement contract as existing opens.
    pub fn open_with_output(
        input: File,
        policy: VideoDecodePolicy,
        output: VideoOutput,
    ) -> Result<Self, VideoError> {
        Self::open_cancellable_with_output(input, &crate::PrepareCancel::new(), policy, output)
    }

    /// Open with shared preparation cancellation and an explicit output preference.
    /// # Errors
    /// Same bounded startup contract as `open_cancellable_with_policy`.
    pub fn open_cancellable_with_output(
        input: File,
        control: &crate::PrepareCancel,
        policy: VideoDecodePolicy,
        requested: VideoOutput,
    ) -> Result<Self, VideoError> {
        control.check(PrepareStage::Probe)?;
        probe::local_file(&input)?;
        let (info, hardware_candidate, output, zero_copy_candidate) = match requested {
            VideoOutput::Yuv420 { p010 } => {
                let candidate = probe::probe_output_candidate(&input, control, p010)?;
                (
                    candidate.info,
                    candidate.hardware,
                    candidate.output,
                    candidate.zero_copy,
                )
            }
            VideoOutput::RgbaSrgb => {
                let (info, hardware_candidate) = match policy {
                    VideoDecodePolicy::Software | VideoDecodePolicy::ZeroCopy { .. } => {
                        (probe::probe(&input, control)?, false)
                    }
                    VideoDecodePolicy::HardwarePreferred => {
                        probe::probe_hardware_candidate(&input, control)?
                    }
                };
                (info, hardware_candidate, DecodeOutput::Rgba, false)
            }
        };
        let decode_path = match policy {
            VideoDecodePolicy::Software => DecodePath::Cpu(CpuReason::Setting),
            VideoDecodePolicy::HardwarePreferred if hardware_candidate => DecodePath::VaapiDownload,
            VideoDecodePolicy::HardwarePreferred => DecodePath::Cpu(CpuReason::Profile),
            VideoDecodePolicy::ZeroCopy { .. } if requested == VideoOutput::RgbaSrgb => {
                DecodePath::Cpu(CpuReason::Profile)
            }
            VideoDecodePolicy::ZeroCopy {
                setting,
                dmabuf_import,
            } => hw::path::select(
                &HwdecEnvironment {
                    setting,
                    render_node: tools::vaapi_render_node(),
                    dmabuf_import,
                },
                zero_copy_candidate,
            )
            .require_helper(tools::hwdec_helper().is_some()),
        };
        // Software opens (capture, inspection, tests) chose nothing: no journal line.
        if policy != VideoDecodePolicy::Software {
            eprintln!("video-decode {decode_path}");
        }
        let zero_copy = matches!(decode_path, DecodePath::Vaapi(_));
        let hardware = zero_copy || decode_path == DecodePath::VaapiDownload;
        let hardware_requested = zero_copy || policy == VideoDecodePolicy::HardwarePreferred;
        let hardware_failed = Arc::new(AtomicBool::new(false));
        let vaapi_retry = Arc::new(Mutex::new(VaapiRetry::Idle));
        let queue = Arc::new(Queue::default());
        let pool = Arc::new(FramePool::default());
        let worker = spawn(
            DecodeJob {
                input: input.try_clone()?,
                info: info.clone(),
                seek: None,
                looping: None,
                hardware,
                zero_copy,
                hardware_requested,
                hardware_failed: Arc::clone(&hardware_failed),
                vaapi_retry: Arc::clone(&vaapi_retry),
                retrying: false,
                startup: Some(control.clone()),
                fallback: None,
            },
            Arc::clone(&queue),
            output,
            Arc::clone(&pool),
        )?;
        Ok(Self {
            input,
            info,
            policy,
            decode_path,
            hardware_failed,
            vaapi_retry,
            dmabuf_origin: None,
            renderer_fallback: RendererFallback::Available,
            output,
            queue,
            pool,
            worker: Some(worker),
            eof: false,
            decoded_end: Duration::ZERO,
            cycle_duration: None,
            cleanup_fault: None,
            retiring_since: None,
            looping: false,
            at_wrap: false,
            pass_start: Duration::ZERO,
            period: None,
            loop_length: None,
            loop_disabled: false,
            halted: false,
            standby: None,
            standby_lead: STANDBY_LEAD,
            #[cfg(test)]
            start_delay: None,
            #[cfg(test)]
            test_producer: None,
            #[cfg(test)]
            spawned: 0,
        })
    }

    /// The presenter plays media at `hundredths / 100` of wall time. The
    /// standby lead is a cold-start budget in wall time, so above normal speed
    /// it covers proportionally more media time; below it, it stays as is.
    pub fn set_playback_rate(&mut self, hundredths: u16) {
        self.standby_lead = standby_lead(hundredths);
    }

    /// Validated metadata and explicit source color assumptions, without GPU handles.
    pub fn info(&self) -> &VideoInfo {
        &self.info
    }

    /// Initial decode path. Use [`Self::backend_status`] to observe runtime fallback.
    pub fn decode_path(&self) -> &DecodePath {
        &self.decode_path
    }

    /// Observe the last selected attempt without waiting for native decode.
    /// None means the worker has not selected its first command yet. Restart/seek
    /// creates a fresh attempt sequence; this is not native device-use proof.
    pub fn backend_status(&self) -> Option<VideoBackendStatus> {
        self.queue
            .state
            .lock()
            .expect("video queue lock poisoned")
            .backend
    }

    /// Exact final frame end after clean decoded EOF; container duration is ignored.
    pub fn cycle_duration(&self) -> Option<Duration> {
        self.cycle_duration
    }

    pub(super) fn waiting_for_surface_release(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            let state = self.queue.state.lock().expect("video queue lock poisoned");
            !self.eof
                && state.frames.is_empty()
                && state
                    .held_frame_wait
                    .as_ref()
                    .is_some_and(crate::HeldFrameLimit::reached)
        }
        #[cfg(not(target_os = "linux"))]
        false
    }

    /// Obtain one completed frame without waiting for decode, I/O or channel capacity.
    ///
    /// Near the end of a pass that does not loop, this also starts the standby
    /// pass of the next loop, so [`Self::restart`] never waits for a cold start.
    /// A requested renderer fallback returns `Pending` while the old workers retire.
    ///
    /// # Errors
    /// Returns worker/runtime failures, including a sticky retirement failure.
    pub fn poll_frame(&mut self) -> Result<DecodePoll, VideoError> {
        self.check_cleanup()?;
        if let RendererFallback::Pending { reason, start } = self.renderer_fallback {
            if !self.poll_stop()? {
                return Ok(DecodePoll::Pending);
            }
            self.renderer_fallback = RendererFallback::Handled;
            let (seek, resume) = match start {
                FallbackStart::Beginning => (None, None),
                FallbackStart::Resume(resume) => (None, Some(resume)),
                FallbackStart::Seek(target) => (Some(target), None),
            };
            self.start_replacement_pass(seek, Some(CpuFallback { reason, resume }))?;
        }
        if self.eof {
            return Ok(DecodePoll::Eof);
        }
        let polled = self.poll_current()?;
        self.prepare_standby()?;
        Ok(polled)
    }

    fn poll_current(&mut self) -> Result<DecodePoll, VideoError> {
        match self.queue.pop_item() {
            Some(item) => self.accept(item),
            None if self.worker.as_ref().is_some_and(JoinHandle::is_finished) => {
                // Recheck after observing completion: EOF may have been pushed just
                // after the first pop and before the completion flag became visible.
                if let Some(item) = self.queue.pop_item() {
                    return self.accept(item);
                }
                #[cfg(test)]
                if self.queue.withheld() {
                    return Ok(DecodePoll::Pending);
                }
                self.stop()?;
                Err(VideoError::Protocol("decode worker exited without EOF"))
            }
            None => Ok(DecodePoll::Pending),
        }
    }

    fn accept(&mut self, item: Item) -> Result<DecodePoll, VideoError> {
        match item {
            Item::Wrap => {
                // The looping pass keeps decoding: its next loop is already queued.
                self.cycle_duration = Some(self.decoded_end);
                self.eof = true;
                self.at_wrap = true;
                Ok(DecodePoll::Eof)
            }
            Item::Event(Ok(DecodePoll::Eof)) => {
                self.cycle_duration = Some(self.decoded_end);
                self.eof = true;
                self.learn_period();
                self.stop_current()?;
                Ok(DecodePoll::Eof)
            }
            Item::Event(Ok(frame)) => {
                self.track(&frame)?;
                Ok(frame)
            }
            Item::Event(Err(error)) => {
                self.stop()?;
                Err(error)
            }
        }
    }

    fn learn_period(&mut self) {
        let state = self.queue.state.lock().expect("video queue lock poisoned");
        if state.loop_broken {
            self.loop_disabled = true;
            self.period = None;
        } else if let Some(period) = state.period {
            self.period = Some(period);
            self.loop_length = Some(self.decoded_end);
        }
    }

    fn track(&mut self, poll: &DecodePoll) -> Result<(), VideoError> {
        let timing = match poll {
            DecodePoll::Frame(frame) => Some((frame.pts, frame.duration)),
            DecodePoll::Yuv420Frame(frame) => Some((frame.pts, frame.duration)),
            DecodePoll::DmabufFrame(frame) => {
                self.dmabuf_origin
                    .get_or_insert_with(|| presentation_origin(frame.source_pts, frame.pts));
                Some((frame.pts, frame.duration))
            }
            _ => None,
        };
        if let Some((pts, duration)) = timing {
            self.decoded_end = pts
                .checked_add(duration)
                .ok_or(VideoError::Limit("video end timestamp"))?;
        }
        Ok(())
    }

    /// The period a new pass from the first frame loops with, if any.
    fn loop_period(&self) -> Option<LoopPeriod> {
        self.period.filter(|_| !self.loop_disabled)
    }

    /// Start the next loop's pass ahead of the end of a pass that does not loop.
    ///
    /// It starts [`STANDBY_LEAD`] before the expected end (the measured loop, else
    /// the container duration, else at once), and at the latest when the current
    /// pass has decoded its EOF. It loops itself once the period is known, so
    /// after it takes over no later boundary starts a process.
    fn prepare_standby(&mut self) -> Result<(), VideoError> {
        if self.standby.is_some() || self.halted || self.cleanup_fault.is_some() {
            return Ok(());
        }
        if self.looping && !self.hardware_failed.load(Ordering::Acquire) {
            return Ok(());
        }
        let retry_due = self.looping
            && matches!(self.decode_path, DecodePath::Vaapi(_))
            && self
                .vaapi_retry
                .lock()
                .expect("VAAPI retry lock poisoned")
                .due(Instant::now());
        let ended = {
            let state = self.queue.state.lock().expect("video queue lock poisoned");
            // A resumed CPU tail has an input seek, so it ends at the next loop boundary.
            // A due VAAPI retry needs a cold pass from frame 0 at the next boundary.
            if self.looping
                && !retry_due
                && !state.backend.is_some_and(|status| {
                    status.fallback_reason == Some(VideoFallbackReason::Midstream)
                })
            {
                return Ok(());
            }
            self.eof || state.ended
        };
        let length = self
            .loop_length
            .or(self.info.stream_duration)
            .or(self.info.duration);
        let due = ended
            || length.is_none_or(|length| {
                length.saturating_sub(self.pass_start + self.decoded_end) <= self.standby_lead
            });
        if !due {
            return Ok(());
        }
        let looping = self.loop_period();
        let (queue, worker) = self.spawn_pass(None, looping, Some(STANDBY_FRAMES), None)?;
        self.standby = Some(Standby {
            queue,
            worker: Some(worker),
            looping: looping.is_some(),
            retiring_since: None,
        });
        Ok(())
    }

    /// Start a playback pass outside preparation. `limit` caps standby read-ahead.
    fn spawn_pass(
        &mut self,
        seek: Option<i64>,
        looping: Option<LoopPeriod>,
        limit: Option<usize>,
        fallback: Option<CpuFallback>,
    ) -> Result<(Arc<Queue>, Worker), VideoError> {
        let queue = Arc::new(Queue::default());
        {
            let mut state = queue.state.lock().expect("video queue lock poisoned");
            state.limit = limit;
            #[cfg(test)]
            if let Some((clock, delay)) = &self.start_delay {
                let now = clock.load(std::sync::atomic::Ordering::Acquire);
                state.release_at = Some((Arc::clone(clock), now + delay));
            }
        }
        #[cfg(test)]
        {
            self.spawned += 1;
        }
        let zero_copy = matches!(self.decode_path, DecodePath::Vaapi(_));
        // Only a cold pass from frame 0 retries a helper that missed its startup deadline.
        let retrying = zero_copy
            && seek.is_none()
            && fallback.is_none()
            && self.hardware_failed.load(Ordering::Acquire)
            && self
                .vaapi_retry
                .lock()
                .expect("VAAPI retry lock poisoned")
                .begin(Instant::now())
                .inspect(|backoff| {
                    eprintln!("video-decode vaapi retry backoff={}s", backoff.as_secs());
                })
                .is_some();
        let job = DecodeJob {
            input: self.input.try_clone()?,
            info: self.info.clone(),
            seek,
            looping,
            hardware: zero_copy || self.decode_path == DecodePath::VaapiDownload,
            zero_copy,
            hardware_requested: fallback.is_none()
                && (zero_copy || self.policy == VideoDecodePolicy::HardwarePreferred),
            hardware_failed: Arc::clone(&self.hardware_failed),
            vaapi_retry: Arc::clone(&self.vaapi_retry),
            retrying,
            startup: None,
            fallback,
        };
        #[cfg(test)]
        if let Some(producer) = self.test_producer {
            let worker_queue = Arc::clone(&queue);
            let worker = thread::spawn(move || {
                run_owned_decode(
                    job,
                    worker_queue,
                    false,
                    |_, _, seek, hardware, max_held| Ok(producer(seek, hardware, max_held)),
                )
            });
            return Ok((queue, worker));
        }
        let worker = spawn(job, Arc::clone(&queue), self.output, Arc::clone(&self.pool))?;
        Ok((queue, worker))
    }

    pub(crate) fn retirement_pending(&self) -> bool {
        // Count owned handles. A deferred pass owns no worker before poll_frame starts it.
        self.worker.is_some() || self.standby.is_some()
    }

    /// Nonblocking cancellation; call until the owned workers are joined.
    /// A deferred fallback remains queued for the next frame poll or seek.
    /// # Errors
    /// Sticky worker teardown/deadline failure. Explicit retries still join a
    /// finished worker; a prior failure never becomes successful retirement.
    pub fn poll_stop(&mut self) -> Result<bool, VideoError> {
        self.halted = true;
        let standby = match self.standby.as_mut().map_or(Ok(true), Standby::poll_stop) {
            Ok(true) => {
                self.standby = None;
                true
            }
            Ok(false) => false,
            Err(error) => {
                self.cleanup_fault
                    .get_or_insert_with(|| error.to_string().into());
                false
            }
        };
        Ok(self.poll_stop_current()? && standby)
    }

    fn poll_stop_current(&mut self) -> Result<bool, VideoError> {
        self.eof = true;
        self.at_wrap = false;
        self.queue.cancel();
        let since = *self.retiring_since.get_or_insert_with(Instant::now);
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
            && since.elapsed() >= Duration::from_secs(1)
        {
            self.cleanup_fault
                .get_or_insert_with(|| "video retirement deadline".into());
        }
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
        {
            return match &self.cleanup_fault {
                Some(fault) => Err(VideoError::Cleanup(Arc::clone(fault))),
                None => Ok(false),
            };
        }
        self.stop_current()?;
        Ok(true)
    }
    /// Resume from an absolute source PTS after retiring the previous worker.
    /// A standby of the next loop is kept: that loop still starts at its first frame.
    /// During a fallback the seek retargets the deferred software pass.
    /// # Errors
    /// Retirement, source or worker creation failure.
    pub fn seek_to_source(&mut self, source_pts_ns: i64) -> Result<(), VideoError> {
        if self.retarget_fallback(FallbackStart::Seek(source_pts_ns))? {
            return Ok(());
        }
        self.stop_current()?;
        self.start_replacement_pass(Some(source_pts_ns), None)
    }

    fn start_replacement_pass(
        &mut self,
        seek: Option<i64>,
        fallback: Option<CpuFallback>,
    ) -> Result<(), VideoError> {
        let preserve_timing = fallback.as_ref().is_some_and(|pass| pass.resume.is_some());
        let (queue, worker) = self.spawn_pass(seek, None, None, fallback)?;
        self.queue = queue;
        self.worker = Some(worker);
        self.looping = false;
        self.halted = false;
        self.eof = false;
        self.cycle_duration = None;
        self.dmabuf_origin = None;
        if !preserve_timing {
            self.pass_start = seek.map_or(Duration::ZERO, |source_pts_ns| {
                let origin = self.info.source_start_ns.unwrap_or(0);
                u64::try_from(i128::from(source_pts_ns) - i128::from(origin))
                    .map_or(Duration::ZERO, Duration::from_nanos)
            });
            self.decoded_end = Duration::ZERO;
        }
        Ok(())
    }

    /// Requests a software pass after the DMA-BUF workers have retired. The
    /// source PTS bound includes or excludes the failed frame in the current pass.
    /// An unbounded start decodes from the head of the current loop.
    /// For an included frame, `retry_pts` can preserve the selected frame's
    /// exact decoder-relative PTS across timebase rounding and read-ahead.
    /// Without it the pass origin is used, e.g. when an audio clock maps the PTS.
    /// The next frame polls advance retirement and report cleanup or spawn errors.
    ///
    /// # Errors
    /// Unrepresentable next timestamp.
    pub fn fall_back_to_cpu(
        &mut self,
        reason: VideoFallbackReason,
        source_start: Bound<i64>,
        retry_pts: Option<Duration>,
    ) -> Result<(), VideoError> {
        if !matches!(self.decode_path, DecodePath::Vaapi(_))
            || !matches!(self.renderer_fallback, RendererFallback::Available)
        {
            return Ok(());
        }
        let resume = match source_start {
            Bound::Included(source_pts) => retry_pts
                .map(|pts| presentation_origin(source_pts, pts))
                .or(self.dmabuf_origin)
                .map(|origin| DecodeResume::at(source_pts, origin)),
            Bound::Excluded(source_pts) => self
                .dmabuf_origin
                .map(|origin| DecodeResume::after(source_pts, origin))
                .transpose()?,
            Bound::Unbounded => None,
        };
        let start = resume.map_or(FallbackStart::Beginning, FallbackStart::Resume);
        self.renderer_fallback = RendererFallback::Pending { reason, start };
        self.dmabuf_origin = None;
        self.cycle_duration = None;
        self.hardware_failed.store(true, Ordering::Release);
        // A renderer that cannot import the helper's frames is never retried.
        *self.vaapi_retry.lock().expect("VAAPI retry lock poisoned") = VaapiRetry::Never;
        eprintln!("video-decode fallback=cpu reason={}", reason.token());
        // Retirement failures are sticky and surface from poll_frame or explicit stop.
        let _ = self.poll_stop();
        Ok(())
    }

    /// Replace a selected software frame with a DMA-BUF frame that has no
    /// descriptors, so the host can exercise import rejection without VA-API.
    #[cfg(all(feature = "test-support", target_os = "linux"))]
    pub fn reject_import_for_test(&mut self, frame: crate::VideoFrame) -> crate::VideoDmabufFrame {
        self.decode_path = DecodePath::Vaapi("test-render-node".into());
        self.dmabuf_origin = Some(presentation_origin(frame.source_pts, frame.pts));
        let plane = crate::DmabufPlane {
            object: 0,
            offset: 0,
            pitch: frame.width,
        };
        crate::VideoDmabufFrame {
            width: frame.width,
            height: frame.height,
            pts: frame.pts,
            source_pts: frame.source_pts,
            duration: frame.duration,
            format: crate::Yuv420Format::Nv12,
            color: crate::ResolvedYuvColor::BT709_LIMITED,
            modifier: 0,
            planes: [plane; 2],
            objects: Vec::new(),
            release: None,
        }
    }

    fn retarget_fallback(&mut self, start: FallbackStart) -> Result<bool, VideoError> {
        if let RendererFallback::Pending { reason, .. } = self.renderer_fallback {
            self.check_cleanup()?;
            self.renderer_fallback = RendererFallback::Pending { reason, start };
            return Ok(true);
        }
        Ok(false)
    }

    /// Continue with the next loop, resetting relative PTS.
    ///
    /// At a loop boundary of a looping pass this only resumes the queued next
    /// loop. Otherwise the previous pass is closed and the standby started near
    /// its end takes over; only without one is a decoder started here.
    /// A VAAPI retry standby also replaces the queued next loop of a looping pass.
    /// During a fallback the next loop starts in software after retirement.
    ///
    /// # Errors
    /// Returns bounded teardown, input or worker-creation errors.
    pub fn restart(&mut self) -> Result<(), VideoError> {
        if self.retarget_fallback(FallbackStart::Beginning)? {
            return Ok(());
        }
        // A standby at a wrap is a VAAPI retry: it replaces the queued next loop.
        if self.at_wrap && self.cleanup_fault.is_none() && self.standby.is_none() {
            self.at_wrap = false;
            self.eof = false;
            self.decoded_end = Duration::ZERO;
            self.cycle_duration = None;
            self.dmabuf_origin = None;
            return Ok(());
        }
        self.stop_current()?;
        probe::local_file(&self.input)?;
        if self.hardware_failed.load(Ordering::Acquire)
            && self.standby.as_ref().is_some_and(|standby| {
                !standby
                    .queue
                    .state
                    .lock()
                    .expect("video queue lock poisoned")
                    .backend
                    .is_some_and(|status| status.backend == VideoBackend::Software)
            })
        {
            self.stop()?;
        }
        let (queue, worker, looping) = match self.standby.as_mut().and_then(Standby::take_over) {
            Some((queue, worker, looping)) => {
                self.standby = None;
                (queue, worker, looping)
            }
            None => {
                let looping = self.loop_period();
                let (queue, worker) = self.spawn_pass(None, looping, None, None)?;
                (queue, worker, looping.is_some())
            }
        };
        self.queue = queue;
        self.worker = Some(worker);
        self.looping = looping;
        self.halted = false;
        self.pass_start = Duration::ZERO;
        self.eof = false;
        self.decoded_end = Duration::ZERO;
        self.cycle_duration = None;
        self.dmabuf_origin = None;
        Ok(())
    }

    /// Cancel decode, release queued frames, kill/reap the children and join the
    /// workers, the standby included. Cancels any deferred software pass.
    ///
    /// Repeated calls are harmless. Cancellation wakes a worker waiting on a full queue.
    ///
    /// # Errors
    /// Returns sticky Cleanup on teardown or the original one-second join
    /// deadline. Retain this owner after failure and retry to perform actual join;
    /// a dedicated native quarantine worker may remain alive past that deadline.
    pub fn stop(&mut self) -> Result<(), VideoError> {
        if matches!(self.renderer_fallback, RendererFallback::Pending { .. }) {
            self.renderer_fallback = RendererFallback::Handled;
        }
        self.halted = true;
        if let Some(standby) = self.standby.as_mut() {
            match standby.stop() {
                Ok(()) => self.standby = None,
                Err(error) => {
                    self.cleanup_fault
                        .get_or_insert_with(|| error.to_string().into());
                }
            }
        }
        self.stop_current()
    }

    /// Retire the current pass only; a standby keeps decoding the next loop.
    fn stop_current(&mut self) -> Result<(), VideoError> {
        self.eof = true;
        self.at_wrap = false;
        self.queue.cancel();
        let since = *self.retiring_since.get_or_insert_with(Instant::now);
        let deadline = since + Duration::from_secs(1);
        if let Some(worker) = &self.worker {
            while !worker.is_finished() {
                if Instant::now() >= deadline {
                    let fault = self
                        .cleanup_fault
                        .get_or_insert_with(|| "joining video decoder deadline".into());
                    return Err(VideoError::Cleanup(Arc::clone(fault)));
                }
                thread::sleep(Duration::from_millis(1));
            }
        }
        let result = self.worker.take().map_or(Ok(()), join);
        if let Err(error) = result {
            self.cleanup_fault
                .get_or_insert_with(|| error.to_string().into());
        }
        self.check_cleanup()?;
        self.retiring_since = None;
        Ok(())
    }

    fn check_cleanup(&self) -> Result<(), VideoError> {
        if let Some(fault) = &self.cleanup_fault {
            return Err(VideoError::Cleanup(Arc::clone(fault)));
        }
        Ok(())
    }

    /// Test hook: every worker started from now on withholds its output until
    /// `clock` has advanced `delay` past its start (as `AudioDecoder::delay_start_until`).
    #[cfg(test)]
    fn delay_starts(&mut self, clock: Arc<std::sync::atomic::AtomicU64>, delay: u64) {
        self.start_delay = Some((clock, delay));
    }

    /// Test view: the current pass still withholds its output.
    #[cfg(test)]
    fn withheld(&self) -> bool {
        self.queue.withheld()
    }

    /// Test hook: a scheduled VAAPI retry backoff has elapsed.
    #[cfg(all(test, target_os = "linux"))]
    fn expire_vaapi_backoff_for_test(&mut self) {
        let mut retry = self.vaapi_retry.lock().expect("VAAPI retry lock poisoned");
        if let VaapiRetry::Scheduled { at, .. } = &mut *retry {
            *at = Instant::now();
        }
    }
}

impl Drop for VideoDecoder {
    fn drop(&mut self) {
        // Drop is not a cleanup proof: hosts retain failed owners for explicit
        // join retries. A native quarantine worker itself keeps Child until reap;
        // ordinary Drop has only the same bounded join attempt as explicit stop.
        let _ = self.stop();
    }
}

fn join(worker: JoinHandle<Result<(), VideoError>>) -> Result<(), VideoError> {
    worker
        .join()
        .unwrap_or(Err(VideoError::Protocol("decode worker panicked")))
}

/// The next loop's pass, decoding from the first frame into a short queue until
/// [`VideoDecoder::restart`] hands it over (decision `video/stream-loop-with-spare-pass`).
#[derive(Debug)]
struct Standby {
    queue: Arc<Queue>,
    worker: Option<JoinHandle<Result<(), VideoError>>>,
    looping: bool,
    retiring_since: Option<Instant>,
}
type Worker = JoinHandle<Result<(), VideoError>>;
type Handover = (Arc<Queue>, Worker, bool);
impl Standby {
    /// Hand over the worker with a full-size queue; None if already retired.
    fn take_over(&mut self) -> Option<Handover> {
        let worker = self.worker.take()?;
        self.queue.lift_limit();
        Some((Arc::clone(&self.queue), worker, self.looping))
    }
    fn poll_stop(&mut self) -> Result<bool, VideoError> {
        self.queue.cancel();
        let since = *self.retiring_since.get_or_insert_with(Instant::now);
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
        {
            if since.elapsed() >= Duration::from_secs(1) {
                return Err(VideoError::Cleanup(
                    "video standby retirement deadline".into(),
                ));
            }
            return Ok(false);
        }
        self.worker.take().map_or(Ok(()), join)?;
        Ok(true)
    }
    fn stop(&mut self) -> Result<(), VideoError> {
        self.queue.cancel();
        let since = *self.retiring_since.get_or_insert_with(Instant::now);
        let deadline = since + Duration::from_secs(1);
        if let Some(worker) = &self.worker {
            while !worker.is_finished() {
                if Instant::now() >= deadline {
                    return Err(VideoError::Cleanup("joining video standby deadline".into()));
                }
                thread::sleep(Duration::from_millis(1));
            }
        }
        self.worker.take().map_or(Ok(()), join)
    }
}
impl Drop for Standby {
    fn drop(&mut self) {
        // Never strand a worker on a full queue: cancellation alone lets it
        // stop its FFmpeg and finish. A handed-over worker has no handle here.
        if self.worker.is_some() {
            self.queue.cancel();
        }
    }
}

fn spawn(
    job: DecodeJob,
    queue: Arc<Queue>,
    output: DecodeOutput,
    pool: Arc<FramePool>,
) -> Result<JoinHandle<Result<(), VideoError>>, VideoError> {
    let trace_enabled =
        std::env::var_os("WLR_VIDEO_TRANSPORT_TRACE").is_some_and(|value| value == "1");
    let looping = job.looping;
    Ok(thread::Builder::new()
        .name("video-decode".into())
        .spawn(move || {
            let open = |input, info, seek: Option<i64>, hardware, max_held| {
                Decoder::start_with_output(
                    input,
                    info,
                    seek,
                    hardware,
                    max_held,
                    output,
                    Arc::clone(&pool),
                    looping.filter(|_| seek.is_none()),
                )
            };
            #[cfg(all(test, target_os = "linux"))]
            let open = {
                let queue = Arc::clone(&queue);
                move |input, info, seek, hardware, max_held| {
                    open(input, info, seek, hardware, max_held).inspect(|decoder| {
                        if let Some(process) = &decoder.process {
                            // Preserve ownership even after FFmpeg exits.
                            let ids = WorkerIds {
                                tid: rustix::thread::gettid(),
                                child_pid: process.child.id(),
                            };
                            *queue
                                .worker_ids
                                .lock()
                                .expect("video worker IDs lock poisoned") = Some(ids);
                        }
                    })
                }
            };
            run_owned_decode(job, queue, trace_enabled, open)
        })?)
}

// Bound every hardware attempt and leave time for CPU retry during preparation. nvidia-vaapi-driver creates a CUDA context
// on open: 0.25-0.5 s warm and up to 1.3 s on the first open after idle, which
// one second did not cover (decision `video/vaapi-zero-copy-yuv420`).
const HARDWARE_FIRST_FRAME: Duration = Duration::from_secs(2);
/// Wait before the first VAAPI retry after a startup timeout; a failed retry doubles it.
const VAAPI_RETRY_FIRST: Duration = Duration::from_secs(30);
const VAAPI_RETRY_MAX: Duration = Duration::from_secs(600);

/// Whether a zero-copy helper that fell back to CPU may be tried again.
#[derive(Debug, Clone, Copy, Default)]
enum VaapiRetry {
    /// No helper startup timeout is pending.
    #[default]
    Idle,
    /// After a startup timeout: a cold pass from frame 0 retries once `at` has passed.
    Scheduled { at: Instant, backoff: Duration },
    /// Unsupported codec, decode, midstream or import failure: never retried.
    Never,
}

impl VaapiRetry {
    /// Record a helper fallback: a timeout schedules a retry, anything else ends retries.
    fn note(&mut self, reason: VideoFallbackReason) {
        match reason {
            VideoFallbackReason::FirstFrameTimeout | VideoFallbackReason::StartupBudgetExpired => {
                // A started retry has already doubled its backoff.
                if matches!(self, Self::Idle) {
                    *self = Self::Scheduled {
                        at: Instant::now() + VAAPI_RETRY_FIRST,
                        backoff: VAAPI_RETRY_FIRST,
                    };
                }
            }
            _ => *self = Self::Never,
        }
    }

    fn due(self, now: Instant) -> bool {
        matches!(self, Self::Scheduled { at, .. } if now >= at)
    }

    /// Start a due retry and return its backoff; a failure then waits twice as long.
    fn begin(&mut self, now: Instant) -> Option<Duration> {
        let Self::Scheduled { at, backoff } = *self else {
            return None;
        };
        if now < at {
            return None;
        }
        let next = backoff.saturating_mul(2).min(VAAPI_RETRY_MAX);
        *self = Self::Scheduled {
            at: now + next,
            backoff: next,
        };
        Some(backoff)
    }
}

/// Record a zero-copy helper fallback and report how a retry attempt ended.
fn note_vaapi_fallback(retry: &Mutex<VaapiRetry>, reason: VideoFallbackReason, retrying: bool) {
    let mut retry = retry.lock().expect("VAAPI retry lock poisoned");
    retry.note(reason);
    if retrying {
        match *retry {
            VaapiRetry::Scheduled { at, .. } => eprintln!(
                "video-decode vaapi retry failed reason={} next_in={}s",
                reason.token(),
                at.saturating_duration_since(Instant::now()).as_secs()
            ),
            VaapiRetry::Idle | VaapiRetry::Never => eprintln!(
                "video-decode vaapi retry failed reason={} next=never",
                reason.token()
            ),
        }
    }
}

struct DecodeJob {
    input: File,
    info: VideoInfo,
    seek: Option<i64>,
    /// Repeat the source in this process, mapping loops back with this period.
    looping: Option<LoopPeriod>,
    hardware: bool,
    zero_copy: bool,
    hardware_requested: bool,
    hardware_failed: Arc<AtomicBool>,
    vaapi_retry: Arc<Mutex<VaapiRetry>>,
    /// This cold pass retries a helper that missed its startup deadline.
    retrying: bool,
    /// The initial pass shares the caller's preparation budget across attempts.
    startup: Option<crate::PrepareCancel>,
    fallback: Option<CpuFallback>,
}

#[derive(Debug, Clone, Copy)]
struct DecodeResume {
    target: i64,
    origin: i128,
}

impl DecodeResume {
    fn at(source_pts: i64, origin: i128) -> Self {
        Self {
            target: source_pts,
            origin,
        }
    }

    fn after(source_pts: i64, origin: i128) -> Result<Self, VideoError> {
        let target = source_pts
            .checked_add(1)
            .ok_or(VideoError::Limit("midstream video seek timestamp"))?;
        Ok(Self::at(target, origin))
    }
}

fn presentation_origin(source_pts: i64, pts: Duration) -> i128 {
    i128::from(source_pts) - pts.as_nanos() as i128
}

struct CpuFallback {
    reason: VideoFallbackReason,
    resume: Option<DecodeResume>,
}

// Both queues use the same RGBA-equivalent byte budget. The helper reserves
// surfaces for the queue's effective capacity at launch and keeps that limit
// when the queue cap is lifted at handover.
pub(super) fn queue_limits(
    width: u32,
    height: u32,
    zero_copy: bool,
    limit: Option<usize>,
) -> (usize, Option<usize>) {
    use hw::protocol::{MAX_HELD_LIMIT, RESERVED};

    let bytes = width as usize * height as usize * 4;
    let capacity = (QUEUED_BYTES / bytes).clamp(1, QUEUED_FRAMES);
    if zero_copy {
        let capacity = capacity.min(MAX_HELD_LIMIT - RESERVED);
        let queued = limit.map_or(capacity, |limit| limit.min(capacity));
        (capacity, Some(queued + RESERVED))
    } else {
        (capacity, None)
    }
}

// The constructor seam is private and concrete at runtime. Tests substitute owned
// Python pipe producers, exercising the same admission/retirement/publication loop.
fn run_owned_decode(
    job: DecodeJob,
    queue: Arc<Queue>,
    trace_enabled: bool,
    mut open: impl FnMut(
        File,
        VideoInfo,
        Option<i64>,
        bool,
        Option<usize>,
    ) -> Result<Decoder, VideoError>,
) -> Result<(), VideoError> {
    let DecodeJob {
        input,
        info,
        seek,
        looping: _,
        hardware,
        zero_copy,
        hardware_requested,
        hardware_failed,
        vaapi_retry,
        mut retrying,
        startup,
        fallback,
    } = job;
    let mut hardware =
        hardware && !(zero_copy && hardware_failed.load(Ordering::Acquire) && !retrying);
    let mut attempt = u8::from(fallback.is_some());
    let (mut fallback_reason, mut resume) = match fallback {
        Some(fallback) => (Some(fallback.reason), fallback.resume),
        None => (
            (!hardware && !zero_copy && hardware_requested)
                .then_some(VideoFallbackReason::MetadataNotEligible),
            None,
        ),
    };
    let hardware_deadline = Instant::now() + HARDWARE_FIRST_FRAME;
    loop {
        let limit = {
            let state = queue.state.lock().expect("video queue lock poisoned");
            if state.cancelled {
                return Ok(());
            }
            state.limit
        };
        let (capacity, max_held) =
            queue_limits(info.width, info.height, hardware && zero_copy, limit);
        if let Some(control) = startup.as_ref().filter(|_| resume.is_none())
            && let Err(error) = control.check(PrepareStage::FirstFrame)
        {
            queue.deliver(Err(error), capacity, &mut None);
            return Ok(());
        }
        attempt += 1; // Maximum two: the sole transition is hardware -> software.
        queue
            .state
            .lock()
            .expect("video queue lock poisoned")
            .backend = Some(VideoBackendStatus {
            backend: match (hardware, zero_copy) {
                (true, true) => VideoBackend::VaapiDmabuf,
                (true, false) => VideoBackend::Vaapi,
                (false, _) => VideoBackend::Software,
            },
            attempt,
            first_frame_published: false,
            fallback_reason,
        });
        let mut trace = trace_enabled.then(crate::transport_trace::Counters::default);
        let attempt_seek = resume.map_or(seek, |resume| Some(resume.target));
        // The retained File is cloned only for sequential native owners; never concurrent.
        let opened = input
            .try_clone()
            .map_err(VideoError::from)
            .and_then(|input| open(input, info.clone(), attempt_seek, hardware, max_held));
        let mut decoder = match opened {
            Ok(decoder) => decoder,
            Err(error) => {
                if let Some(stats) = trace.as_ref() {
                    stats.emit(None, "start_error", None);
                }
                if matches!(error, VideoError::Cleanup(_)) {
                    return Err(error);
                }
                if hardware && retryable(&error) && !queue.cancelled() {
                    let reason = VideoFallbackReason::StartFailure.for_helper_error(&error);
                    if zero_copy {
                        hardware_failed.store(true, Ordering::Release);
                        note_vaapi_fallback(&vaapi_retry, reason, std::mem::take(&mut retrying));
                        eprintln!("video-decode fallback=cpu reason={}", reason.token());
                    }
                    queue.note_fallback(reason);
                    fallback_reason = Some(reason);
                    hardware = false;
                    continue;
                }
                queue.deliver(Err(error), capacity, &mut trace);
                return Ok(());
            }
        };
        decoder.transport = trace;
        let native_pid = decoder.process.as_ref().map(|process| process.child.id());
        let mut reason = "cancelled";
        let mut failure = None;
        let mut failure_reason = VideoFallbackReason::DecodeFailure;
        let mut published = false;
        let mut last_hw_frame = None;
        loop {
            if queue.cancelled() {
                break;
            }
            let polled = if !published && resume.is_none() {
                let mut check = || {
                    startup_check(startup.as_ref(), hardware, hardware_deadline).map_err(
                        |(error, reason)| {
                            failure_reason = reason;
                            error
                        },
                    )
                };
                check()
                    .and_then(|()| decoder.poll_frame())
                    .and_then(|frame| {
                        if let Some(control) = startup.as_ref() {
                            // Pending counts from the launch of this attempt; unset, a frame came out.
                            control.progress_at(decoder.pending_since.unwrap_or_else(Instant::now));
                        }
                        // Launch/poll may cross a deadline: never admit a late first frame.
                        check()?;
                        Ok(frame)
                    })
            } else {
                decoder.poll_frame()
            };
            match polled {
                Ok(DecodePoll::Pending) => {
                    match wait_pending(
                        &mut decoder,
                        &queue,
                        (hardware && !published).then_some(hardware_deadline),
                    ) {
                        Ok(true) => {}
                        Ok(false) => break,
                        Err(error) => {
                            reason = "decode_error";
                            failure = Some(error);
                            break;
                        }
                    }
                    // The next iteration checks cancel and startup before another drain.
                }
                Ok(DecodePoll::Eof) if hardware && !published => {
                    reason = "decode_error";
                    failure = Some(VideoError::Protocol("hardware EOF before first frame"));
                    break;
                }
                Ok(mut frame) => {
                    let eof = matches!(frame, DecodePoll::Eof);
                    let timing = match &mut frame {
                        DecodePoll::Frame(frame) => Some((frame.source_pts, &mut frame.pts)),
                        DecodePoll::Yuv420Frame(frame) => Some((frame.source_pts, &mut frame.pts)),
                        DecodePoll::DmabufFrame(frame) => Some((frame.source_pts, &mut frame.pts)),
                        DecodePoll::Pending | DecodePoll::Eof => None,
                    };
                    let timing = if let Some((source_pts, pts)) = timing {
                        if let Some(DecodeResume { target, origin }) = resume {
                            // FFmpeg trim can round back. Keep the frame exactly at the target.
                            if source_pts < target {
                                continue;
                            }
                            let Ok(nanos) = u64::try_from(i128::from(source_pts) - origin) else {
                                reason = "decode_error";
                                failure = Some(VideoError::Limit("resumed video timestamp"));
                                break;
                            };
                            *pts = Duration::from_nanos(nanos);
                        }
                        Some((source_pts, *pts))
                    } else {
                        None
                    };
                    if eof {
                        let mut state = queue.state.lock().expect("video queue lock poisoned");
                        state.period = decoder.measured_period();
                        state.loop_broken = decoder.loop_broken;
                    }
                    if decoder.take_wrap()
                        && !queue.deliver_item(Item::Wrap, capacity, &mut decoder.transport)
                    {
                        break;
                    }
                    let delivered = queue.deliver(Ok(frame), capacity, &mut decoder.transport);
                    if delivered && let Some(timing) = timing {
                        if hardware && zero_copy {
                            last_hw_frame = Some(timing);
                        }
                        if !published {
                            published = true;
                            if let Some(interface) = decoder.metadata.interface() {
                                eprintln!("video-decode interface={}", interface.token());
                            }
                            if let Some(status) = queue
                                .state
                                .lock()
                                .expect("video queue lock poisoned")
                                .backend
                                .as_mut()
                            {
                                status.first_frame_published = true;
                            }
                            if hardware && std::mem::take(&mut retrying) {
                                *vaapi_retry.lock().expect("VAAPI retry lock poisoned") =
                                    VaapiRetry::Idle;
                                hardware_failed.store(false, Ordering::Release);
                                eprintln!("video-decode vaapi retry ok");
                            }
                        }
                    }
                    if eof {
                        reason = "eof";
                    }
                    if !delivered || eof {
                        break;
                    }
                }
                Err(error) => {
                    reason = "decode_error";
                    failure = Some(error);
                    break;
                }
            }
        }
        #[cfg(target_os = "linux")]
        if hardware && zero_copy {
            queue
                .state
                .lock()
                .expect("video queue lock poisoned")
                .held_frame_wait = None;
        }
        let stopped = decoder.stop();
        if let Some(stats) = decoder.transport.as_ref() {
            stats.emit(native_pid, reason, Some(stopped.is_ok()));
        }
        // A completed stop is the ownership barrier, never an operational fault mask.
        stopped.map_err(|error| VideoError::Cleanup(error.to_string().into()))?;
        if let Some(error) = failure {
            if matches!(error, VideoError::Cleanup(_)) {
                return Err(error);
            }
            let retry = hardware && retryable(&error) && !queue.cancelled();
            if retry && !published {
                let reason = failure_reason.for_helper_error(&error);
                if zero_copy {
                    hardware_failed.store(true, Ordering::Release);
                    note_vaapi_fallback(&vaapi_retry, reason, std::mem::take(&mut retrying));
                    eprintln!("video-decode fallback=cpu reason={}", reason.token());
                }
                queue.note_fallback(reason);
                fallback_reason = Some(reason);
                hardware = false;
                continue;
            }
            if retry && let Some((source_pts, pts)) = last_hw_frame {
                let reason = VideoFallbackReason::Midstream;
                hardware_failed.store(true, Ordering::Release);
                note_vaapi_fallback(&vaapi_retry, reason, std::mem::take(&mut retrying));
                resume = match DecodeResume::after(source_pts, presentation_origin(source_pts, pts))
                {
                    Ok(resume) => Some(resume),
                    Err(error) => {
                        queue.deliver(Err(error), capacity, &mut decoder.transport);
                        return Ok(());
                    }
                };
                queue.note_fallback(reason);
                fallback_reason = Some(reason);
                eprintln!(
                    "video-decode fallback=cpu reason={} at_source_pts={source_pts}",
                    reason.token()
                );
                hardware = false;
                continue;
            }
            queue.deliver(Err(error), capacity, &mut decoder.transport);
        }
        return Ok(());
    }
}

fn startup_check(
    control: Option<&crate::PrepareCancel>,
    hardware: bool,
    deadline: Instant,
) -> Result<(), (VideoError, VideoFallbackReason)> {
    if let Some(control) = control {
        control
            .check(PrepareStage::FirstFrame)
            .map_err(|error| (error, VideoFallbackReason::StartupBudgetExpired))?;
    }
    if hardware && Instant::now() >= deadline {
        return Err((
            VideoError::Timeout("hardware first frame"),
            VideoFallbackReason::FirstFrameTimeout,
        ));
    }
    Ok(())
}

fn retryable(error: &VideoError) -> bool {
    !matches!(error, VideoError::Cleanup(_) | VideoError::Cancelled)
}

// Returns false only for cancellation; caller then retires the same owner.
fn wait_pending(
    decoder: &mut Decoder,
    queue: &Queue,
    startup_deadline: Option<Instant>,
) -> Result<bool, VideoError> {
    {
        let state = queue.state.lock().expect("video queue lock poisoned");
        if state.cancelled {
            return Ok(false);
        }
        #[cfg(target_os = "linux")]
        {
            let mut state = state;
            let limit = decoder.pending_surface_limit();
            if state.held_frame_wait.is_some() != limit.is_some() {
                state.held_frame_wait = limit.cloned();
            }
        }
    }
    match WAIT_POLICY {
        WaitPolicy::Polling250us => sleep_pending(&mut decoder.transport),
        WaitPolicy::Readiness2ms => decoder.wait_readiness(startup_deadline)?,
    }
    Ok(!queue.cancelled())
}

fn sleep_pending(trace: &mut Option<crate::transport_trace::Counters>) {
    let started = trace.as_ref().map(|_| Instant::now());
    thread::sleep(Duration::from_micros(250));
    if let (Some(started), Some(stats)) = (started, trace.as_mut()) {
        stats.waited(started.elapsed(), false);
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use std::{fs, path::PathBuf, process::Command};

    use super::*;

    #[test]
    fn a_helper_without_ffmpeg_libraries_has_its_own_reason_and_no_retry() {
        let error = VideoError::Backend("vaapi-helper", Some(7));
        let reason = VideoFallbackReason::DecodeFailure.for_helper_error(&error);
        assert_eq!(reason, VideoFallbackReason::FfmpegLibraries);
        assert_eq!(reason.token(), "ffmpeg-libraries");
        let mut retry = VaapiRetry::default();
        retry.note(reason);
        assert!(matches!(retry, VaapiRetry::Never));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn later_cpu_pass_after_hardware_failure_has_no_preparation_deadline() {
        let mut decoder = retirement_tests::without_worker();
        decoder.decode_path = DecodePath::Vaapi("test-render-node".into());
        decoder.hardware_failed.store(true, Ordering::Release);
        decoder.test_producer = Some(|seek, hardware, _| {
            assert!(!hardware);
            if seek.is_some() {
                // Delay the seek pass before the native frame watchdog starts.
                thread::sleep(Duration::from_millis(5_500));
            }
            crate::tests::controlled(&backend_tests::timed_frame_script(&[10], 0))
        });
        decoder.seek_to_source(10_000_000).unwrap();

        let deadline = Instant::now() + Duration::from_secs(15);
        let first = loop {
            let result = decoder.poll_frame();
            if !matches!(result, Ok(DecodePoll::Pending)) || Instant::now() >= deadline {
                break result;
            }
            thread::sleep(Duration::from_millis(5));
        };
        decoder.stop().unwrap();
        assert!(
            !matches!(first, Err(VideoError::Timeout(_))),
            "unexpected timeout on the CPU seek pass: {first:?}"
        );
        assert!(matches!(first, Ok(DecodePoll::Frame(_))), "{first:?}");
    }

    /// A zero-copy owner whose producer decides each attempt; standbys start at EOF.
    #[cfg(target_os = "linux")]
    fn vaapi_retry_decoder(producer: TestProducer) -> VideoDecoder {
        let mut decoder = retirement_tests::without_worker();
        // restart() requires a regular, non-empty input; the producer never reads it.
        decoder.input = File::open(std::env::current_exe().unwrap()).unwrap();
        decoder.decode_path = DecodePath::Vaapi("test-render-node".into());
        decoder.info.duration = Some(Duration::from_secs(60));
        decoder.test_producer = Some(producer);
        decoder
    }

    #[cfg(target_os = "linux")]
    fn software_pass() -> Decoder {
        crate::tests::controlled(&backend_tests::timed_frame_script(&[0, 40], 0))
    }

    /// Play the current pass to EOF, then let the standby it started settle.
    #[cfg(target_os = "linux")]
    fn play_pass(decoder: &mut VideoDecoder) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match decoder.poll_frame() {
                Ok(DecodePoll::Eof) => break,
                Ok(_) => {}
                Err(error) => panic!("video pass failed: {error}"),
            }
            assert!(Instant::now() < deadline, "video pass reached no EOF");
            thread::sleep(Duration::from_millis(5));
        }
        while let Some(standby) = &decoder.standby {
            let published = standby
                .queue
                .state
                .lock()
                .unwrap()
                .backend
                .is_some_and(|status| status.first_frame_published);
            if published {
                break;
            }
            assert!(Instant::now() < deadline, "standby published no frame");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[cfg(target_os = "linux")]
    fn first_frame(decoder: &mut VideoDecoder) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match decoder.poll_frame() {
                Ok(DecodePoll::Frame(_)) => return,
                Ok(DecodePoll::Pending) => {}
                other => panic!("expected a frame: {other:?}"),
            }
            assert!(Instant::now() < deadline, "no frame");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn zero_copy_timeout_fallback_retries_vaapi_on_cold_restart_after_backoff() {
        static CALLS: std::sync::Mutex<Vec<bool>> = std::sync::Mutex::new(Vec::new());
        let mut decoder = vaapi_retry_decoder(|_, hardware, _| {
            let mut calls = CALLS.lock().unwrap();
            let first_hardware = hardware && !calls.contains(&true);
            calls.push(hardware);
            if first_hardware {
                crate::tests::controlled("import time;time.sleep(30)")
            } else {
                software_pass()
            }
        });
        decoder.restart().unwrap();
        play_pass(&mut decoder);
        let status = decoder.backend_status().unwrap();
        assert_eq!(status.backend, VideoBackend::Software);
        assert_eq!(
            status.fallback_reason,
            Some(VideoFallbackReason::FirstFrameTimeout)
        );

        decoder.expire_vaapi_backoff_for_test();
        let before = CALLS.lock().unwrap().len();
        // The standby started before the backoff elapsed stays software; the next cold one retries.
        decoder.restart().unwrap();
        play_pass(&mut decoder);
        decoder.restart().unwrap();
        first_frame(&mut decoder);
        let calls = CALLS.lock().unwrap().clone();
        assert!(
            calls[before..].contains(&true),
            "no VAAPI retry on a cold restart after the backoff: {calls:?}"
        );

        let status = decoder.backend_status().unwrap();
        assert_eq!(status.backend, VideoBackend::VaapiDmabuf);
        assert!(status.first_frame_published);
        assert_eq!(status.fallback_reason, None);
        assert!(!decoder.hardware_failed.load(Ordering::Acquire));
        decoder.stop().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn zero_copy_vaapi_retry_waits_for_backoff_and_never_follows_unsupported() {
        static TIMEOUT: std::sync::Mutex<Vec<bool>> = std::sync::Mutex::new(Vec::new());
        let mut decoder = vaapi_retry_decoder(|_, hardware, _| {
            TIMEOUT.lock().unwrap().push(hardware);
            if hardware {
                crate::tests::controlled("import time;time.sleep(30)")
            } else {
                software_pass()
            }
        });
        decoder.restart().unwrap();
        play_pass(&mut decoder);
        for _ in 0..3 {
            decoder.restart().unwrap();
            play_pass(&mut decoder);
        }
        decoder.stop().unwrap();
        let calls = TIMEOUT.lock().unwrap().clone();
        assert!(calls[0], "{calls:?}");
        assert_eq!(
            calls.iter().filter(|&&hardware| hardware).count(),
            1,
            "VAAPI retried before the backoff elapsed: {calls:?}"
        );

        static UNSUPPORTED: std::sync::Mutex<Vec<bool>> = std::sync::Mutex::new(Vec::new());
        let mut decoder = vaapi_retry_decoder(|_, hardware, max_held| {
            UNSUPPORTED.lock().unwrap().push(hardware);
            if hardware {
                crate::tests::controlled_hw("raise SystemExit(3)", max_held.unwrap())
            } else {
                software_pass()
            }
        });
        decoder.restart().unwrap();
        play_pass(&mut decoder);
        assert_eq!(
            decoder.backend_status().unwrap().fallback_reason,
            Some(VideoFallbackReason::CodecUnsupported)
        );
        decoder.expire_vaapi_backoff_for_test();
        for _ in 0..3 {
            decoder.restart().unwrap();
            play_pass(&mut decoder);
        }
        decoder.stop().unwrap();
        let calls = UNSUPPORTED.lock().unwrap().clone();
        assert!(calls[0], "{calls:?}");
        assert_eq!(
            calls.iter().filter(|&&hardware| hardware).count(),
            1,
            "VAAPI retried after an unsupported codec: {calls:?}"
        );
    }

    #[test]
    fn zero_copy_queue_and_helper_share_one_frame_budget() {
        use hw::protocol::{MAX_HELD_LIMIT, RESERVED};

        for (width, height, limit, expected_capacity, expected_held) in [
            (3840, 2160, None, 2, 6),
            (1920, 1080, None, 6, 10),
            (2, 2, None, 6, 10),
            (1920, 1080, Some(STANDBY_FRAMES), 6, 7),
            (3840, 2160, Some(STANDBY_FRAMES), 2, 6),
        ] {
            let (capacity, max_held) = queue_limits(width, height, true, limit);
            let max_held = max_held.unwrap();
            assert_eq!(capacity, expected_capacity, "{width}x{height} base queue");
            assert_eq!(
                max_held, expected_held,
                "{width}x{height} helper, {limit:?}"
            );
            assert!(max_held <= MAX_HELD_LIMIT);
            assert_eq!(
                max_held - RESERVED,
                limit.map_or(capacity, |n| n.min(capacity))
            );
        }
        assert_eq!(queue_limits(3840, 2160, false, None), (2, None));
    }

    #[cfg(unix)]
    #[test]
    fn readiness_wait_cancelled_owner_never_waits_or_publishes() {
        let queue = Queue::default();
        queue.cancel();
        let mut decoder = crate::tests::controlled("import time;time.sleep(30)");
        decoder.transport = Some(crate::transport_trace::Counters::default());
        let admitted = wait_pending(&mut decoder, &queue, None);
        let calls = decoder.transport.as_ref().unwrap().readiness_count;
        decoder.stop().unwrap();
        assert!(!admitted.unwrap());
        assert_eq!(calls, 0);
        assert!(queue.pop().is_none());
    }

    #[test]
    fn transport_trace_full_queue_cancel_measures_actual_condvar_wait() {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let queue = Arc::new(Queue {
            wait_observer: Some(tx),
            ..Queue::default()
        });
        assert!(queue.deliver(Ok(DecodePoll::Pending), 1, &mut None));
        let producer = Arc::clone(&queue);
        let worker = thread::spawn(move || {
            let mut trace = Some(crate::transport_trace::Counters::default());
            let delivered = producer.deliver(Ok(DecodePoll::Pending), 1, &mut trace);
            (delivered, trace.unwrap())
        });
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        queue.cancel();
        let (delivered, stats) = worker.join().unwrap();
        assert!(!delivered);
        assert!(queue.pop().is_none());
        assert!(stats.queue_wait_count >= 1 && stats.queue_wait_ns > 0);
    }

    #[test]
    fn transport_trace_pending_sleep_keeps_existing_sleep_policy() {
        let mut trace = Some(crate::transport_trace::Counters::default());
        sleep_pending(&mut trace);
        let stats = trace.unwrap();
        assert_eq!(stats.sleep_count, 1);
        assert!(stats.sleep_ns >= 250_000);
        sleep_pending(&mut None);
    }

    #[cfg(target_os = "linux")]
    struct Fixture(PathBuf);
    #[cfg(target_os = "linux")]
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn public_drop_wakes_confirmed_full_queue_and_reaps_worker_and_child() {
        let root =
            Fixture(std::env::temp_dir().join(format!("wlr-video-drop-{}", std::process::id())));
        fs::create_dir(&root.0).unwrap();
        let path = root.0.join("clip.mkv");
        let status = Command::new("/usr/bin/ffmpeg")
            .args([
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=16x16:rate=10:duration=4",
                "-c:v",
                "ffv1",
                "-pix_fmt",
                "bgr0",
                "-threads",
                "1",
                "-y",
            ])
            .arg(&path)
            .status()
            .unwrap();
        assert!(
            status.success(),
            "controlled drop fixture generation failed"
        );
        let decoder = VideoDecoder::open(File::open(&path).unwrap()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let queued = decoder.queue.state.lock().unwrap().frames.len();
            if queued == QUEUED_FRAMES {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "actual queue did not fill, queued={queued}"
            );
            thread::sleep(Duration::from_millis(1));
        }
        let WorkerIds { tid, child_pid } = decoder
            .queue
            .worker_ids
            .lock()
            .expect("video worker IDs lock poisoned")
            .expect("decoder worker must publish its TID and child PID before the queue fills");
        let worker = PathBuf::from(format!("/proc/self/task/{tid}"));
        let child = PathBuf::from(format!("/proc/{child_pid}"));
        let worker_comm = fs::read_to_string(worker.join("comm")).expect("read owned worker comm");
        assert_eq!(
            worker_comm.trim(),
            "video-decode",
            "unexpected name for owned worker {tid}"
        );
        let children =
            fs::read_to_string(worker.join("children")).expect("read owned worker children");
        let child_pid_text = child_pid.to_string();
        assert!(
            children.split_whitespace().any(|pid| pid == child_pid_text),
            "owned worker {tid} must list decoder child {child_pid}"
        );
        let child_comm = fs::read_to_string(child.join("comm")).expect("read owned child comm");
        assert_eq!(
            child_comm.trim(),
            "ffmpeg",
            "unexpected name for owned decoder child {child_pid}"
        );
        let worker_exit = crate::tests::watch_thread_exit(tid);
        let started = Instant::now();
        drop(decoder);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "full queue blocked Drop"
        );
        crate::tests::assert_thread_exits(&worker_exit, "public Drop left owned video worker");
        assert!(
            !child.exists(),
            "public Drop left owned process {}",
            child.display()
        );
    }
}

#[cfg(test)]
mod retirement_tests {
    use super::*;
    pub(super) fn controlled(worker: JoinHandle<Result<(), VideoError>>) -> VideoDecoder {
        let mut video = without_worker();
        video.worker = Some(worker);
        video
    }

    pub(super) fn without_worker() -> VideoDecoder {
        VideoDecoder {
            input: File::open("/dev/null").unwrap(),
            info: VideoInfo {
                alpha: crate::VideoAlphaMode::Opaque,
                width: 2,
                height: 2,
                codec: "test".into(),
                duration: None,
                source_start_ns: None,
                stream_duration: None,
                color_assumptions: Vec::new(),
                sample_aspect: crate::geometry::SampleAspect::Identity,
                conversion: crate::probe::Conversion::Rgb {
                    filter: String::new(),
                },
                deinterlace: probe::Deinterlace::Progressive,
                packets: None,
            },
            policy: VideoDecodePolicy::Software,
            decode_path: DecodePath::Cpu(CpuReason::Setting),
            hardware_failed: Arc::default(),
            vaapi_retry: Arc::default(),
            dmabuf_origin: None,
            renderer_fallback: RendererFallback::Available,
            output: DecodeOutput::Rgba,
            queue: Arc::new(Queue::default()),
            pool: Arc::default(),
            worker: None,
            eof: false,
            decoded_end: Duration::ZERO,
            cycle_duration: None,
            cleanup_fault: None,
            retiring_since: None,
            looping: false,
            at_wrap: false,
            pass_start: Duration::ZERO,
            period: None,
            loop_length: None,
            loop_disabled: false,
            // The worker here is a stand-in: no standby of a real source starts.
            halted: true,
            standby: None,
            standby_lead: STANDBY_LEAD,
            start_delay: None,
            test_producer: None,
            spawned: 0,
        }
    }
    #[test]
    fn pending_video_retirement_has_deadline_and_panic_stays_fatal() {
        let (release, wait) = std::sync::mpsc::sync_channel(1);
        let mut pending = controlled(thread::spawn(move || {
            wait.recv().unwrap();
            Ok(())
        }));
        pending.retiring_since = Some(Instant::now() - Duration::from_secs(2));
        let first = pending.poll_stop();
        let held = pending.retirement_pending();
        release.send(()).unwrap(); // Release even when the first result is unexpected.
        let deadline = Instant::now() + Duration::from_secs(2);
        while pending
            .worker
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
        {
            assert!(
                Instant::now() < deadline,
                "released worker failed to finish"
            );
            thread::yield_now();
        }
        assert!(
            pending.retirement_pending(),
            "finished-but-unjoined handle must remain counted"
        );
        let late = pending.stop();
        assert!(
            matches!(first, Err(VideoError::Cleanup(_))),
            "first={first:?}"
        );
        assert!(held, "unjoined worker must remain counted");
        assert!(matches!(late, Err(VideoError::Cleanup(_))), "late={late:?}");
        assert_eq!(
            first.unwrap_err().to_string(),
            late.unwrap_err().to_string()
        );
        assert!(
            !pending.retirement_pending(),
            "finished worker must be actually joined"
        );
        // Completion known before this retirement observation must join cleanly,
        // even if the host did not poll until an old retirement clock had expired.
        let finished = thread::spawn(|| Ok(()));
        let finish_deadline = Instant::now() + Duration::from_secs(2);
        while !finished.is_finished() {
            assert!(Instant::now() < finish_deadline);
            thread::yield_now();
        }
        let mut clean = controlled(finished);
        clean.retiring_since = Some(Instant::now() - Duration::from_secs(2));
        assert!(
            clean.retirement_pending(),
            "finished-unjoined is still owned"
        );
        assert!(matches!(clean.poll_stop(), Ok(true)));
        assert!(!clean.retirement_pending());
        clean.stop().unwrap();

        let mut panic = controlled(thread::spawn(|| panic!("injected video owner panic")));
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            match panic.poll_stop() {
                Err(VideoError::Cleanup(_)) => break,
                Ok(false) => {
                    assert!(Instant::now() < deadline);
                    thread::yield_now();
                }
                other => panic!("unexpected retirement {other:?}"),
            }
        }
        assert!(matches!(panic.stop(), Err(VideoError::Cleanup(_))));
        assert!(matches!(panic.restart(), Err(VideoError::Cleanup(_))));
        assert!(matches!(panic.poll_frame(), Err(VideoError::Cleanup(_))));
    }

    #[cfg(unix)]
    #[test]
    fn deferred_renderer_fallback_latches_the_retirement_deadline() {
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let mut decoder = controlled(thread::spawn(move || {
            let _ = wait.recv();
            Ok(())
        }));
        decoder.decode_path = DecodePath::Vaapi("test-render-node".into());
        decoder
            .fall_back_to_cpu(VideoFallbackReason::ImportFailure, Bound::Unbounded, None)
            .unwrap();
        decoder.retiring_since = Some(Instant::now() - Duration::from_secs(1));
        let result = decoder.poll_frame();
        let Err(VideoError::Cleanup(fault)) = result else {
            panic!("retirement deadline must surface from poll_frame: {result:?}");
        };
        assert!(decoder.retirement_pending());
        assert!(matches!(decoder.poll_stop(), Err(VideoError::Cleanup(late)) if late == fault));
        assert!(
            decoder.retirement_pending(),
            "the gated worker is still owned"
        );
        drop(release);
        let deadline = Instant::now() + Duration::from_secs(2);
        while decoder
            .worker
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
        {
            assert!(
                Instant::now() < deadline,
                "released worker failed to finish"
            );
            thread::yield_now();
        }
        assert!(
            decoder.retirement_pending(),
            "finished worker is still owned"
        );
        assert!(matches!(decoder.stop(), Err(VideoError::Cleanup(late)) if late == fault));
        assert!(!decoder.retirement_pending());
        assert!(matches!(decoder.poll_frame(), Err(VideoError::Cleanup(late)) if late == fault));
        assert_eq!(decoder.spawned, 0);
    }

    #[cfg(unix)]
    #[test]
    fn deferred_retry_keeps_the_selected_pts_despite_timebase_rounding() {
        let mut decoder = controlled(thread::spawn(|| Ok(())));
        decoder.decode_path = DecodePath::Vaapi("test-render-node".into());
        decoder.dmabuf_origin = Some(33_366_666);
        let source_pts = 66_733_333;
        let selected_pts = Duration::from_nanos(33_366_666);

        decoder
            .fall_back_to_cpu(
                VideoFallbackReason::ImportFailure,
                Bound::Included(source_pts),
                Some(selected_pts),
            )
            .unwrap();
        let RendererFallback::Pending {
            start: FallbackStart::Resume(resume),
            ..
        } = decoder.renderer_fallback
        else {
            panic!("expected a deferred retry of the selected frame");
        };
        assert_eq!(resume.target, source_pts);
        assert_eq!(resume.origin, 33_366_667);
        decoder.stop().unwrap();
    }
}

#[cfg(test)]
mod backend_tests {
    use super::*;
    #[cfg(unix)]
    use std::path::Path;

    fn info() -> VideoInfo {
        VideoInfo {
            alpha: crate::VideoAlphaMode::Opaque,
            width: 2,
            height: 2,
            codec: "test".into(),
            duration: None,
            source_start_ns: None,
            stream_duration: None,
            color_assumptions: Vec::new(),
            sample_aspect: crate::geometry::SampleAspect::Identity,
            conversion: crate::probe::Conversion::Rgb {
                filter: String::new(),
            },
            deinterlace: probe::Deinterlace::Progressive,
            packets: None,
        }
    }
    fn job(control: crate::PrepareCancel) -> DecodeJob {
        DecodeJob {
            input: File::open("/dev/null").unwrap(),
            info: info(),
            seek: Some(10_000_000),
            looping: None,
            hardware: true,
            zero_copy: false,
            hardware_requested: true,
            hardware_failed: Arc::default(),
            vaapi_retry: Arc::default(),
            retrying: false,
            startup: Some(control),
            fallback: None,
        }
    }
    #[cfg(unix)]
    fn frame_script(exit: i32) -> String {
        timed_frame_script(&[10], exit)
    }
    #[cfg(unix)]
    pub(super) fn timed_frame_script(pts: &[i64], exit: i32) -> String {
        let mut metadata = String::from("#tb 0: 1/1000\n#dimensions 0: 2x2\n#sar 0: 1/1\n");
        for pts in pts {
            use std::fmt::Write;
            writeln!(metadata, "0, 0, {pts}, 40, 16, 0x0").unwrap();
        }
        let bytes = pts.len() * 16;
        format!(
            "import os;os.write(2,{metadata:?}.encode());os.write(1,bytes([255])*{bytes});raise SystemExit({exit})"
        )
    }
    #[cfg(unix)]
    fn gone(pid: u32) -> bool {
        !Path::new(&format!("/proc/{pid}")).exists()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn standby_opens_helper_with_its_capped_queue_budget() {
        let queue = Arc::new(Queue::default());
        queue.state.lock().unwrap().limit = Some(STANDBY_FRAMES);
        let mut standby = job(crate::PrepareCancel::new());
        standby.seek = None;
        standby.info.width = 1920;
        standby.info.height = 1080;
        standby.zero_copy = true;

        let result = run_owned_decode(standby, queue, false, |_, _, seek, hardware, max_held| {
            assert_eq!(seek, None);
            assert!(hardware);
            assert_eq!(
                max_held,
                Some(7),
                "standby has three queue slots and four reserved"
            );
            Err(VideoError::Cleanup("test stops at helper open".into()))
        });
        assert!(
            matches!(result, Err(VideoError::Cleanup(message)) if message.as_ref() == "test stops at helper open")
        );
    }

    #[cfg(unix)]
    #[test]
    fn backend_startup_retires_actual_failed_hw_before_single_cpu_and_preserves_pts() {
        let queue = Arc::new(Queue::default());
        let mut calls = Vec::new();
        let mut pids = Vec::new();
        let result = run_owned_decode(
            job(crate::PrepareCancel::new()),
            Arc::clone(&queue),
            false,
            |_, _, seek, hardware, _| {
                assert_eq!(seek, Some(10_000_000));
                assert!(
                    pids.iter().copied().all(gone),
                    "previous native owner not reaped"
                );
                calls.push(hardware);
                let software_script = frame_script(0);
                let decoder = crate::tests::controlled(if hardware {
                    "raise SystemExit(1)"
                } else {
                    &software_script
                });
                pids.push(decoder.process.as_ref().unwrap().child.id());
                Ok(decoder)
            },
        );
        assert!(pids.iter().copied().all(gone));
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(calls, [true, false]);
        assert_eq!(
            queue.state.lock().unwrap().backend,
            Some(VideoBackendStatus {
                backend: VideoBackend::Software,
                attempt: 2,
                first_frame_published: true,
                fallback_reason: Some(VideoFallbackReason::DecodeFailure),
            })
        );
        let Some(Ok(DecodePoll::Frame(frame))) = queue.pop() else {
            panic!("missing real CPU frame")
        };
        assert_eq!(frame.source_pts, 10_000_000);
        assert_eq!(frame.pts, Duration::ZERO);
        assert_eq!(frame.duration, Duration::from_millis(40));
        assert_eq!(frame.rgba, [255; 16]);
        assert!(matches!(queue.pop(), Some(Ok(DecodePoll::Eof))));
        assert!(queue.pop().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn backend_first_published_frame_prohibits_midstream_retry() {
        let queue = Arc::new(Queue::default());
        let mut calls = 0;
        let mut pid = 0;
        let result = run_owned_decode(
            job(crate::PrepareCancel::new()),
            Arc::clone(&queue),
            false,
            |_, _, _, hardware, _| {
                calls += 1;
                assert!(hardware);
                let decoder = crate::tests::controlled(&frame_script(1));
                pid = decoder.process.as_ref().unwrap().child.id();
                Ok(decoder)
            },
        );
        assert!(gone(pid));
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(calls, 1);
        assert_eq!(
            queue.state.lock().unwrap().backend,
            Some(VideoBackendStatus {
                backend: VideoBackend::Vaapi,
                attempt: 1,
                first_frame_published: true,
                fallback_reason: None,
            })
        );
        assert!(matches!(queue.pop(), Some(Ok(DecodePoll::Frame(_)))));
        assert!(matches!(queue.pop(), Some(Err(VideoError::Backend(_, _)))));
        assert!(queue.pop().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn renderer_fallback_includes_or_excludes_the_failed_frame_without_rebasing_pts() {
        let source_pts = 50_000_000;
        let origin = presentation_origin(source_pts, Duration::from_millis(40));
        for (resume, seek, includes_target) in [
            (DecodeResume::at(source_pts, origin), source_pts, true),
            (
                DecodeResume::after(source_pts, origin).unwrap(),
                source_pts + 1,
                false,
            ),
        ] {
            let queue = Arc::new(Queue::default());
            let mut job = job(crate::PrepareCancel::new());
            job.zero_copy = true;
            job.hardware_requested = false;
            job.hardware_failed.store(true, Ordering::Release);
            job.startup = None;
            job.fallback = Some(CpuFallback {
                reason: VideoFallbackReason::ImportFailure,
                resume: Some(resume),
            });
            run_owned_decode(
                job,
                Arc::clone(&queue),
                false,
                |_, _, target, hardware, _| {
                    assert!(!hardware);
                    assert_eq!(target, Some(seek));
                    Ok(crate::tests::controlled(&timed_frame_script(
                        &[10, 50, 90],
                        0,
                    )))
                },
            )
            .unwrap();
            if includes_target {
                let Some(Ok(DecodePoll::Frame(frame))) = queue.pop() else {
                    panic!("missing retry of the failed frame");
                };
                assert_eq!(frame.source_pts, source_pts);
                assert_eq!(frame.pts, Duration::from_millis(40));
            }
            let Some(Ok(DecodePoll::Frame(frame))) = queue.pop() else {
                panic!("missing next software frame");
            };
            assert_eq!(frame.source_pts, 90_000_000);
            assert_eq!(frame.pts, Duration::from_millis(80));
            assert!(matches!(queue.pop(), Some(Ok(DecodePoll::Eof))));
            assert!(queue.pop().is_none());
            assert_eq!(
                queue.state.lock().unwrap().backend,
                Some(VideoBackendStatus {
                    backend: VideoBackend::Software,
                    attempt: 2,
                    first_frame_published: true,
                    fallback_reason: Some(VideoFallbackReason::ImportFailure),
                })
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn deferred_renderer_fallback_accepts_seek_restart_and_stop() {
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let mut decoder = super::retirement_tests::controlled(thread::spawn(move || {
            let _ = wait.recv();
            Ok(())
        }));
        decoder.decode_path = DecodePath::Vaapi("test-render-node".into());
        decoder
            .fall_back_to_cpu(VideoFallbackReason::ImportFailure, Bound::Unbounded, None)
            .unwrap();
        decoder.seek_to_source(90_000_000).unwrap();
        assert!(matches!(
            decoder.renderer_fallback,
            RendererFallback::Pending {
                start: FallbackStart::Seek(90_000_000),
                ..
            }
        ));
        decoder.restart().unwrap();
        assert!(matches!(
            decoder.renderer_fallback,
            RendererFallback::Pending {
                start: FallbackStart::Beginning,
                ..
            }
        ));
        decoder.seek_to_source(50_000_000).unwrap();
        assert_eq!(decoder.spawned, 0);

        drop(release);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !decoder.poll_stop().unwrap() {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        assert!(!decoder.retirement_pending());
        assert!(matches!(
            decoder.renderer_fallback,
            RendererFallback::Pending {
                start: FallbackStart::Seek(50_000_000),
                ..
            }
        ));
        decoder.stop().unwrap();
        assert!(matches!(decoder.poll_frame(), Ok(DecodePoll::Eof)));
        assert_eq!(decoder.spawned, 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn zero_copy_midstream_failure_resumes_on_cpu_after_last_published_source_pts() {
        let queue = Arc::new(Queue::default());
        let mut job = job(crate::PrepareCancel::new());
        job.zero_copy = true;
        let hardware_failed = Arc::clone(&job.hardware_failed);
        let mut calls = Vec::new();
        let mut pid = None;
        run_owned_decode(job, Arc::clone(&queue), false, |_, _, seek, hardware, _| {
            calls.push((hardware, seek));
            if hardware {
                assert_eq!(
                    queue.state.lock().unwrap().backend.unwrap().backend,
                    VideoBackend::VaapiDmabuf
                );
                let decoder = crate::tests::controlled(&frame_script(1));
                pid = Some(decoder.process.as_ref().unwrap().child.id());
                Ok(decoder)
            } else {
                assert!(gone(pid.unwrap()), "helper must be reaped before CPU open");
                // A decoder may round the seek back to the preceding PTS.
                Ok(crate::tests::controlled(&timed_frame_script(&[10, 50], 0)))
            }
        })
        .unwrap();
        assert_eq!(calls, [(true, Some(10_000_000)), (false, Some(10_000_001))]);
        assert!(hardware_failed.load(Ordering::Acquire));
        assert_eq!(
            queue.state.lock().unwrap().backend,
            Some(VideoBackendStatus {
                backend: VideoBackend::Software,
                attempt: 2,
                first_frame_published: true,
                fallback_reason: Some(VideoFallbackReason::Midstream),
            })
        );
        for (expected_source, expected_pts) in [(10_000_000, 0), (50_000_000, 40)] {
            let Some(Ok(DecodePoll::Frame(frame))) = queue.pop() else {
                panic!("missing frame at source PTS {expected_source}");
            };
            assert_eq!(frame.source_pts, expected_source);
            assert_eq!(frame.pts, Duration::from_millis(expected_pts));
        }
        assert!(matches!(queue.pop(), Some(Ok(DecodePoll::Eof))));
        assert!(queue.pop().is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn zero_copy_codec_rejection_falls_back_once_and_disables_hardware_for_later_passes() {
        let queue = Arc::new(Queue::default());
        let hardware_failed = Arc::new(AtomicBool::new(false));
        let new_job = || DecodeJob {
            zero_copy: true,
            hardware_failed: Arc::clone(&hardware_failed),
            ..job(crate::PrepareCancel::new())
        };
        let mut calls = Vec::new();
        run_owned_decode(
            new_job(),
            Arc::clone(&queue),
            false,
            |_, _, seek, hardware, max_held| {
                assert_eq!(seek, Some(10_000_000));
                calls.push(hardware);
                let decoder = if hardware {
                    crate::tests::controlled_hw("raise SystemExit(3)", max_held.unwrap())
                } else {
                    crate::tests::controlled(&frame_script(0))
                };
                Ok(decoder)
            },
        )
        .unwrap();
        assert_eq!(calls, [true, false]);
        assert_eq!(
            queue.state.lock().unwrap().backend,
            Some(VideoBackendStatus {
                backend: VideoBackend::Software,
                attempt: 2,
                first_frame_published: true,
                fallback_reason: Some(VideoFallbackReason::CodecUnsupported),
            })
        );
        assert!(matches!(queue.pop(), Some(Ok(DecodePoll::Frame(_)))));
        assert!(matches!(queue.pop(), Some(Ok(DecodePoll::Eof))));
        assert!(queue.pop().is_none());

        let later = Arc::new(Queue::default());
        run_owned_decode(
            new_job(),
            Arc::clone(&later),
            false,
            |_, _, seek, hardware, _| {
                assert_eq!(seek, Some(10_000_000));
                assert!(!hardware, "new pass tried hardware after fallback");
                Ok(crate::tests::controlled(&frame_script(0)))
            },
        )
        .unwrap();
        assert_eq!(
            later.state.lock().unwrap().backend,
            Some(VideoBackendStatus {
                backend: VideoBackend::Software,
                attempt: 1,
                first_frame_published: true,
                fallback_reason: None,
            })
        );
    }

    #[test]
    fn backend_original_cancel_budget_survives_failed_hw_and_blocks_cpu_open() {
        let queue = Arc::new(Queue::default());
        let control = crate::PrepareCancel::new();
        let mut calls = 0;
        let result = run_owned_decode(
            job(control.clone()),
            Arc::clone(&queue),
            false,
            |_, _, _, _, _| {
                calls += 1;
                control.cancel();
                Err(VideoError::Backend("test init", Some(1)))
            },
        );
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(calls, 1);
        assert!(matches!(queue.pop(), Some(Err(VideoError::Cancelled))));
        assert!(queue.pop().is_none());
    }

    #[test]
    fn backend_uncertain_cleanup_is_join_failure_and_never_cpu_retry() {
        let queue = Arc::new(Queue::default());
        let mut calls = 0;
        let result = run_owned_decode(
            job(crate::PrepareCancel::new()),
            Arc::clone(&queue),
            false,
            |_, _, _, _, _| {
                calls += 1;
                Err(VideoError::Cleanup("unconfirmed test owner".into()))
            },
        );
        assert!(matches!(result, Err(VideoError::Cleanup(_))), "{result:?}");
        assert_eq!(calls, 1);
        assert!(queue.pop().is_none());
        let mut owner = super::retirement_tests::controlled(thread::spawn(move || result));
        let first = owner.stop().unwrap_err();
        assert!(matches!(first, VideoError::Cleanup(_)), "{first:?}");
        assert!(!owner.retirement_pending());
        let second = owner.stop().unwrap_err();
        assert_eq!(first.to_string(), second.to_string());
        assert!(matches!(owner.restart(), Err(VideoError::Cleanup(_))));
    }

    #[cfg(unix)]
    #[test]
    fn backend_empty_hw_eof_retires_before_cpu_and_no_infinite_retry() {
        let queue = Arc::new(Queue::default());
        let mut calls = Vec::new();
        let mut pids = Vec::new();
        let result = run_owned_decode(
            job(crate::PrepareCancel::new()),
            Arc::clone(&queue),
            false,
            |_, _, _, hardware, _| {
                assert!(pids.iter().copied().all(gone));
                calls.push(hardware);
                let decoder = crate::tests::controlled(if hardware {
                    "pass"
                } else {
                    "raise SystemExit(1)"
                });
                pids.push(decoder.process.as_ref().unwrap().child.id());
                Ok(decoder)
            },
        );
        assert!(pids.iter().copied().all(gone));
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(calls, [true, false]);
        assert!(matches!(queue.pop(), Some(Err(VideoError::Backend(_, _)))));
        assert!(queue.pop().is_none());
    }
    #[cfg(unix)]
    #[test]
    fn backend_actual_first_frame_timeout_reaps_idle_hw_then_commits_cpu_reason() {
        let queue = Arc::new(Queue::default());
        let mut calls = Vec::new();
        let mut pids = Vec::new();
        let started = Instant::now();
        let result = run_owned_decode(
            job(crate::PrepareCancel::new()),
            Arc::clone(&queue),
            false,
            |_, _, _, hardware, _| {
                assert!(
                    pids.iter().copied().all(gone),
                    "old owner still alive before fallback"
                );
                calls.push(hardware);
                let software_script = frame_script(0);
                let decoder = crate::tests::controlled(if hardware {
                    "import time;time.sleep(30)"
                } else {
                    &software_script
                });
                pids.push(decoder.process.as_ref().unwrap().child.id());
                Ok(decoder)
            },
        );
        assert!(pids.iter().copied().all(gone));
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(calls, [true, false]);
        assert!(started.elapsed() >= HARDWARE_FIRST_FRAME);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(
            queue.state.lock().unwrap().backend,
            Some(VideoBackendStatus {
                backend: VideoBackend::Software,
                attempt: 2,
                first_frame_published: true,
                fallback_reason: Some(VideoFallbackReason::FirstFrameTimeout),
            })
        );
        assert!(matches!(queue.pop(), Some(Ok(DecodePoll::Frame(_)))));
        assert!(matches!(queue.pop(), Some(Ok(DecodePoll::Eof))));
    }
}

#[cfg(all(test, unix))]
mod quarantine_tests {
    use super::*;
    use std::{
        path::Path,
        sync::{atomic::Ordering, mpsc},
    };

    struct ReleaseGate(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for ReleaseGate {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn renderer_fallback_polls_reap_before_starting_the_software_pass() {
        let mut previous = crate::tests::controlled("import time;time.sleep(30)");
        let process = previous
            .process
            .as_mut()
            .expect("controlled native decoder");
        let pid = process.child.id();
        let gate = Arc::new(AtomicBool::new(false));
        process.set_reap_gate_for_test(Arc::clone(&gate));
        let queue = Arc::new(Queue::default());
        let previous_queue = Arc::clone(&queue);
        let worker = thread::spawn(move || {
            while !previous_queue.cancelled() {
                thread::sleep(Duration::from_millis(1));
            }
            previous.stop()
        });
        let mut decoder = super::retirement_tests::controlled(worker);
        let _release_on_unwind = ReleaseGate(Arc::clone(&gate));
        decoder.queue = queue;
        decoder.decode_path = DecodePath::Vaapi("test-render-node".into());
        decoder.dmabuf_origin = Some(presentation_origin(50_000_000, Duration::from_millis(40)));
        decoder.test_producer = Some(|seek, hardware, _| {
            assert!(!hardware);
            let pts: &[i64] = match seek {
                Some(target) => {
                    assert_eq!(target, 50_000_001);
                    &[50, 90]
                }
                None => &[10], // The next loop starts from the beginning.
            };
            crate::tests::controlled(&super::backend_tests::timed_frame_script(pts, 0))
        });
        let (release_standby, wait_standby) = mpsc::channel::<()>();
        decoder.standby = Some(Standby {
            queue: Arc::new(Queue::default()),
            worker: Some(thread::spawn(move || {
                let _ = wait_standby.recv();
                Ok(())
            })),
            looping: false,
            retiring_since: None,
        });

        let started = Instant::now();
        let result = decoder.fall_back_to_cpu(
            VideoFallbackReason::ImportFailure,
            Bound::Excluded(50_000_000),
            None,
        );
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "fallback waited for reap"
        );
        result.unwrap();
        decoder
            .fall_back_to_cpu(
                VideoFallbackReason::Midstream,
                Bound::Excluded(90_000_000),
                None,
            )
            .unwrap();
        assert!(matches!(decoder.poll_frame(), Ok(DecodePoll::Pending)));
        assert!(decoder.retirement_pending());
        assert_eq!(decoder.spawned, 0);
        let native = format!("/proc/{pid}");
        assert!(Path::new(&native).exists());

        gate.store(true, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(2);
        while decoder.worker.is_some() {
            assert!(matches!(decoder.poll_frame(), Ok(DecodePoll::Pending)));
            assert!(Instant::now() < deadline, "released worker was not joined");
            thread::yield_now();
        }
        assert!(!Path::new(&native).exists());
        assert!(decoder.retirement_pending(), "standby is still owned");
        assert_eq!(decoder.spawned, 0);

        drop(release_standby);
        let deadline = Instant::now() + Duration::from_secs(2);
        let frame = loop {
            match decoder.poll_frame().unwrap() {
                DecodePoll::Frame(frame) => break frame,
                DecodePoll::Pending => {
                    assert!(Instant::now() < deadline, "software frame did not arrive");
                    thread::sleep(Duration::from_millis(1));
                }
                other => panic!("expected a software frame, got {other:?}"),
            }
        };
        assert_eq!(frame.source_pts, 90_000_000);
        assert_eq!(frame.pts, Duration::from_millis(80));
        assert!(decoder.standby.is_some(), "next loop must be prepared");
        assert_eq!(decoder.spawned, 2, "one replacement and one standby");
        assert!(matches!(
            decoder.renderer_fallback,
            RendererFallback::Handled
        ));
        let status = decoder.backend_status().unwrap();
        assert_eq!(status.backend, VideoBackend::Software);
        assert_eq!(
            status.fallback_reason,
            Some(VideoFallbackReason::ImportFailure)
        );
        decoder
            .fall_back_to_cpu(VideoFallbackReason::ImportFailure, Bound::Unbounded, None)
            .unwrap();
        assert_eq!(decoder.spawned, 2);
        assert!(matches!(
            decoder.renderer_fallback,
            RendererFallback::Handled
        ));
        decoder.stop().unwrap();
    }

    fn decoder_with_reap_gate() -> (Decoder, u32, ReleaseGate) {
        let mut decoder = crate::tests::controlled("import time;time.sleep(30)");
        let gate = Arc::new(AtomicBool::new(false));
        let process = decoder
            .process
            .as_mut()
            .expect("controlled fixture owns actual Process");
        let pid = process.child.id();
        process.set_reap_gate_for_test(Arc::clone(&gate));
        (decoder, pid, ReleaseGate(gate))
    }

    #[cfg(target_os = "linux")]
    fn stop_gated_decoder(
        mut decoder: Decoder,
        started: mpsc::SyncSender<()>,
    ) -> Result<(), VideoError> {
        // Start the native retirement clock before timing the gate release.
        let process = decoder.process.as_mut().unwrap();
        assert!(!process.poll_stop()?, "closed gate must withhold reap");
        let _ = started.send(());
        decoder.stop()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn slow_decoder_reap_after_stop_timeout_is_confirmed_retirement() {
        let (decoder, pid, release) = decoder_with_reap_gate();
        let (started, stopping) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || stop_gated_decoder(decoder, started));

        stopping.recv_timeout(Duration::from_secs(2)).unwrap();
        thread::sleep(Duration::from_millis(700));
        drop(release);

        worker.join().unwrap().expect("slow reap was confirmed");
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn video_owner_stop_succeeds_when_decoder_reap_finishes_within_join_deadline() {
        let (decoder, pid, release) = decoder_with_reap_gate();
        let queue = Arc::new(Queue::default());
        let worker_queue = Arc::clone(&queue);
        let (started, stopping) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            while !worker_queue.cancelled() {
                thread::sleep(Duration::from_millis(1));
            }
            stop_gated_decoder(decoder, started)
        });
        let mut owner = super::retirement_tests::controlled(worker);
        owner.queue = queue;
        let releaser = thread::spawn(move || {
            stopping.recv_timeout(Duration::from_secs(2)).unwrap();
            // Let the native stop time out before the owner's join deadline.
            thread::sleep(Duration::from_millis(650));
            drop(release);
        });

        let stopped = owner.stop();
        releaser.join().unwrap();
        stopped.expect("slow reap completed within the owner's join deadline");
        assert!(!owner.retirement_pending());
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
        owner.stop().expect("confirmed reap left no cleanup fault");
    }

    fn gated_retirement(operational_error: bool) {
        let (mut decoder, pid, release) = decoder_with_reap_gate();
        let (done, result) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            let retired = if operational_error {
                // Exactly the failed-poll retirement path used by production poll_frame.
                decoder
                    .retire_failed_poll(Err(VideoError::Protocol("injected frame protocol")))
                    .map(|_| ())
            } else {
                decoder.stop()
            };
            let _ = done.send(retired.as_ref().err().map(ToString::to_string));
            retired
        });
        let mut owner = super::retirement_tests::controlled(worker);
        let first = owner.stop();
        let counted_while_gated = owner.retirement_pending();
        let unfinished_while_gated = owner
            .worker
            .as_ref()
            .is_some_and(|worker| !worker.is_finished());
        let native_present_while_gated = Path::new(&format!("/proc/{pid}")).exists();
        // Always release the real child before any assertion that could panic.
        drop(release);
        let terminal = result.recv_timeout(Duration::from_secs(2));
        let deadline = Instant::now() + Duration::from_secs(2);
        let late = loop {
            let late = owner.stop();
            if !owner.retirement_pending() {
                break late;
            }
            assert!(
                Instant::now() < deadline,
                "released owner not actually joined: {late:?}"
            );
            thread::yield_now();
        };
        assert!(
            matches!(&first, Err(VideoError::Cleanup(fault)) if fault.as_ref() == "joining video decoder deadline"),
            "first={first:?}"
        );
        assert!(
            counted_while_gated && unfinished_while_gated && native_present_while_gated,
            "ownership lost before reap: counted={counted_while_gated} worker_live={unfinished_while_gated} native={native_present_while_gated}"
        );
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "actual owned child not reaped"
        );
        let expected = operational_error.then_some("video frame protocol: injected frame protocol");
        assert_eq!(terminal.unwrap().as_deref(), expected);
        let first = first.unwrap_err().to_string();
        assert!(matches!(late, Err(VideoError::Cleanup(_))), "late={late:?}");
        assert_eq!(first, late.unwrap_err().to_string());
        assert!(!owner.retirement_pending());
        assert_eq!(owner.stop().unwrap_err().to_string(), first);
        assert_eq!(owner.restart().unwrap_err().to_string(), first);
        assert_eq!(owner.poll_frame().unwrap_err().to_string(), first);
    }

    #[test]
    fn video_quarantine_final_stop_keeps_child_and_worker_until_actual_reap_join() {
        gated_retirement(false);
    }
    #[test]
    fn video_quarantine_preserves_operational_error_and_owner_deadline() {
        gated_retirement(true);
    }
}

/// Loop boundaries under a slow decoder start (decision `video/stream-loop-with-spare-pass`), driven by a test clock.
#[cfg(test)]
mod loop_tests {
    use std::{
        fs,
        process::Command,
        sync::atomic::{AtomicU64, Ordering},
    };

    use super::*;

    /// Tagged BT.709 H.264 with B-frames, so the NV12 route and reordering both run.
    fn clip(dir: &std::path::Path, seconds: &str) -> std::path::PathBuf {
        let path = dir.join("clip.mp4");
        let status = Command::new("/usr/bin/ffmpeg")
            .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i"])
            .arg(format!("testsrc=size=64x64:rate=20:duration={seconds}"))
            .args([
                "-c:v",
                "libx264",
                "-bf",
                "2",
                "-pix_fmt",
                "yuv420p",
                // FFmpeg 9 output colour options do not tag lavfi frames; tag them in the graph.
                "-vf",
                "setparams=range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
                "-chroma_sample_location",
                "left",
                "-threads",
                "1",
                "-y",
            ])
            .arg(&path)
            .status()
            .expect("ffmpeg fixture");
        assert!(status.success());
        path
    }

    /// One presented frame: loop-relative PTS, source PTS and a pixel checksum.
    type Shown = (Duration, i64, u64);

    fn shown(event: &DecodePoll) -> Shown {
        let (pts, source, bytes): (Duration, i64, &[u8]) = match event {
            DecodePoll::Frame(frame) => (frame.pts, frame.source_pts, &frame.rgba),
            DecodePoll::Yuv420Frame(frame) => (frame.pts, frame.source_pts, &frame.bytes),
            DecodePoll::DmabufFrame(_) => panic!("CPU test received dmabuf"),
            _ => unreachable!("only frames are presented"),
        };
        let checksum = bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
        });
        (pts, source, checksum)
    }

    /// The presenter of `wlr-app` (`VideoPlayback`/`Schedule`) on a test clock in
    /// milliseconds: a frame is shown on the first tick at or after its due time,
    /// and at the end of a loop the decoder restarts and the next loop's origin
    /// is the previous loop's end. While a worker withholds its output (its start
    /// delay), the tick ends without the frame; otherwise the test waits for real
    /// decoding with the clock stopped, so machine speed never shows as lateness.
    struct Presenter {
        clock: Arc<AtomicU64>,
        origin: Duration,
        end: Option<Duration>,
        eof: bool,
        future: Option<DecodePoll>,
        loops: Vec<Vec<Shown>>,
        /// Per loop, the worst delay of a shown frame behind its due time.
        late: Vec<Duration>,
    }
    impl Presenter {
        fn new(clock: Arc<AtomicU64>) -> Self {
            Self {
                clock,
                origin: Duration::ZERO,
                end: None,
                eof: false,
                future: None,
                loops: vec![Vec::new()],
                late: vec![Duration::ZERO],
            }
        }
        fn now(&self) -> Duration {
            Duration::from_millis(self.clock.load(Ordering::Acquire))
        }
        /// Start a new loop record (a restart or a seek).
        fn next_loop(&mut self) {
            self.loops.push(Vec::new());
            self.late.push(Duration::ZERO);
        }
        fn tick(&mut self, decoder: &mut VideoDecoder) {
            let now = self.now();
            loop {
                if self.eof && self.end.is_some_and(|end| now >= self.origin + end) {
                    self.origin += self.end.take().expect("checked end");
                    self.eof = false;
                    decoder.restart().unwrap();
                    self.next_loop();
                }
                let event = match self.future.take() {
                    Some(event) => event,
                    None if self.eof => return,
                    None => {
                        let deadline = Instant::now() + Duration::from_secs(5);
                        let event = loop {
                            match decoder.poll_frame().unwrap() {
                                DecodePoll::Pending if decoder.withheld() => return,
                                DecodePoll::Pending => {
                                    assert!(Instant::now() < deadline, "decoder stalled");
                                    thread::sleep(Duration::from_millis(1));
                                }
                                DecodePoll::Eof => break None,
                                event => break Some(event),
                            }
                        };
                        let Some(event) = event else {
                            self.eof = true;
                            continue;
                        };
                        let (pts, duration) = match &event {
                            DecodePoll::Frame(frame) => (frame.pts, frame.duration),
                            DecodePoll::Yuv420Frame(frame) => (frame.pts, frame.duration),
                            DecodePoll::DmabufFrame(frame) => (frame.pts, frame.duration),
                            _ => unreachable!("only frames are kept"),
                        };
                        self.end = Some(pts + duration);
                        event
                    }
                };
                let frame = shown(&event);
                let due = self.origin + frame.0;
                if due > now {
                    self.future = Some(event);
                    return;
                }
                let late = self.late.last_mut().expect("a loop");
                *late = (*late).max(now - due);
                self.loops.last_mut().expect("a loop").push(frame);
            }
        }
    }

    fn fixture(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("wlr-video-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Every worker the decoder starts after open withholds its frames for half a
    /// loop of the test clock. A boundary that only then starts its decoder holds
    /// the last frame for that half loop; a standby or looping pass started
    /// earlier has nothing left to wait for when the boundary comes.
    fn boundaries_have_no_freeze(output: VideoOutput) {
        let dir = fixture(&format!("loop-seamless-{output:?}"));
        let path = clip(&dir, "1");
        let mut decoder = VideoDecoder::open_with_output(
            File::open(&path).unwrap(),
            VideoDecodePolicy::Software,
            output,
        )
        .unwrap();
        let clock = Arc::new(AtomicU64::new(0));
        decoder.delay_starts(Arc::clone(&clock), 500);
        let mut presenter = Presenter::new(Arc::clone(&clock));
        while presenter.loops.len() <= 6 {
            presenter.tick(&mut decoder);
            clock.fetch_add(10, Ordering::AcqRel);
            assert!(clock.load(Ordering::Acquire) < 20_000, "presentation stuck");
        }
        for (index, late) in presenter.late[..6].iter().enumerate() {
            assert!(
                *late < Duration::from_millis(10),
                "loop {index}: a frame was shown {late:?} after its due time"
            );
        }
        let first = &presenter.loops[0];
        assert_eq!(first.len(), 20, "the first loop has every frame");
        for (index, shown) in presenter.loops[1..6].iter().enumerate() {
            assert_eq!(shown, first, "loop {} differs from the first", index + 1);
        }
        // Open, then a plain standby (no period yet) and a looping one: no later
        // boundary starts a process.
        assert_eq!(decoder.spawned, 2, "workers started after open");
        assert!(decoder.looping, "the looping pass took over");
        decoder.stop().unwrap();
        assert!(!decoder.retirement_pending());
        fs::remove_dir_all(dir).unwrap();
    }

    /// The standby of a pass starts its lead of wall time before the end: at
    /// 4x a 6 s clip is 1.5 s of wall time, shorter than the 2 s lead, so the
    /// standby starts at once; at 1x it waits until 2 s before the end.
    #[test]
    fn standby_lead_covers_the_same_wall_time_at_a_higher_rate() {
        assert_eq!(standby_lead(400), Duration::from_secs(8));
        assert_eq!(standby_lead(150), Duration::from_secs(3));
        assert_eq!(standby_lead(100), STANDBY_LEAD);
        assert_eq!(standby_lead(25), STANDBY_LEAD, "never below the wall lead");

        let dir = fixture("standby-rate");
        let path = clip(&dir, "6");
        for (hundredths, started) in [(100, false), (400, true)] {
            let mut decoder = VideoDecoder::open(File::open(&path).unwrap()).unwrap();
            decoder.set_playback_rate(hundredths);
            // The first frames decode the start of the clip, far from its end.
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut frames = 0;
            while frames < 3 {
                match decoder.poll_frame().unwrap() {
                    DecodePoll::Frame(_) | DecodePoll::Yuv420Frame(_) => frames += 1,
                    DecodePoll::DmabufFrame(_) => panic!("CPU test received dmabuf"),
                    DecodePoll::Pending => {
                        assert!(Instant::now() < deadline, "decoder stalled");
                        thread::sleep(Duration::from_millis(1));
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
            assert_eq!(
                decoder.standby.is_some(),
                started,
                "standby at rate {hundredths} after {:?} decoded",
                decoder.decoded_end
            );
            decoder.stop().unwrap();
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn loop_boundaries_never_hold_the_last_frame_for_a_slow_decoder_start() {
        boundaries_have_no_freeze(VideoOutput::RgbaSrgb);
    }

    #[test]
    fn nv12_loop_boundaries_never_hold_the_last_frame_for_a_slow_decoder_start() {
        boundaries_have_no_freeze(VideoOutput::Yuv420 { p010: false });
    }

    /// A seek keeps the standby or starts one, so the boundary after it is seamless
    /// too, and a looping pass replaced by the seek comes back at the next boundary.
    #[test]
    fn a_seek_keeps_the_next_boundary_seamless() {
        let dir = fixture("loop-seek");
        let path = clip(&dir, "1");
        let mut decoder = VideoDecoder::open(File::open(&path).unwrap()).unwrap();
        let clock = Arc::new(AtomicU64::new(0));
        decoder.delay_starts(Arc::clone(&clock), 500);
        let mut presenter = Presenter::new(Arc::clone(&clock));
        while presenter.loops.len() <= 3 {
            presenter.tick(&mut decoder);
            clock.fetch_add(10, Ordering::AcqRel);
        }
        assert!(decoder.looping);
        let first = presenter.loops[0].clone();
        // Seek to the source frame at 500 ms and show it from now on. The seek
        // pass itself starts withheld; the boundaries after it must not wait.
        let origin = decoder.info().source_start_ns.unwrap_or(0);
        decoder.seek_to_source(origin + 500_000_000).unwrap();
        presenter.origin = presenter.now();
        presenter.end = None;
        presenter.eof = false;
        presenter.future = None;
        presenter.next_loop();
        let seek_loop = presenter.loops.len() - 1;
        while presenter.loops.len() <= seek_loop + 3 {
            presenter.tick(&mut decoder);
            clock.fetch_add(10, Ordering::AcqRel);
            assert!(clock.load(Ordering::Acquire) < 20_000, "presentation stuck");
        }
        assert_eq!(
            presenter.loops[seek_loop].first().map(|shown| shown.1),
            first.get(10).map(|shown| shown.1),
            "the seek pass starts at the target"
        );
        for loop_index in seek_loop + 1..seek_loop + 3 {
            assert_eq!(presenter.loops[loop_index], first);
            assert!(
                presenter.late[loop_index] < Duration::from_millis(10),
                "loop {loop_index} after the seek waited {:?}",
                presenter.late[loop_index]
            );
        }
        assert!(decoder.looping, "looping resumed after the seek");
        decoder.stop().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }
}
