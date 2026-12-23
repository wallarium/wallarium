//! Bounded local-video decoding with explicit presentation timestamps and lifecycle.

mod audio;
mod buffer;
// `independent` is called only by Unix spawning (process.rs).
#[cfg_attr(not(unix), allow(dead_code))]
mod ffmpeg_input;
mod frame;
mod framecrc;
mod geometry;
pub mod hw;
#[cfg(test)]
mod loop_corpus;
mod prepare;
mod probe;
// Off Unix spawning refuses, so the pipe owner below is never constructed there.
#[cfg_attr(not(unix), allow(dead_code))]
mod process;
mod recovery;
mod session;
mod session_tempo;
mod sound;
mod sound_playlist;
mod tools;
// Readiness accounting follows the Unix `poll` in `wait_pipes`.
#[cfg_attr(not(unix), allow(dead_code))]
mod transport_trace;
mod worker;

use std::{
    fs::File,
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
};

#[cfg(feature = "test-support")]
pub use audio::AudioTestFault;
pub use audio::{
    AudioBlock, AudioDecoder, AudioInfo, AudioPoll, AudioSource, LOOP_STANDBY_LEAD_FRAMES,
    loop_standby_due,
};
pub use buffer::FrameBuffer;
use buffer::FramePool;
use frame::DecodeOutput;
pub use frame::{
    DmabufPlane, MediaFrame, VideoDmabufFrame, VideoOutput, VideoYuv420Frame, Yuv420Format,
};
use framecrc::FrameCrc;
pub use hw::path::{CpuReason, DecodePath, HwdecEnvironment, HwdecSetting};
pub use prepare::{PrepareCancel, PrepareStage};
pub use probe::{
    HdrYuvColor, ResolvedYuvColor, SdrYuvColor, VideoAlphaMode, VideoInfo, VideoMetadata,
    YuvMatrix, YuvPrimaries, YuvRange, YuvTransfer, inspect_metadata,
};
use process::{Process, read_available};
pub use recovery::AudioRecoverySnapshot;
#[cfg(feature = "test-support")]
pub use session::RecoverySubmitSnapshot;
pub use session::{PreparedVideoAudio, VideoAudioError, VideoAudioOpen, VideoAudioSession};
pub use sound::{
    PreparedSceneSound, SCENE_SOURCE_STALL_BOUND, ScenePcmBlock, ScenePcmPoll, SceneSoundError,
    SceneSoundInput, SceneSoundPrepareFailure, SceneSoundProducer, SceneSoundProducerCancel,
    SceneSoundSession, SceneSoundSnapshot,
};
pub use sound_playlist::RandomTrack;
#[cfg(feature = "test-support")]
pub use tools::{trusted_ffmpeg, trusted_ffprobe};
pub use tools::{use_hwdec_helper, use_vaapi_render_node, vaapi_render_node};
pub use worker::{
    VideoBackend, VideoBackendStatus, VideoDecodePolicy, VideoDecoder, VideoFallbackReason,
};

// Under swap and I/O pressure a live CPU decoder can go more than five seconds
// between frames. Thirty seconds is six times that limit and gives it time to
// recover. Later CPU passes have no preparation deadline and rely on this
// watchdog to retire a hung decoder after half a minute.
const FRAME_STALL_WATCHDOG: Duration = Duration::from_secs(30);

// After the zero-copy helper has published frames, a timeout triggers a CPU
// fallback in `run_owned_decode`. Five seconds limits the freeze before recovery.
const HELPER_FRAME_STALL_LIMIT: Duration = Duration::from_secs(5);

/// Input, protocol, timeout and backend failures; failed decoders stop producing frames.
#[derive(Debug, thiserror::Error)]
pub enum VideoError {
    /// Explicit cancellation of a shared CPU-only preparation.
    #[error("media preparation cancelled")]
    Cancelled,
    /// Ownership/retirement failure: terminal faults remain sticky, while a session
    /// treats every cleanup failure as fatal even when explicit owner cleanup can retry.
    #[error("video cleanup: {0}")]
    Cleanup(std::sync::Arc<str>),
    /// Local filesystem or subprocess operation failed.
    #[error("video I/O: {0}")]
    Io(#[from] std::io::Error),
    /// Trusted probe returned malformed JSON.
    #[error("video probe JSON: {0}")]
    Json(#[from] serde_json::Error),
    /// Input exceeds the bounded initial profile.
    #[error("video limit exceeded: {0}")]
    Limit(&'static str),
    /// A required capability has not been implemented.
    #[error("unsupported video capability: {0}")]
    Unsupported(&'static str),
    /// Raw pixels and packet metadata disagree.
    #[error("video frame protocol: {0}")]
    Protocol(&'static str),
    /// Decoder or teardown failed to make progress within its deadline.
    #[error("video timeout: {0}")]
    Timeout(&'static str),
    /// ffprobe refused the file; what it said about it, in one line.
    #[error("the media file cannot be read: {0}")]
    Unreadable(Box<str>),
    /// FFmpeg opened the file and failed to decode it; what it said, in one line.
    #[error("the media file cannot be decoded: {0}")]
    Undecodable(Box<str>),
    /// FFmpeg tool or hardware decode helper exited unsuccessfully.
    #[error("video backend {0} failed (exit {1:?})")]
    Backend(&'static str, Option<i32>),
}

/// Owned top-left RGBA8 pixels encoded in sRGB after SDR color conversion.
#[derive(Debug)]
pub struct VideoFrame {
    /// Alpha association; Straight RGB is never decoder-premultiplied.
    pub alpha: VideoAlphaMode,
    /// Tightly packed pixels, retained independently of decoder lifetime.
    /// Dropping the frame recycles the storage into its decoder.
    pub rgba: FrameBuffer,
    /// Width in square pixels.
    pub width: u32,
    /// Height in square pixels.
    pub height: u32,
    /// Byte distance between rows, exactly width times four.
    pub stride: usize,
    /// Presentation time relative to the first decoded frame of this loop.
    pub pts: Duration,
    /// Actual source presentation timestamp in signed nanoseconds.
    pub source_pts: i64,
    /// Output-frame duration in the encoder timebase (filter timebase after deinterlacing).
    pub duration: Duration,
}

/// Nonblocking producer state; EOF is stable until explicit restart.
#[derive(Debug)]
pub enum DecodePoll {
    /// No complete frame is currently available; host should wait until its next tick.
    Pending,
    /// Next frame in source presentation order.
    Frame(VideoFrame),
    /// Explicit opt-in unconverted NV12/P010 frame; never packed sRGB pixels.
    Yuv420Frame(VideoYuv420Frame),
    /// Explicit opt-in VA-API NV12/P010 frame backed by dmabuf objects.
    DmabufFrame(VideoDmabufFrame),
    /// Decoder completed or was explicitly stopped.
    Eof,
}

/// Exact length of one source loop in the decoder's output timebase.
///
/// Learned from a clean pass that decoded the whole source from its first frame:
/// the end of its last frame minus the start of its first. FFmpeg's `-stream_loop`
/// shifts each repetition by the same amount, so a looping pass maps its frames
/// back onto the first loop with it (decision `video/stream-loop-with-spare-pass`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LoopPeriod {
    ticks: i64,
    timebase: (u64, u64),
}

/// Owns one native decoder process and one partial frame, without GPU or audio state.
#[derive(Debug)]
struct Decoder {
    input: File,
    info: VideoInfo,
    output: DecodeOutput,
    process: Option<Process>,
    seek: Option<i64>,
    metadata: FrameCrc,
    /// Partial frame storage; empty until the next frame starts arriving.
    pixels: Vec<u8>,
    pool: Arc<FramePool>,
    filled: usize,
    /// Frames published by this process, for sampled 4:2:0 payload verification.
    published: u64,
    first_pts: Option<i64>,
    last_pts: Option<Duration>,
    stdout_eof: bool,
    stderr_eof: bool,
    pending_since: Option<Instant>,
    transport: Option<transport_trace::Counters>,
    /// The process repeats the source (`-stream_loop -1`); frames are mapped back
    /// onto the first loop with this period.
    looping: Option<LoopPeriod>,
    /// Loop index of the latest published frame of a looping process.
    cycle: i64,
    /// The latest published frame starts a new loop.
    wrapped: bool,
    /// A looping process disagreed with its period; it ended at the last loop
    /// boundary instead of publishing a frame at the wrong time.
    loop_broken: bool,
    /// Latest frame end in output ticks, for the period of a from-start pass.
    end_ticks: Option<i64>,
    /// The process is the VA-API helper: stdout carries frame records with
    /// dmabufs instead of pixels (decision `video/vaapi-decode`).
    hw: Option<HwLink>,
    /// Ticks of the latest frame relative to the first, before loop mapping.
    #[cfg(test)]
    raw_ticks: i64,
}

/// The owner's state of a running VA-API helper.
#[derive(Debug)]
struct HwLink {
    #[cfg(target_os = "linux")]
    held_frames: HeldFrameLimit,
    /// Descriptors attached to the first byte of the record being assembled.
    #[cfg(target_os = "linux")]
    record_fds: Vec<std::os::fd::OwnedFd>,
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone)]
struct HeldFrameLimit {
    max_held: usize,
    /// Releases of published frames, on the helper's socket.
    release: Arc<hw::release::ReleaseLink>,
}

#[cfg(target_os = "linux")]
impl HeldFrameLimit {
    fn reached(&self) -> bool {
        self.release.outstanding() >= self.max_held
    }
}

#[cfg(target_os = "linux")]
impl HwLink {
    fn new(socket: &process::StdoutPipe, max_held: usize) -> std::io::Result<Self> {
        Ok(Self {
            held_frames: HeldFrameLimit {
                max_held,
                release: hw::release::ReleaseLink::new(socket.try_clone()?),
            },
            record_fds: Vec::new(),
        })
    }

    fn recv(
        &mut self,
        socket: &process::StdoutPipe,
        record: &mut [u8],
        filled: usize,
    ) -> Result<Option<usize>, VideoError> {
        use hw::protocol::MAX_OBJECTS;
        use rustix::net::{
            RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, recvmsg,
        };

        // A stream recvmsg can return plain bytes followed by bytes carrying SCM_RIGHTS.
        // Read the first byte alone to verify where the descriptors arrived. Subsequent
        // reads stop at this record's end, before the next record's first byte.
        let end = if filled == 0 { 1 } else { record.len() };
        let mut space =
            [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_OBJECTS))];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        let received = match recvmsg(
            socket,
            &mut [std::io::IoSliceMut::new(&mut record[filled..end])],
            &mut control,
            RecvFlags::CMSG_CLOEXEC | RecvFlags::DONTWAIT,
        ) {
            Ok(received) => received,
            Err(rustix::io::Errno::AGAIN | rustix::io::Errno::INTR) => return Ok(None),
            // Linux can report ECONNRESET when the helper closes with unread
            // frame releases in its socket receive buffer.
            Err(rustix::io::Errno::CONNRESET) => return Ok(Some(0)),
            Err(error) => return Err(std::io::Error::from(error).into()),
        };
        // The ancillary buffer closes any descriptors left in it on error.
        if received.flags.contains(ReturnFlags::CTRUNC) {
            self.record_fds.clear();
            return Err(VideoError::Protocol("truncated hardware frame descriptors"));
        }
        for message in control.drain() {
            if let RecvAncillaryMessage::ScmRights(fds) = message {
                if filled != 0 {
                    self.record_fds.clear();
                    return Err(VideoError::Protocol(
                        "hardware frame descriptors must accompany the first byte",
                    ));
                }
                if self.record_fds.len() + fds.len() > MAX_OBJECTS {
                    self.record_fds.clear();
                    return Err(VideoError::Protocol("too many hardware frame descriptors"));
                }
                self.record_fds.extend(fds);
            }
        }
        Ok(Some(received.bytes))
    }
}

impl Decoder {
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn with_output(
        input: File,
        info: VideoInfo,
        seek: Option<i64>,
        hardware: bool,
        zero_copy: bool,
        output: DecodeOutput,
        pool: Arc<FramePool>,
        looping: Option<LoopPeriod>,
    ) -> Result<Self, VideoError> {
        let (_, max_held) =
            worker::queue_limits(info.width, info.height, hardware && zero_copy, None);
        Self::start_with_output(input, info, seek, hardware, max_held, output, pool, looping)
    }

    /// Probe and start a trusted system decoder for one securely opened local file.
    ///
    /// The caller opens within its asset boundary (for example openat2 BENEATH and
    /// NO_SYMLINKS). Each spawn gets its own description of the retained file as stdin
    /// (`ffmpeg_input::independent`); FFmpeg opens only the fixed per-OS stdin path
    /// (`ffmpeg_input::stdin_path`), preserving seekability without reopening a wallpaper path.
    /// Probing ends by the limits of [`crate::PrepareCancel`]. Decode uses nonblocking pipes; call [`Self::stop`]
    /// before dropping an active decoder to ensure bounded child reaping.
    ///
    /// # Errors
    /// Returns errors for unavailable tools, invalid media, limits and unsupported SDR semantics.
    /// `pool` is the owner's recycled frame storage, shared across restarts.
    /// A `max_held` limit selects the VA-API helper, which delivers frames as dmabufs.
    #[allow(clippy::too_many_arguments)]
    fn start_with_output(
        input: File,
        info: VideoInfo,
        seek: Option<i64>,
        hardware: bool,
        max_held: Option<usize>,
        output: DecodeOutput,
        pool: Arc<FramePool>,
        looping: Option<LoopPeriod>,
    ) -> Result<Self, VideoError> {
        let mut decoder = Self {
            output,
            input,
            info,
            process: None,
            seek,
            metadata: FrameCrc::default(),
            pixels: Vec::new(),
            pool,
            filled: 0,
            published: 0,
            first_pts: None,
            last_pts: None,
            stdout_eof: false,
            stderr_eof: false,
            pending_since: None,
            transport: None,
            looping,
            cycle: 0,
            wrapped: false,
            loop_broken: false,
            end_ticks: None,
            hw: None,
            #[cfg(test)]
            raw_ticks: 0,
        };
        decoder.start(hardware, max_held)?;
        Ok(decoder)
    }

    /// Metadata includes explicit assumptions for incompletely tagged SDR sources.
    fn frame_bytes(&self) -> usize {
        if self.hw.is_some() {
            return hw::protocol::RECORD_BYTES;
        }
        match self.output {
            DecodeOutput::Rgba => self.info.width as usize * self.info.height as usize * 4,
            DecodeOutput::Yuv420 { format, .. } => format
                .frame_bytes(self.info.width, self.info.height)
                .expect("probe validated the 4:2:0 extent"),
        }
    }

    fn build_command(
        info: &VideoInfo,
        seek: Option<i64>,
        output: DecodeOutput,
        hardware: bool,
        looping: bool,
    ) -> Result<Command, VideoError> {
        let mut command = Command::new(tools::ffmpeg()?);
        command.args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-xerror",
            "-max_alloc",
            "67108864",
            "-max_pixels",
            "8388608",
            "-threads",
            "1",
            "-filter_threads",
            "1",
            "-probesize",
            "8388608",
            "-analyzeduration",
            "2000000",
            "-protocol_whitelist",
            "file,pipe",
            "-format_whitelist",
            probe::FORMATS,
            "-copyts",
            "-noautorotate",
        ]);
        let mut positive_input_seek = false;
        if let Some(pts) = seek {
            let preroll = (i128::from(pts)
                - i128::from(info.source_start_ns.unwrap_or(0).max(0))
                - 2_000_000_000)
                .max(0);
            // Input seeking to zero is not the same demux operation as reading
            // from the beginning (notably for WebM BlockAdditional alpha). Keep
            // the absolute trim below, but avoid an unnecessary native seek.
            if preroll > 0 {
                command.args(["-ss", &format!("{:.9}", preroll as f64 / 1e9)]);
                positive_input_seek = true;
            }
        }
        let filter = match output {
            DecodeOutput::Rgba => info.decode_filter(seek)?,
            DecodeOutput::Yuv420 { format, .. } => {
                let format = format.ffmpeg_name();
                seek.map(|pts| format!("trim=start={:.9},format={format}", pts as f64 / 1e9))
                    .unwrap_or_else(|| format!("format={format}"))
            }
        };
        let filter = if hardware {
            let mut device = std::ffi::OsString::from("vaapi=wehw:");
            device.push(tools::vaapi_node()?);
            command.arg("-init_hw_device").arg(device).args([
                "-hwaccel",
                "vaapi",
                "-hwaccel_device",
                "wehw",
                "-hwaccel_output_format",
                "vaapi",
            ]);
            match output {
                DecodeOutput::Rgba => format!("hwdownload,format=nv12,format=yuv420p,{filter}"),
                DecodeOutput::Yuv420 { .. } => format!("hwdownload,{filter}"),
            }
        } else {
            filter
        };
        info.configure_input_decoder(&mut command);
        if positive_input_seek && info.libvpx_alpha_decoder().is_some() {
            // Our absolute trim already selects the exact source PTS. FFmpeg's
            // additional accurate-seek input trim breaks alpha-plane negotiation
            // on this path; retain demux seeking and omit only that extra trim.
            command.arg("-noaccurate_seek");
        }
        if looping {
            // Repeat inside the process: no cold start at a loop boundary. Only a
            // pass from the first frame loops; an input seek would shift FFmpeg's
            // loop offset (it measures from the first packet after the seek).
            debug_assert!(seek.is_none(), "a looping pass starts at the first frame");
            command.args(["-stream_loop", "-1"]);
        }
        command.args(["-i", ffmpeg_input::stdin_path()?]).args([
            "-map",
            "0:v:0",
            "-an",
            "-sn",
            "-dn",
            "-vf",
            &filter,
            "-c:v",
            "rawvideo",
            "-threads",
            "1",
            "-fps_mode",
            "passthrough",
            "-enc_time_base",
            info.encoder_time_base(),
        ]);
        Ok(command)
    }

    /// The VA-API helper of this pass: the program the process named, its
    /// render node, frame limit, seek target and loop period in stream ticks.
    fn helper_command(
        seek: Option<i64>,
        looping: Option<LoopPeriod>,
        max_held: usize,
    ) -> Result<Command, VideoError> {
        let program = tools::hwdec_helper().ok_or(VideoError::Unsupported(
            "hardware decode helper not named by this process",
        ))?;
        let mut command = Command::new(program);
        command.args(
            hw::protocol::Arguments {
                node: tools::vaapi_node()?.to_path_buf(),
                interfaces: tools::decode_interfaces()?,
                max_held,
                seek_ns: seek,
                loop_ticks: looping.map(|period| period.ticks),
            }
            .to_args(),
        );
        // NVIDIA's VA-API driver decodes through CUDA, which otherwise keeps the
        // GPU at its highest clocks while a decoder is open.
        command.env("CUDA_DISABLE_PERF_BOOST", "1");
        Ok(command)
    }

    fn start(&mut self, hardware: bool, max_held: Option<usize>) -> Result<(), VideoError> {
        let process = if let Some(max_held) = max_held {
            if !cfg!(target_os = "linux") {
                return Err(VideoError::Unsupported("VA-API decode helper on this OS"));
            }
            let mut command = Self::helper_command(self.seek, self.looping, max_held)?;
            Process::spawn(&mut command, &self.input)?
        } else {
            let command = Self::build_command(
                &self.info,
                self.seek,
                self.output,
                hardware,
                self.looping.is_some(),
            )?;
            Process::spawn_ffmpeg(command, "rawvideo", &self.input)?
        };
        self.recycle_partial();
        self.hw = None;
        #[cfg(target_os = "linux")]
        if let Some(max_held) = max_held {
            match HwLink::new(&process.stdout, max_held) {
                Ok(link) => self.hw = Some(link),
                Err(error) => {
                    self.process = Some(process);
                    self.stop()?;
                    return Err(error.into());
                }
            }
        }
        self.process = Some(process);
        self.metadata = FrameCrc::default();
        self.filled = 0;
        self.published = 0;
        self.first_pts = None;
        self.last_pts = None;
        self.stdout_eof = false;
        self.stderr_eof = false;
        self.pending_since = Some(Instant::now());
        self.cycle = 0;
        self.wrapped = false;
        self.loop_broken = false;
        self.end_ticks = None;
        Ok(())
    }

    /// The loop length this clean pass measured: it started at the first frame,
    /// did not loop itself and reached EOF.
    fn measured_period(&self) -> Option<LoopPeriod> {
        if self.seek.is_some() || self.looping.is_some() || self.process.is_some() {
            return None;
        }
        // FFmpeg shifts a repeat by the end of the last packet. When a packet of
        // the header count decodes to no frame (corpus 827148653: the last one),
        // the decoded loop is shorter than that shift: no loop in process then,
        // the source keeps a standby pass at every boundary.
        if self
            .info
            .packets
            .is_some_and(|packets| packets != self.published)
        {
            return None;
        }
        let ticks = self.end_ticks?.checked_sub(self.first_pts?)?;
        Some(LoopPeriod {
            ticks: (ticks > 0).then_some(ticks)?,
            timebase: self.metadata.timebase()?,
        })
    }

    /// True once per published frame that starts a new loop of a looping process.
    fn take_wrap(&mut self) -> bool {
        std::mem::take(&mut self.wrapped)
    }

    /// Map a looping process's ticks (relative to its first frame) onto the first
    /// loop: the offset to subtract, or None when the stream disagrees with the
    /// period. A new loop must begin exactly one period after the previous one.
    fn unwrap_loop(&mut self, period: LoopPeriod, ticks: i64) -> Option<i64> {
        if self.metadata.timebase() != Some(period.timebase) {
            return None;
        }
        let cycle = ticks.div_euclid(period.ticks);
        if cycle != self.cycle {
            let start = cycle.checked_mul(period.ticks)?;
            if cycle != self.cycle + 1 || ticks != start {
                return None;
            }
            self.cycle = cycle;
            self.last_pts = None;
            self.wrapped = true;
        }
        self.cycle.checked_mul(period.ticks)
    }

    /// End a looping process at the last good boundary. The frame that disagreed
    /// is dropped unpublished; the owner learns of it from `loop_broken`.
    fn break_loop(&mut self) -> Result<DecodePoll, VideoError> {
        self.loop_broken = true;
        self.stop()?;
        Ok(DecodePoll::Eof)
    }

    /// Read a bounded amount of available output without waiting for a frame.
    ///
    /// Backpressure bounds read-ahead. The stall watchdog runs while waiting for
    /// a frame. After the decoder's stall limit, a poll fails and stops the child.
    ///
    /// # Errors
    /// Returns runtime decode, protocol, missing timestamp, changed extent or timeout errors.
    pub fn poll_frame(&mut self) -> Result<DecodePoll, VideoError> {
        let before = self.transport.as_ref().map(|stats| {
            (
                stats.stdout_bytes,
                stats.stderr_bytes,
                self.stdout_eof,
                self.stderr_eof,
            )
        });
        let result = self.poll_inner();
        if let (Some(before), Some(stats)) = (before, self.transport.as_mut()) {
            let progress = before
                != (
                    stats.stdout_bytes,
                    stats.stderr_bytes,
                    self.stdout_eof,
                    self.stderr_eof,
                );
            stats.outcome(&result, progress);
        }
        self.retire_failed_poll(result)
    }

    fn retire_failed_poll(
        &mut self,
        result: Result<DecodePoll, VideoError>,
    ) -> Result<DecodePoll, VideoError> {
        match result {
            Err(primary) => match self.stop() {
                Ok(()) => Err(primary),
                Err(cleanup) => Err(VideoError::Cleanup(
                    format!("{primary}; retirement failed: {cleanup}").into(),
                )),
            },
            other => other,
        }
    }

    fn poll_inner(&mut self) -> Result<DecodePoll, VideoError> {
        let size = self.frame_bytes();
        let Some(process) = self.process.as_mut() else {
            return Ok(DecodePoll::Eof);
        };
        if self.hw.is_some() {
            self.pixels.resize(size, 0);
        } else if self.pixels.len() != size {
            // Acquired lazily, after the previous frame was delivered: the consumer
            // has had the longest possible time to return storage to the pool.
            self.pixels = self.pool.take(size);
        }
        // Limit both bytes/read calls and wall time; pipes apply backpressure between host ticks.
        let tick_deadline = Instant::now() + Duration::from_millis(2);
        for _ in 0..256 {
            let mut progressed = false;
            if !self.stdout_eof && self.filled < size {
                let end = (self.filled + 256 * 1024).min(size);
                if let Some(stats) = self.transport.as_mut() {
                    stats.attempt(true);
                }
                #[cfg(target_os = "linux")]
                let read = match self.hw.as_mut() {
                    Some(link) => link.recv(&process.stdout, &mut self.pixels, self.filled),
                    None => read_available(&mut process.stdout, &mut self.pixels[self.filled..end]),
                };
                #[cfg(not(target_os = "linux"))]
                let read = read_available(&mut process.stdout, &mut self.pixels[self.filled..end]);
                if let Some(count) = read? {
                    if let Some(stats) = self.transport.as_mut() {
                        stats.read(true, count);
                    }
                    self.stdout_eof |= count == 0;
                    self.filled += count;
                    progressed |= count != 0;
                }
            }
            let mut text = [0; 512];
            if !self.stderr_eof && !self.metadata.has_packet() {
                if let Some(stats) = self.transport.as_mut() {
                    stats.attempt(false);
                }
                if let Some(count) = read_available(&mut process.stderr, &mut text)? {
                    if let Some(stats) = self.transport.as_mut() {
                        stats.read(false, count);
                    }
                    self.stderr_eof |= count == 0;
                    progressed |= count != 0;
                    self.metadata
                        .push(&text[..count], self.info.width, self.info.height, size)?;
                }
            }
            if self.filled == size
                && let Some(packet) = self.metadata.pop()
            {
                if self.hw.is_none()
                    && matches!(self.output, DecodeOutput::Yuv420 { .. })
                    && frame::verify_payload(self.published)
                    && packet.checksum != Some(frame::payload_adler32(&self.pixels))
                {
                    return Err(VideoError::Protocol("YUV 4:2:0 framecrc checksum mismatch"));
                }
                #[cfg(target_os = "linux")]
                let hw_record = if let Some(link) = self.hw.as_mut() {
                    if packet.checksum != Some(frame::payload_adler32(&self.pixels)) {
                        return Err(VideoError::Protocol("hardware framecrc checksum mismatch"));
                    }
                    let DecodeOutput::Yuv420 { format, color } = self.output else {
                        return Err(VideoError::Protocol(
                            "hardware frame outside the 4:2:0 output",
                        ));
                    };
                    let record = hw::protocol::Record::decode(
                        &self.pixels,
                        self.info.width,
                        self.info.height,
                        format,
                    )?;
                    let objects = std::mem::take(&mut link.record_fds);
                    if objects.len() != usize::from(record.objects) {
                        return Err(VideoError::Protocol(
                            "hardware frame descriptor count mismatch",
                        ));
                    }
                    Some((record, color, objects))
                } else {
                    None
                };
                let first_pts = *self.first_pts.get_or_insert(packet.pts);
                let mut ticks = packet
                    .pts
                    .checked_sub(first_pts)
                    .ok_or(VideoError::Limit("relative PTS"))?;
                let mut source_ticks = packet.pts;
                #[cfg(test)]
                {
                    self.raw_ticks = ticks;
                }
                if let Some(period) = self.looping {
                    let Some(offset) = self.unwrap_loop(period, ticks) else {
                        return self.break_loop();
                    };
                    ticks -= offset;
                    source_ticks -= offset;
                } else {
                    let end = packet
                        .pts
                        .checked_add(packet.duration)
                        .ok_or(VideoError::Limit("video end timestamp"))?;
                    self.end_ticks = Some(self.end_ticks.map_or(end, |last| last.max(end)));
                }
                let pts = self.metadata.time(ticks)?;
                if self.last_pts.is_some_and(|last| pts <= last) {
                    if self.looping.is_some() {
                        return self.break_loop();
                    }
                    return Err(VideoError::Protocol("non-increasing video PTS"));
                }
                let duration = self.metadata.time(packet.duration)?;
                if duration.is_zero() || duration > Duration::from_secs(60) {
                    return Err(VideoError::Limit("video frame duration"));
                }
                let source_pts = self.metadata.signed_time(source_ticks)?;
                self.last_pts = Some(pts);
                self.pending_since = None;
                self.filled = 0;
                self.published += 1;
                if let Some(process) = self.process.as_mut() {
                    process.drain_log();
                }
                #[cfg(target_os = "linux")]
                if let Some((record, color, objects)) = hw_record {
                    let link = self
                        .hw
                        .as_ref()
                        .expect("hardware link assembled this record");
                    return Ok(DecodePoll::DmabufFrame(VideoDmabufFrame {
                        width: record.width,
                        height: record.height,
                        pts,
                        source_pts,
                        duration,
                        format: record.format,
                        color,
                        modifier: record.modifier,
                        planes: record.planes.map(|plane| DmabufPlane {
                            object: usize::from(plane.object),
                            offset: plane.offset,
                            pitch: plane.pitch,
                        }),
                        objects,
                        release: Some(link.held_frames.release.frame(record.id)),
                    }));
                }
                let pixels = FrameBuffer::pooled(std::mem::take(&mut self.pixels), &self.pool);
                if let DecodeOutput::Yuv420 { format, color } = self.output {
                    return Ok(DecodePoll::Yuv420Frame(VideoYuv420Frame {
                        bytes: pixels,
                        format,
                        color,
                        width: self.info.width,
                        height: self.info.height,
                        pts,
                        source_pts,
                        duration,
                    }));
                }
                return Ok(DecodePoll::Frame(VideoFrame {
                    alpha: self.info.alpha,
                    rgba: pixels,
                    width: self.info.width,
                    height: self.info.height,
                    stride: self.info.width as usize * 4,
                    pts,
                    source_pts,
                    duration,
                }));
            }
            if !progressed || Instant::now() >= tick_deadline {
                break;
            }
        }
        // A full frame pauses stdout reads, so stderr EOF can make it
        // impossible to publish the frame before stdout EOF is observed.
        let missing_framecrc =
            self.stderr_eof && self.filled == size && !self.metadata.has_packet();
        let output_finished = (self.stdout_eof && self.stderr_eof) || missing_framecrc;
        if output_finished && let Some(status) = process.status()? {
            if !status.success() {
                let backend = if self.hw.is_some() {
                    "vaapi-helper"
                } else {
                    "ffmpeg"
                };
                return Err(process.failure(backend, status.code()));
            }
            if missing_framecrc {
                return Err(VideoError::Protocol("video frame without framecrc"));
            }
            #[cfg(target_os = "linux")]
            if self
                .hw
                .as_ref()
                .is_some_and(|link| !link.record_fds.is_empty())
            {
                return Err(VideoError::Protocol("unclaimed hardware frame descriptors"));
            }
            if self.filled != 0
                || !self.metadata.is_empty()
                || (self.last_pts.is_none() && self.seek.is_none())
            {
                return Err(VideoError::Protocol("incomplete or empty video at EOF"));
            }
            self.stop()?;
            return Ok(DecodePoll::Eof);
        }
        // Releasing held frames can restore progress only while output can still arrive.
        #[cfg(target_os = "linux")]
        if !output_finished
            && self
                .hw
                .as_ref()
                .is_some_and(|link| link.held_frames.reached())
        {
            self.pending_since = None;
            return Ok(DecodePoll::Pending);
        }
        let limit = self.frame_stall_limit();
        let since = self.pending_since.get_or_insert_with(Instant::now);
        if since.elapsed() > limit {
            return Err(VideoError::Timeout("waiting for video frame"));
        }
        Ok(DecodePoll::Pending)
    }

    fn frame_stall_limit(&self) -> Duration {
        if self.hw.is_some() {
            HELPER_FRAME_STALL_LIMIT
        } else {
            FRAME_STALL_WATCHDOG
        }
    }

    /// After Pending, only a helper waiting for a surface has no progress deadline.
    #[cfg(target_os = "linux")]
    fn pending_surface_limit(&self) -> Option<&HeldFrameLimit> {
        self.hw
            .as_ref()
            .filter(|_| self.pending_since.is_none())
            .map(|link| &link.held_frames)
    }

    // Readiness leaves bytes in the pipes and preserves the decoder's stall deadline.
    // now is indispensable deadline work, not opt-in instrumentation overhead.
    fn wait_readiness(&mut self, startup_deadline: Option<Instant>) -> Result<(), VideoError> {
        let now = Instant::now();
        let mut deadline = now + Duration::from_millis(2);
        if let Some(since) = self.pending_since {
            deadline = deadline.min(since + self.frame_stall_limit());
        }
        if let Some(startup) = startup_deadline {
            deadline = deadline.min(startup);
        }
        let timeout = deadline.saturating_duration_since(now);
        let size = self.frame_bytes();
        let Some(process) = self.process.as_ref() else {
            return Ok(());
        };
        let stdout = (!self.stdout_eof && self.filled < size).then_some(&process.stdout);
        let stderr = (!self.stderr_eof && !self.metadata.has_packet()).then_some(&process.stderr);
        wait_pipes(stdout, stderr, timeout, self.transport.as_mut()).map(|_| ())
    }

    /// Unpublished pixel storage goes back to the pool.
    fn recycle_partial(&mut self) {
        let buffer = std::mem::take(&mut self.pixels);
        if self.hw.is_none() {
            self.pool.give(buffer);
        }
    }

    /// Stop the native process on the dedicated decode thread and wait for reap.
    /// A slow reap succeeds once confirmed. The thread's owner enforces the join deadline.
    ///
    /// # Errors
    /// Returns a cleanup fault if killing the child or checking its exit status failed.
    pub fn stop(&mut self) -> Result<(), VideoError> {
        let stopped = self
            .process
            .as_mut()
            .map_or(Ok(()), Process::stop_until_reaped);
        self.process = None;
        self.recycle_partial();
        self.hw = None;
        self.filled = 0;
        stopped.map_err(|error| VideoError::Cleanup(error.to_string().into()))
    }
}

// Ineligible descriptors are absent, not events=0: HUP/ERR ignore requested events.
// Stack-only fixed capacity; neither descriptor duplication nor ownership transfer.
#[cfg(unix)]
fn wait_pipes(
    stdout: Option<&impl std::os::fd::AsFd>,
    stderr: Option<&impl std::os::fd::AsFd>,
    timeout: Duration,
    trace: Option<&mut transport_trace::Counters>,
) -> Result<transport_trace::ReadinessOutcome, VideoError> {
    use rustix::event::{PollFd, PollFlags, poll};
    let started = trace.as_ref().map(|_| Instant::now());
    let timeout = rustix::event::Timespec::try_from(timeout)
        .map_err(|_| VideoError::Protocol("readiness timeout out of range"))?;
    let mut one;
    let mut two;
    let active: &mut [PollFd<'_>] = match (stdout, stderr) {
        (Some(a), Some(b)) => {
            two = [PollFd::new(a, PollFlags::IN), PollFd::new(b, PollFlags::IN)];
            &mut two
        }
        (Some(a), None) => {
            one = [PollFd::new(a, PollFlags::IN)];
            &mut one
        }
        (None, Some(b)) => {
            one = [PollFd::new(b, PollFlags::IN)];
            &mut one
        }
        (None, None) => &mut [],
    };
    let empty = active.is_empty();
    let result = match poll(active, Some(&timeout)) {
        Ok(_)
            if active
                .iter()
                .any(|fd| fd.revents().contains(PollFlags::NVAL)) =>
        {
            Err(std::io::Error::from_raw_os_error(
                rustix::io::Errno::BADF.raw_os_error(),
            ))
        }
        Ok(0) => Ok(transport_trace::ReadinessOutcome::Timeout),
        Ok(_) => Ok(transport_trace::ReadinessOutcome::Ready),
        Err(rustix::io::Errno::INTR) => Ok(transport_trace::ReadinessOutcome::Interrupted),
        Err(error) => Err(std::io::Error::from(error)),
    };
    if let (Some(stats), Some(started)) = (trace, started) {
        stats.readiness_waited(started.elapsed(), empty, result.as_ref().ok().copied());
    }
    result.map_err(VideoError::from)
}

/// No descriptor readiness off Unix; unreachable while spawning refuses there.
#[cfg(not(unix))]
fn wait_pipes<P>(
    _stdout: Option<&P>,
    _stderr: Option<&std::process::ChildStderr>,
    _timeout: Duration,
    _trace: Option<&mut transport_trace::Counters>,
) -> Result<transport_trace::ReadinessOutcome, VideoError> {
    Err(VideoError::Unsupported("pipe readiness on this OS"))
}

#[cfg(test)]
pub(crate) mod tests {
    #[cfg(unix)]
    use std::{path::Path, thread};

    use super::*;

    /// Thread pidfd of one of our own threads, taken while it runs, so its exit can be awaited
    /// as an event. A joined thread is not yet gone from `/proc/self/task`: join returns on the
    /// clear-tid wake, before the kernel finishes the task's exit.
    #[cfg(target_os = "linux")]
    pub(crate) fn watch_thread_exit(tid: rustix::thread::Pid) -> std::os::fd::OwnedFd {
        // PIDFD_THREAD is defined by the kernel as O_EXCL; rustix has no name for it.
        let thread = rustix::process::PidfdFlags::from_bits_retain(rustix::fs::OFlags::EXCL.bits());
        rustix::process::pidfd_open(tid, thread).expect("open thread pidfd")
    }

    /// Asserts that the thread behind `pidfd` exits within one second.
    #[cfg(target_os = "linux")]
    pub(crate) fn assert_thread_exits(pidfd: &std::os::fd::OwnedFd, what: &str) {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        let mut fds = [PollFd::new(pidfd, PollFlags::IN)];
        let ready = poll(
            &mut fds,
            Some(&Timespec {
                tv_sec: 1,
                tv_nsec: 0,
            }),
        )
        .expect("poll thread pidfd");
        assert_eq!(ready, 1, "{what} did not exit");
    }

    #[test]
    fn vaapi_command_names_the_discovered_render_node_or_fails_before_spawn() {
        let info = VideoInfo {
            alpha: VideoAlphaMode::Opaque,
            width: 64,
            height: 64,
            codec: "h264".into(),
            duration: None,
            source_start_ns: None,
            stream_duration: None,
            color_assumptions: Vec::new(),
            sample_aspect: crate::geometry::SampleAspect::Identity,
            conversion: crate::probe::Conversion::Rgb {
                filter: "format=rgba".into(),
            },
            deinterlace: probe::Deinterlace::Progressive,
            packets: None,
        };
        let command =
            Decoder::build_command(&info, None, DecodeOutput::NV12_BT709_LIMITED, true, false);
        match tools::vaapi_node() {
            Ok(node) => {
                let arguments: Vec<_> =
                    command.unwrap().get_args().map(ToOwned::to_owned).collect();
                let mut device = std::ffi::OsString::from("vaapi=wehw:");
                device.push(node);
                assert!(
                    arguments
                        .windows(2)
                        .any(|pair| pair[0] == "-init_hw_device" && pair[1] == device)
                );
                println!("VAAPI device on this host: {}", device.display());
            }
            // No render node: a start failure that the owner retries in software.
            Err(_) => assert!(command.is_err()),
        }
    }

    #[test]
    fn zero_preroll_command_omits_native_seek_and_preserves_positive_seek() {
        // Exercise the exact builder used by start, without a subprocess or media.
        let mut info = VideoInfo {
            alpha: VideoAlphaMode::Straight,
            width: 64,
            height: 64,
            codec: "vp9".into(),
            duration: None,
            source_start_ns: None,
            stream_duration: None,
            color_assumptions: Vec::new(),
            sample_aspect: crate::geometry::SampleAspect::Identity,
            conversion: crate::probe::Conversion::Rgb { filter: "split=2[c][a];[a]alphaextract[alpha];[c]format=rgba[rgb];[rgb][alpha]alphamerge,format=rgba".into() },
            deinterlace: probe::Deinterlace::Progressive,
            packets: None,
        };
        let arguments = |info: &VideoInfo, seek| {
            let command = Decoder::build_command(info, seek, DecodeOutput::Rgba, false, false)
                .expect("software command needs only the trusted ffmpeg");
            assert_eq!(command.get_program(), tools::ffmpeg().unwrap());
            command
                .get_args()
                .map(|arg| arg.to_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        for (codec, decoder) in [("vp9", "libvpx-vp9"), ("vp8", "libvpx")] {
            info.codec = codec.into();
            info.source_start_ns = None;
            let baseline = arguments(&info, None);
            assert!(baseline.iter().any(|arg| arg == "-copyts"));
            assert!(!baseline.iter().any(|arg| arg == "-ss"));
            let input_decoder = baseline
                .windows(4)
                .any(|args| args == ["-c:v", decoder, "-i", ffmpeg_input::stdin_path().unwrap()]);
            assert!(input_decoder);
            assert!(
                baseline
                    .windows(2)
                    .any(|args| args == ["-enc_time_base", "demux"])
            );
            for (source_start, target, native_seek, trim) in [
                (None, 100_000_000, None, "trim=start=0.100000000,"),
                (Some(0), 100_000_000, None, "trim=start=0.100000000,"),
                (
                    Some(50_000_000),
                    100_000_000,
                    None,
                    "trim=start=0.100000000,",
                ),
                (
                    Some(-500_000_000),
                    100_000_000,
                    None,
                    "trim=start=0.100000000,",
                ),
                (
                    None,
                    2_100_000_000,
                    Some("0.100000000"),
                    "trim=start=2.100000000,",
                ),
                (
                    Some(500_000_000),
                    2_700_000_000,
                    Some("0.200000000"),
                    "trim=start=2.700000000,",
                ),
            ] {
                info.source_start_ns = source_start;
                let actual = arguments(&info, Some(target));
                let mut expected = baseline.clone(); // Small owned expected argv, never media/PCM.
                let filter = expected.iter().position(|arg| arg == "-vf").unwrap() + 1;
                expected[filter] = format!("{trim}{}", info.rgba_filter().unwrap());
                if let Some(preroll) = native_seek {
                    let input = expected.iter().position(|arg| arg == "-c:v").unwrap();
                    expected.splice(input..input, ["-ss".to_owned(), preroll.to_owned()]);
                    let input = expected.iter().position(|arg| arg == "-i").unwrap();
                    expected.insert(input, "-noaccurate_seek".to_owned());
                }
                assert_eq!(
                    actual, expected,
                    "source_start={source_start:?}, target={target}"
                );
            }
        }
        // Positive input seek remains accurate for unrelated opaque/packed branches.
        for (codec, alpha) in [
            ("vp9", VideoAlphaMode::Opaque),
            ("vp8", VideoAlphaMode::Opaque),
            ("ffv1", VideoAlphaMode::Straight),
        ] {
            info.codec = codec.into();
            info.alpha = alpha;
            info.source_start_ns = None;
            let unseeked = arguments(&info, None);
            let actual = arguments(&info, Some(2_100_000_000));
            let mut expected = unseeked;
            let filter = expected.iter().position(|arg| arg == "-vf").unwrap() + 1;
            expected[filter] = format!("trim=start=2.100000000,{}", info.rgba_filter().unwrap());
            let input = expected.iter().position(|arg| arg == "-i").unwrap();
            expected.splice(input..input, ["-ss".to_owned(), "0.100000000".to_owned()]);
            assert_eq!(actual, expected, "unrelated codec={codec}, alpha={alpha:?}");
            assert!(!actual.iter().any(|arg| arg == "-noaccurate_seek"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn readiness_wait_idle_timeout_preserves_progress_origin() {
        let mut decoder = controlled("import time;time.sleep(30)");
        let origin = Instant::now();
        decoder.pending_since = Some(origin);
        decoder.transport = Some(transport_trace::Counters::default());
        let result = decoder.wait_readiness(None);
        let unchanged = decoder.pending_since == Some(origin);
        let stats = decoder.transport.take().unwrap();
        let stopped = decoder.stop();
        stopped.unwrap();
        result.unwrap();
        assert!(unchanged);
        assert_eq!(stats.readiness_count, 1);
        assert_eq!(stats.readiness_timeouts, 1);
        assert_eq!(stats.sleep_count, 0);
    }

    #[cfg(unix)]
    #[test]
    fn readiness_wait_ready_pipe_does_not_consume_bytes() {
        let mut decoder = controlled("import os,time;os.write(1,b'abcd');time.sleep(30)");
        let deadline = Instant::now() + Duration::from_secs(2);
        let process = decoder.process.as_ref().unwrap();
        let mut ready = false;
        while Instant::now() < deadline {
            if wait_pipes(
                Some(&process.stdout),
                None::<&File>,
                Duration::from_millis(2),
                None,
            )
            .unwrap()
                == transport_trace::ReadinessOutcome::Ready
            {
                ready = true;
                break;
            }
        }
        let mut bytes = [0; 4];
        let count = read_available(&mut decoder.process.as_mut().unwrap().stdout, &mut bytes);
        let stopped = decoder.stop();
        stopped.unwrap();
        assert!(ready);
        assert_eq!(count.unwrap(), Some(4));
        assert_eq!(&bytes, b"abcd");
    }

    #[cfg(unix)]
    #[test]
    fn readiness_wait_ignored_ready_stderr_and_eof_are_not_repolled() {
        let mut decoder = controlled(
            "import os,time;os.write(2,b'#tb 0: 1/1000\\n#dimensions 0: 2x2\\n#sar 0: 1/1\\n0, 0, 10, 40, 16, 0x0\\n'+b'x'*1024);os.close(1);time.sleep(30)",
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while !decoder.stdout_eof && Instant::now() < deadline {
            let _ = decoder.poll_frame().unwrap();
            thread::sleep(Duration::from_millis(1));
        }
        let eof = decoder.stdout_eof;
        let packet = decoder.metadata.has_packet();
        decoder.transport = Some(transport_trace::Counters::default());
        let result = decoder.wait_readiness(None);
        let empty = decoder.transport.as_ref().unwrap().readiness_empty;
        let timeouts = decoder.transport.as_ref().unwrap().readiness_timeouts;
        // HUP is delivered for the old FD if mistakenly included.
        let hup = wait_pipes(
            Some(&decoder.process.as_ref().unwrap().stdout),
            None::<&File>,
            Duration::ZERO,
            None,
        );
        decoder.stop().unwrap();
        assert!(eof && packet);
        result.unwrap();
        assert_eq!(empty, 1);
        assert_eq!(timeouts, 1);
        assert_eq!(hup.unwrap(), transport_trace::ReadinessOutcome::Ready);
    }

    #[cfg(unix)]
    #[test]
    fn readiness_wait_expired_known_deadline_does_not_reset_progress() {
        let mut decoder = controlled("import time;time.sleep(30)");
        decoder.pending_since =
            Some(Instant::now() - (FRAME_STALL_WATCHDOG + Duration::from_secs(1)));
        decoder.transport = Some(transport_trace::Counters::default());
        let result = decoder.wait_readiness(Some(Instant::now() - Duration::from_secs(1)));
        let polled = decoder.poll_frame();
        decoder.stop().unwrap();
        result.unwrap();
        assert!(matches!(polled, Err(VideoError::Timeout(_))));
        assert_eq!(decoder.transport.as_ref().unwrap().readiness_count, 1);
    }

    #[cfg(unix)]
    pub(crate) fn controlled(script: &str) -> Decoder {
        let input = File::open("/dev/null").unwrap();
        let process = Process::spawn(
            Command::new("/usr/bin/python3").args(["-c", script]),
            &input,
        )
        .unwrap();
        Decoder {
            output: DecodeOutput::Rgba,
            input,
            info: VideoInfo {
                alpha: VideoAlphaMode::Opaque,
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
            process: Some(process),
            seek: None,
            metadata: FrameCrc::default(),
            pixels: Vec::new(),
            pool: Arc::default(),
            filled: 0,
            published: 0,
            first_pts: None,
            last_pts: None,
            stdout_eof: false,
            stderr_eof: false,
            pending_since: Some(Instant::now()),
            transport: None,
            looping: None,
            cycle: 0,
            wrapped: false,
            loop_broken: false,
            end_ticks: None,
            hw: None,
            raw_ticks: 0,
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn controlled_hw(script: &str, max_held: usize) -> Decoder {
        let mut decoder = controlled(script);
        decoder.output = DecodeOutput::NV12_BT709_LIMITED;
        decoder.hw =
            Some(HwLink::new(&decoder.process.as_ref().unwrap().stdout, max_held).unwrap());
        decoder
    }

    #[cfg(target_os = "linux")]
    mod dmabuf_tests {
        use std::{
            io::{IoSlice, Read, Write},
            os::{
                fd::{AsFd, BorrowedFd},
                unix::net::UnixStream,
            },
        };

        use super::*;
        use hw::protocol::{MAX_HELD_LIMIT, MAX_OBJECTS, PlaneRecord, RECORD_BYTES, Record};
        use rustix::io::{FdFlags, fcntl_getfd};
        use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};

        fn one_object_record() -> Record {
            Record {
                id: 7,
                width: 2,
                height: 2,
                modifier: 0,
                objects: 1,
                format: crate::Yuv420Format::Nv12,
                planes: [
                    PlaneRecord {
                        object: 0,
                        offset: 0,
                        pitch: 2,
                    },
                    PlaneRecord {
                        object: 0,
                        offset: 4,
                        pitch: 2,
                    },
                ],
            }
        }

        #[test]
        fn recv_drains_record_before_eof_with_unread_release() {
            let record = one_object_record();
            let expected = record.encode();
            let (mut owner, mut helper) = UnixStream::pair().unwrap();
            let mut link = HwLink::new(&owner, MAX_HELD_LIMIT).unwrap();
            helper.write_all(&expected).unwrap();
            owner.write_all(&record.id.to_le_bytes()).unwrap();
            drop(helper);

            let mut received = [0; RECORD_BYTES];
            let mut filled = 0;
            while filled < received.len() {
                let count = link
                    .recv(&owner, &mut received, filled)
                    .unwrap()
                    .expect("record is already queued");
                assert!(count > 0, "EOF before the complete record");
                filled += count;
            }
            assert_eq!(received, expected);
            assert_eq!(link.recv(&owner, &mut received, 0).unwrap(), Some(0));
        }

        fn controlled_records(records: &[[u8; RECORD_BYTES]]) -> (Decoder, UnixStream) {
            use std::fmt::Write as _;

            let mut metadata = String::from("#tb 0: 1/1000\n#dimensions 0: 2x2\n#sar 0: 1/1\n");
            for (index, record) in records.iter().enumerate() {
                let crc = frame::payload_adler32(record);
                writeln!(
                    metadata,
                    "0, 0, {}, 40, {RECORD_BYTES}, 0x{crc:08x}",
                    index * 40
                )
                .unwrap();
            }
            let mut decoder = controlled(&format!("import os;os.write(2,{metadata:?}.encode())"));
            let (owner, helper) = UnixStream::pair().unwrap();
            decoder.hw = Some(HwLink::new(&owner, MAX_HELD_LIMIT).unwrap());
            decoder.output = DecodeOutput::NV12_BT709_LIMITED;
            decoder.process.as_mut().unwrap().stdout = owner;
            (decoder, helper)
        }

        fn send_with_fds(socket: &UnixStream, bytes: &[u8], fds: &[BorrowedFd<'_>]) {
            let mut space =
                [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_OBJECTS))];
            let mut control = SendAncillaryBuffer::new(&mut space);
            assert!(control.push(SendAncillaryMessage::ScmRights(fds)));
            let sent = sendmsg(
                socket,
                &[IoSlice::new(bytes)],
                &mut control,
                SendFlags::NOSIGNAL,
            )
            .unwrap();
            assert_eq!(sent, bytes.len());
        }

        fn assert_peer_eof(mut peer: UnixStream) {
            peer.set_nonblocking(true).unwrap();
            assert_eq!(
                peer.read(&mut [0]).unwrap(),
                0,
                "descriptor peer must see EOF"
            );
        }

        #[test]
        fn helper_rejects_surplus_descriptors_and_closes_both_objects() {
            let record = one_object_record();
            let records = [record.encode(), Record { id: 9, ..record }.encode()];
            for records in [&records[..1], &records[..]] {
                let (mut decoder, mut helper) = controlled_records(records);
                let (a, a_peer) = UnixStream::pair().unwrap();
                let (b, b_peer) = UnixStream::pair().unwrap();
                send_with_fds(&helper, &records[0], &[a.as_fd(), b.as_fd()]);
                if let Some(second) = records.get(1) {
                    helper.write_all(second).unwrap();
                }
                drop((helper, a, b));

                let mut published = 0;
                let result = drain(&mut decoder, |_| published += 1);
                assert_eq!(published, 0);
                assert!(
                    matches!(
                        result,
                        Err(VideoError::Protocol(
                            "hardware frame descriptor count mismatch"
                        ))
                    ),
                    "{result:?}"
                );
                assert_eq!(decoder.published, 0);
                assert_peer_eof(a_peer);
                assert_peer_eof(b_peer);
            }
        }

        #[test]
        fn helper_rejects_descriptors_attached_after_the_first_byte() {
            let records = [one_object_record().encode()];
            let (mut decoder, mut helper) = controlled_records(&records);
            let (object, peer) = UnixStream::pair().unwrap();
            helper.write_all(&records[0][..1]).unwrap();
            send_with_fds(&helper, &records[0][1..], &[object.as_fd()]);
            drop((helper, object));

            let result = drain(&mut decoder, |event| panic!("published {event:?}"));
            assert!(
                matches!(
                    result,
                    Err(VideoError::Protocol(
                        "hardware frame descriptors must accompany the first byte"
                    ))
                ),
                "{result:?}"
            );
            assert_eq!(decoder.published, 0);
            assert_peer_eof(peer);
        }

        #[test]
        fn next_record_descriptors_cannot_satisfy_a_short_current_record() {
            let record = one_object_record();
            let records = [record.encode(), Record { id: 9, ..record }.encode()];
            let (mut decoder, mut helper) = controlled_records(&records);
            let (object, peer) = UnixStream::pair().unwrap();
            helper.write_all(&records[0]).unwrap();
            send_with_fds(&helper, &records[1], &[object.as_fd()]);
            drop((helper, object));

            let result = drain(&mut decoder, |event| panic!("published {event:?}"));
            assert!(
                matches!(
                    result,
                    Err(VideoError::Protocol(
                        "hardware frame descriptor count mismatch"
                    ))
                ),
                "{result:?}"
            );
            assert_eq!(decoder.published, 0);
            assert_peer_eof(peer);
        }

        fn helper_exit_with_unread_release(exit_code: i32) -> Result<(), VideoError> {
            let record = one_object_record().encode();
            let crc = frame::payload_adler32(&record);
            let script = format!(
                r##"
import array, os, select, socket
sock = socket.socket(fileno=1)
data = bytes({record:?})
with open("/dev/null", "rb") as obj:
    fds = array.array("i", [obj.fileno()])
    sock.sendmsg([data[:1]], [(socket.SOL_SOCKET, socket.SCM_RIGHTS, fds)])
    sock.sendall(data[1:])
os.write(2, b"#tb 0: 1/1000\n#dimensions 0: 2x2\n#sar 0: 1/1\n0, 0, 0, 40, {RECORD_BYTES}, 0x{crc:08x}\n")
# Wait until the release is queued and leave it unread when the socket closes.
assert select.select([sock], [], [], 3)[0], "no frame release queued"
raise SystemExit({exit_code})
"##
            );
            let mut decoder = controlled_hw(&script, MAX_HELD_LIMIT);
            let mut frames = 0;
            let result = drain(&mut decoder, |event| {
                let DecodePoll::DmabufFrame(frame) = event else {
                    panic!("expected a dmabuf frame, got {event:?}");
                };
                drop(frame);
                frames += 1;
            });
            decoder.stop().unwrap();
            assert_eq!(frames, 1);
            result
        }

        #[test]
        fn helper_exiting_with_unread_release_reaches_eof() {
            helper_exit_with_unread_release(0).unwrap();
        }

        #[test]
        fn helper_failing_with_unread_release_reports_backend_error() {
            let result = helper_exit_with_unread_release(6);
            assert!(
                matches!(result, Err(VideoError::Backend("vaapi-helper", Some(6)))),
                "{result:?}"
            );
        }

        #[test]
        fn helper_exiting_after_a_record_without_framecrc_reports_its_status() {
            let record = one_object_record().encode();
            for exit_code in [6, 0] {
                let script = format!(
                    r#"
import array, os, socket
sock = socket.socket(fileno=1)
data = bytes({record:?})
with open("/dev/null", "rb") as obj:
    fds = array.array("i", [obj.fileno()])
    sock.sendmsg([data[:1]], [(socket.SOL_SOCKET, socket.SCM_RIGHTS, fds)])
    sock.sendall(data[1:])
os.close(2)
raise SystemExit({exit_code})
"#
                );
                let mut decoder = controlled_hw(&script, MAX_HELD_LIMIT);
                let started = Instant::now();
                let result = drain(&mut decoder, |event| panic!("published {event:?}"));
                let elapsed = started.elapsed();
                decoder.stop().unwrap();
                assert!(
                    matches!(
                        (exit_code, &result),
                        (6, Err(VideoError::Backend("vaapi-helper", Some(6))))
                            | (0, Err(VideoError::Protocol("video frame without framecrc")))
                    ),
                    "helper exit code {exit_code} returned {result:?}"
                );
                assert!(elapsed < Duration::from_secs(2), "took {elapsed:?}");
            }
        }

        fn script(corrupt_second: bool) -> String {
            let record = Record {
                id: 7,
                width: 2,
                height: 2,
                modifier: 0x0100_0000_0000_0009,
                objects: 2,
                format: crate::Yuv420Format::Nv12,
                planes: [
                    PlaneRecord {
                        object: 0,
                        offset: 0,
                        pitch: 4,
                    },
                    PlaneRecord {
                        object: 1,
                        offset: 8,
                        pitch: 4,
                    },
                ],
            };
            let first = record.encode();
            let second = Record { id: 9, ..record }.encode();
            format!(
                r##"
import array, os, socket, zlib
sock = socket.socket(fileno=1)
fds = array.array("i", [os.open("/dev/null", os.O_RDONLY), os.open("/dev/zero", os.O_RDONLY)])
os.write(2, b"#tb 0: 1/1000\n#dimensions 0: 2x2\n#sar 0: 1/1\n")
for pts, data in ((-10, bytes({first:?})), (30, bytes({second:?}))):
    sock.sendmsg([data[:1]], [(socket.SOL_SOCKET, socket.SCM_RIGHTS, fds)])
    sock.sendall(data[1:])
    crc = zlib.adler32(data, 0) ^ (pts == 30 and {corrupt_second})
    os.write(2, ("0, %d, %d, 40, 64, 0x%08x\n" % (pts, pts, crc)).encode())
sock.settimeout(3)
releases = sock.makefile("rb")
for frame_id in (7, 9):
    assert releases.read(8) == frame_id.to_bytes(8, "little")
"##,
                corrupt_second = u8::from(corrupt_second),
            )
        }

        #[test]
        fn helper_records_preserve_timestamp_planes_and_fd_order_and_release_on_drop() {
            let mut decoder = controlled_hw(&script(false), MAX_HELD_LIMIT);
            let pid = decoder.process.as_ref().unwrap().child.id();
            let link = Arc::clone(&decoder.hw.as_ref().unwrap().held_frames.release);
            let mut timing = Vec::new();
            let expected_objects =
                ["/dev/null", "/dev/zero"].map(|path| rustix::fs::stat(path).unwrap().st_rdev);

            drain(&mut decoder, |event| {
                let DecodePoll::DmabufFrame(frame) = event else {
                    panic!("expected a dmabuf frame, got {event:?}");
                };
                assert_eq!((frame.width, frame.height), (2, 2));
                assert_eq!(frame.duration, Duration::from_millis(40));
                assert_eq!(frame.modifier, 0x0100_0000_0000_0009);
                assert_eq!(
                    frame.planes,
                    [
                        DmabufPlane {
                            object: 0,
                            offset: 0,
                            pitch: 4
                        },
                        DmabufPlane {
                            object: 1,
                            offset: 8,
                            pitch: 4
                        },
                    ],
                );
                assert_eq!(frame.objects.len(), 2);
                for (index, device) in expected_objects.into_iter().enumerate() {
                    let fd = frame.plane_fd(index).unwrap();
                    assert_eq!(rustix::fs::fstat(fd).unwrap().st_rdev, device);
                    assert!(fcntl_getfd(fd).unwrap().contains(FdFlags::CLOEXEC));
                }
                timing.push((frame.source_pts, frame.pts));
                assert_eq!(link.outstanding(), 1);
                drop(frame);
                assert_eq!(link.outstanding(), 0);
            })
            .unwrap();
            assert_eq!(
                timing,
                [
                    (-10_000_000, Duration::ZERO),
                    (30_000_000, Duration::from_millis(40))
                ]
            );
            assert_eq!(decoder.pool.retained(), 0);
            assert_reaped(pid);
        }

        #[test]
        fn helper_checks_each_record_checksum() {
            let mut decoder = controlled_hw(&script(true), MAX_HELD_LIMIT);
            let pid = decoder.process.as_ref().unwrap().child.id();
            let mut frames = 0;
            let result = drain(&mut decoder, |event| {
                assert!(matches!(event, DecodePoll::DmabufFrame(_)));
                frames += 1;
            });
            assert_eq!(frames, 1);
            assert!(matches!(
                result,
                Err(VideoError::Protocol("hardware framecrc checksum mismatch"))
            ));
            assert_reaped(pid);
        }

        #[test]
        fn helper_waiting_for_surface_release_resets_the_progress_deadline() {
            let max_held = 5;
            let mut decoder = controlled_hw("import time;time.sleep(30)", max_held);
            let link = &decoder.hw.as_ref().unwrap().held_frames.release;
            let mut held: Vec<_> = (0..max_held).map(|i| link.frame(i as u64)).collect();
            decoder.pending_since = Some(Instant::now() - Duration::from_secs(6));
            assert!(matches!(decoder.poll_frame().unwrap(), DecodePoll::Pending));
            assert!(decoder.pending_since.is_none());
            drop(held.pop());
            assert!(matches!(decoder.poll_frame().unwrap(), DecodePoll::Pending));
            assert!(decoder.pending_since.is_some());
            decoder.stop().unwrap();
        }

        #[test]
        #[ignore = "requires FFmpeg with libx264, VA-API H.264 decode and WLR_VIDEO_HWDEC_BIN"]
        fn vaapi_helper_decodes_ahead_only_to_the_owner_limit() {
            use std::{path::PathBuf, process::Stdio};

            use rustix::fs::{MemfdFlags, memfd_create};
            use rustix::io::ioctl_fionread;

            // The helper is the installation's `wlr-video-hwdec` binary, another
            // package of the workspace: the gate builds it and names it here.
            let helper = PathBuf::from(
                std::env::var_os("WLR_VIDEO_HWDEC_BIN")
                    .expect("WLR_VIDEO_HWDEC_BIN names the built wlr-video-hwdec binary"),
            );
            assert!(
                helper.is_file(),
                "helper binary missing at {}",
                helper.display()
            );
            use_hwdec_helper(helper).unwrap();

            let clip =
                File::from(memfd_create("wlr-video-held-limit", MemfdFlags::CLOEXEC).unwrap());
            let encoded = Command::new("/usr/bin/ffmpeg")
                .args([
                    "-nostdin",
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=red:s=3840x2160:r=30,setsar=1,\
                     setparams=range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
                    "-frames:v",
                    "16",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "veryfast",
                    "-pix_fmt",
                    "yuv420p",
                    "-threads",
                    "1",
                    "-chroma_sample_location",
                    "left",
                    "-f",
                    "matroska",
                    "/proc/self/fd/1",
                ])
                .stdout(Stdio::from(clip.try_clone().unwrap()))
                .output()
                .unwrap();
            assert!(
                encoded.status.success(),
                "{}",
                String::from_utf8_lossy(&encoded.stderr)
            );
            let candidate =
                probe::probe_output_candidate(&clip, &PrepareCancel::new(), false).unwrap();
            assert!(
                candidate.hardware && candidate.zero_copy,
                "fixture must qualify for VA-API zero-copy"
            );
            let info = candidate.info;

            let (_, max_held) = worker::queue_limits(info.width, info.height, true, None);
            let mut decoder = Decoder::start_with_output(
                clip,
                info,
                None,
                true,
                max_held,
                candidate.output,
                Arc::default(),
                None,
            )
            .unwrap();
            let owner_limit = decoder.hw.as_ref().unwrap().held_frames.max_held;
            let mut held = Vec::new();
            let observed = (|| {
                let mut deadline = Instant::now() + Duration::from_secs(5);
                while held.len() < owner_limit {
                    match decoder.poll_frame()? {
                        DecodePoll::DmabufFrame(frame) => {
                            held.push(frame);
                            deadline = Instant::now() + Duration::from_millis(500);
                        }
                        DecodePoll::Pending if Instant::now() < deadline => {
                            decoder.wait_readiness(Some(deadline))?;
                        }
                        DecodePoll::Pending => break,
                        _ => {
                            return Err(VideoError::Protocol(
                                "expected a dmabuf frame or backpressure",
                            ));
                        }
                    }
                }

                // Leave the socket unread at the owner limit so any extra
                // records the helper sends during the quiet period stay queued.
                std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
                let process = decoder.process.as_mut().unwrap();
                let unread = ioctl_fionread(&process.stdout).map_err(std::io::Error::from)?;
                let status = process.status()?;
                assert_eq!(owner_limit, 6, "4K owner frame limit");
                assert_eq!(held.len(), owner_limit, "4K frames held without releases");
                assert_eq!(unread, 0, "helper sent records beyond the owner limit");
                assert_eq!(
                    status, None,
                    "helper exited instead of waiting for releases"
                );

                let sixth_pts = held.last().unwrap().pts;
                drop(held.remove(0));
                let deadline = Instant::now() + Duration::from_secs(5);
                while Instant::now() < deadline {
                    match decoder.poll_frame()? {
                        DecodePoll::DmabufFrame(frame) => return Ok((sixth_pts, frame.pts)),
                        DecodePoll::Pending => decoder.wait_readiness(Some(deadline))?,
                        _ => return Err(VideoError::Protocol("expected a seventh dmabuf frame")),
                    }
                }
                Err(VideoError::Protocol(
                    "helper did not resume within five seconds",
                ))
            })();
            decoder.stop().unwrap();
            let (sixth_pts, seventh_pts) = observed.unwrap();
            let expected = sixth_pts + Duration::from_secs_f64(1.0 / 30.0);
            // The Matroska fixture rounds packet timestamps to milliseconds.
            assert!(
                seventh_pts.abs_diff(expected) <= Duration::from_millis(1),
                "seventh frame PTS {seventh_pts:?} must follow {sixth_pts:?} by one frame"
            );
        }

        fn helper_with_closed_pipes_and_held_frames() -> (Decoder, Vec<hw::release::Release>) {
            let max_held = 5;
            let mut decoder = controlled_hw(
                "import os,time;os.close(1);os.close(2);time.sleep(30)",
                max_held,
            );
            let link = &decoder.hw.as_ref().unwrap().held_frames.release;
            let held = (0..max_held).map(|id| link.frame(id as u64)).collect();
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let result = decoder.poll_frame();
                assert!(matches!(result, Ok(DecodePoll::Pending)), "{result:?}");
                if decoder.stdout_eof && decoder.stderr_eof {
                    return (decoder, held);
                }
                assert!(Instant::now() < deadline, "helper did not close both pipes");
                decoder.wait_readiness(Some(deadline)).unwrap();
            }
        }

        #[test]
        fn helper_killed_after_closing_its_pipes_reports_signal_with_held_frames() {
            let (mut decoder, _held) = helper_with_closed_pipes_and_held_frames();
            let pending = decoder.poll_frame();
            assert!(matches!(pending, Ok(DecodePoll::Pending)), "{pending:?}");
            let child = &mut decoder.process.as_mut().unwrap().child;
            let pid = child.id();
            child.kill();

            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                match decoder.poll_frame() {
                    Ok(DecodePoll::Pending) if Instant::now() < deadline => {
                        // Delivery of SIGKILL can precede the wait status becoming available.
                        decoder.wait_readiness(Some(deadline)).unwrap();
                    }
                    Err(VideoError::Backend("vaapi-helper", None)) => break,
                    result => panic!("expected a helper exit by signal, got {result:?}"),
                }
            }
            assert_reaped(pid);
        }

        #[test]
        fn helper_without_frames_times_out_after_six_seconds() {
            let mut decoder = controlled_hw("import time;time.sleep(30)", MAX_HELD_LIMIT);
            let pid = decoder.process.as_ref().unwrap().child.id();
            decoder.pending_since = Some(Instant::now() - Duration::from_secs(6));

            let result = decoder.poll_frame();
            assert!(
                matches!(result, Err(VideoError::Timeout("waiting for video frame"))),
                "{result:?}"
            );
            assert_reaped(pid);
        }

        #[test]
        fn helper_with_closed_pipes_times_out_with_held_frames() {
            let (mut decoder, _held) = helper_with_closed_pipes_and_held_frames();
            decoder.pending_since =
                Some(Instant::now() - (HELPER_FRAME_STALL_LIMIT + Duration::from_secs(1)));
            let result = decoder.poll_frame();
            decoder.stop().unwrap();
            assert!(
                matches!(result, Err(VideoError::Timeout("waiting for video frame"))),
                "{result:?}"
            );
        }
    }

    #[cfg(unix)]
    fn assert_reaped(pid: u32) {
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "owned child {pid} was not reaped"
        );
    }

    #[cfg(unix)]
    #[test]
    fn transport_trace_partial_idle_cancel_counts_real_pipe_reads() {
        let mut decoder = controlled("import os,time;os.write(1,b'abcdefgh');time.sleep(30)");
        decoder.transport = Some(transport_trace::Counters::default());
        let pid = decoder.process.as_ref().unwrap().child.id();
        let deadline = Instant::now() + Duration::from_secs(2);
        while decoder.filled != 8 {
            assert!(matches!(decoder.poll_frame().unwrap(), DecodePoll::Pending));
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(1));
        }
        assert!(matches!(decoder.poll_frame().unwrap(), DecodePoll::Pending));
        let stats = decoder.transport.as_ref().unwrap();
        assert_eq!(stats.stdout_bytes, 8);
        assert_eq!(stats.stderr_bytes, 0);
        assert!(stats.stdout_attempts > 0 && stats.stderr_attempts > 0);
        assert!(stats.pending_partial > 0 && stats.pending_zero > 0);
        decoder.stop().unwrap();
        assert_reaped(pid);
    }

    #[cfg(unix)]
    #[test]
    fn transport_trace_eof_counts_real_frame_and_both_pipe_closures() {
        let metadata = "#tb 0: 1/1000\n#dimensions 0: 2x2\n#sar 0: 1/1\n0, 0, 10, 40, 16, 0x0\n";
        let script =
            format!("import os;os.write(2,{metadata:?}.encode());os.write(1,bytes([17])*16)");
        let mut decoder = controlled(&script);
        decoder.transport = Some(transport_trace::Counters::default());
        let pid = decoder.process.as_ref().unwrap().child.id();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if matches!(decoder.poll_frame().unwrap(), DecodePoll::Eof) {
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(1));
        }
        let stats = decoder.transport.as_ref().unwrap();
        assert_eq!(stats.stdout_bytes, 16);
        assert_eq!(stats.stderr_bytes, metadata.len() as u64);
        assert_eq!(stats.frames, 1);
        assert_eq!(stats.eof, 1);
        assert_eq!(stats.stdout_eof_reads, 1);
        assert_eq!(stats.stderr_eof_reads, 1);
        assert_reaped(pid);
    }

    #[cfg(unix)]
    #[test]
    fn stop_during_partial_frame_reaps_child() {
        let mut decoder = controlled("import os,time;os.write(1,b'abc');time.sleep(30)");
        let pid = decoder.process.as_ref().unwrap().child.id();
        for _ in 0..100 {
            assert!(matches!(decoder.poll_frame().unwrap(), DecodePoll::Pending));
            if decoder.filled > 0 {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(decoder.filled, 3);
        decoder.stop().unwrap();
        assert_reaped(pid);
        decoder.stop().unwrap();
        assert!(matches!(decoder.poll_frame().unwrap(), DecodePoll::Eof));
    }

    #[cfg(unix)]
    #[test]
    fn stalled_decoder_timeout_stops_and_reaps() {
        let mut decoder = controlled("import time;time.sleep(30)");
        let pid = decoder.process.as_ref().unwrap().child.id();
        decoder.pending_since =
            Some(Instant::now() - (FRAME_STALL_WATCHDOG + Duration::from_secs(1)));
        assert!(matches!(decoder.poll_frame(), Err(VideoError::Timeout(_))));
        assert_reaped(pid);
        assert!(matches!(decoder.poll_frame().unwrap(), DecodePoll::Eof));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn late_cpu_frame_within_stall_watchdog_is_still_published() {
        let metadata = "#tb 0: 1/1000\n#dimensions 0: 2x2\n#sar 0: 1/1\n0, 0, 10, 40, 16, 0x0\n";
        let script = format!(
            "import os,time;time.sleep(0.3);os.write(2,{metadata:?}.encode());os.write(1,bytes([17])*16);time.sleep(30)"
        );
        let mut decoder = controlled(&script);
        let pid = decoder.process.as_ref().unwrap().child.id();
        decoder.pending_since = Some(Instant::now() - Duration::from_secs(6));

        let deadline = Instant::now() + Duration::from_secs(3);
        let result = loop {
            match decoder.poll_frame() {
                Ok(DecodePoll::Pending) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(1));
                }
                result => break result,
            }
        };
        assert!(matches!(result, Ok(DecodePoll::Frame(_))), "{result:?}");
        decoder.stop().unwrap();
        assert_reaped(pid);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cpu_decoder_without_frames_past_stall_watchdog_times_out() {
        let mut decoder = controlled("import time;time.sleep(60)");
        let pid = decoder.process.as_ref().unwrap().child.id();
        decoder.pending_since = Some(Instant::now() - Duration::from_secs(31));

        let result = decoder.poll_frame();
        assert!(
            matches!(result, Err(VideoError::Timeout("waiting for video frame"))),
            "{result:?}"
        );
        assert_reaped(pid);
        let result = decoder.poll_frame();
        assert!(matches!(result, Ok(DecodePoll::Eof)), "{result:?}");
    }

    #[cfg(unix)]
    #[test]
    fn truncated_pixels_are_error_instead_of_clean_eof() {
        let mut decoder = controlled("import os;os.write(1,b'abc')");
        let pid = decoder.process.as_ref().unwrap().child.id();
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            match decoder.poll_frame() {
                Err(VideoError::Protocol(_)) => break,
                Ok(DecodePoll::Pending) => thread::sleep(Duration::from_millis(2)),
                other => panic!("expected pending or truncated-frame error: {other:?}"),
            }
            assert!(
                Instant::now() < deadline,
                "truncated input did not terminate"
            );
        }
        assert_reaped(pid);
    }

    #[cfg(unix)]
    #[test]
    fn duplicate_pts_fail_after_valid_frame_without_corrupting_owned_pixels() {
        let mut decoder = controlled(
            "import os;os.write(2,b'#tb 0: 1/1000\\n#dimensions 0: 2x2\\n#sar 0: 1/1\\n0, 0, 10, 40, 16, 0x0\\n0, 0, 10, 40, 16, 0x0\\n');os.write(1,bytes([17])*32)",
        );
        let pid = decoder.process.as_ref().unwrap().child.id();
        let deadline = Instant::now() + Duration::from_secs(1);
        let first = loop {
            if let DecodePoll::Frame(frame) = decoder.poll_frame().unwrap() {
                break frame;
            }
            assert!(Instant::now() < deadline, "missing first controlled frame");
            thread::sleep(Duration::from_millis(1));
        };
        assert!(matches!(decoder.poll_frame(), Err(VideoError::Protocol(_))));
        assert_reaped(pid);
        assert_eq!(
            first.rgba, [17; 16],
            "returned pixels outlive decoder failure"
        );
    }
    #[cfg(unix)]
    fn drain(
        decoder: &mut Decoder,
        mut on_frame: impl FnMut(DecodePoll),
    ) -> Result<(), VideoError> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match decoder.poll_frame()? {
                DecodePoll::Pending => thread::sleep(Duration::from_millis(1)),
                DecodePoll::Eof => return Ok(()),
                frame => on_frame(frame),
            }
            if Instant::now() >= deadline {
                return Err(VideoError::Timeout("controlled drain"));
            }
        }
    }

    /// A controlled producer of 2x2 RGBA frames at the given millisecond PTS, each
    /// lasting 10 ms and filled with its index + 1.
    #[cfg(unix)]
    fn timed_frames(pts: &[i64]) -> Decoder {
        let lines: String = pts
            .iter()
            .map(|pts| format!("0, 0, {pts}, 10, 16, 0x0\n"))
            .collect();
        let metadata = format!("#tb 0: 1/1000\n#dimensions 0: 2x2\n#sar 0: 1/1\n{lines}");
        controlled(&format!(
            "import os;os.write(2,{metadata:?}.encode());os.write(1,b''.join(bytes([i+1])*16 for i in range({})))",
            pts.len()
        ))
    }

    #[cfg(unix)]
    #[test]
    fn looping_process_maps_each_loop_back_and_marks_its_start() {
        let mut decoder = timed_frames(&[100, 110, 120, 130, 140, 150, 160]);
        decoder.looping = Some(LoopPeriod {
            ticks: 30,
            timebase: (1, 1000),
        });
        let mut frames = Vec::new();
        drain(&mut decoder, |event| {
            let DecodePoll::Frame(frame) = event else {
                panic!("RGBA frames only")
            };
            frames.push((
                frame.pts.as_millis(),
                frame.source_pts / 1_000_000,
                frame.rgba[0],
            ));
        })
        .unwrap();
        assert_eq!(
            frames,
            [
                (0, 100, 1),
                (10, 110, 2),
                (20, 120, 3),
                (0, 100, 4),
                (10, 110, 5),
                (20, 120, 6),
                (0, 100, 7),
            ]
        );
        assert_eq!(decoder.cycle, 2);
        assert!(!decoder.loop_broken);
    }

    #[cfg(unix)]
    #[test]
    fn looping_wrap_is_reported_once_with_the_first_frame_of_the_loop() {
        let mut decoder = timed_frames(&[0, 10, 20, 30, 40]);
        decoder.looping = Some(LoopPeriod {
            ticks: 30,
            timebase: (1, 1000),
        });
        let mut wraps = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match decoder.poll_frame().unwrap() {
                DecodePoll::Pending => thread::sleep(Duration::from_millis(1)),
                DecodePoll::Eof => break,
                _ => wraps.push(decoder.take_wrap()),
            }
            assert!(Instant::now() < deadline);
        }
        assert_eq!(wraps, [false, false, false, true, false]);
    }

    #[cfg(unix)]
    #[test]
    fn looping_process_that_disagrees_with_its_period_ends_at_the_boundary() {
        for pts in [[0, 10, 20, 35], [0, 10, 20, 15]] {
            let mut decoder = timed_frames(&pts);
            decoder.looping = Some(LoopPeriod {
                ticks: 30,
                timebase: (1, 1000),
            });
            let pid = decoder.process.as_ref().unwrap().child.id();
            let mut shown = Vec::new();
            drain(&mut decoder, |event| {
                if let DecodePoll::Frame(frame) = event {
                    shown.push(frame.pts.as_millis());
                }
            })
            .unwrap();
            assert_eq!(shown, [0, 10, 20], "{pts:?}");
            assert!(decoder.loop_broken, "{pts:?}");
            assert_eq!(decoder.measured_period(), None);
            assert_reaped(pid);
        }
    }

    #[cfg(unix)]
    #[test]
    fn looping_process_in_another_timebase_ends_before_its_first_frame() {
        let mut decoder = timed_frames(&[0, 10]);
        decoder.looping = Some(LoopPeriod {
            ticks: 30,
            timebase: (1, 90_000),
        });
        let mut shown = 0;
        drain(&mut decoder, |_| shown += 1).unwrap();
        assert_eq!(shown, 0);
        assert!(decoder.loop_broken);
    }

    #[cfg(unix)]
    #[test]
    fn only_a_clean_pass_from_the_first_frame_measures_the_loop() {
        let mut decoder = timed_frames(&[100, 110, 125]);
        drain(&mut decoder, |_| {}).unwrap();
        assert_eq!(
            decoder.measured_period(),
            Some(LoopPeriod {
                ticks: 35,
                timebase: (1, 1000),
            })
        );
        let mut seeked = timed_frames(&[100, 110]);
        seeked.seek = Some(100_000_000);
        drain(&mut seeked, |_| {}).unwrap();
        assert_eq!(seeked.measured_period(), None);
        let mut short = timed_frames(&[100, 110, 125]);
        short.info.packets = Some(4);
        drain(&mut short, |_| {}).unwrap();
        assert_eq!(
            short.measured_period(),
            None,
            "a packet decoded to no frame"
        );
        let mut counted = timed_frames(&[100, 110, 125]);
        counted.info.packets = Some(3);
        drain(&mut counted, |_| {}).unwrap();
        assert!(counted.measured_period().is_some());
        let mut unfinished = timed_frames(&[100]);
        assert_eq!(unfinished.measured_period(), None);
        unfinished.stop().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn pooled_frames_keep_held_bytes_and_reuse_only_dropped_storage() {
        // Four 2x2 RGBA frames, each filled with a distinct byte value.
        let mut decoder = controlled(
            "import os;os.write(2,b'#tb 0: 1/1000\\n#dimensions 0: 2x2\\n#sar 0: 1/1\\n'+b''.join(b'0, 0, %d, 10, 16, 0x0\\n' % (i*10) for i in range(4)));os.write(1,b''.join(bytes([i+1])*16 for i in range(4)))",
        );
        let pid = decoder.process.as_ref().unwrap().child.id();
        let mut held = Vec::new();
        let mut dropped = Vec::new();
        drain(&mut decoder, |event| {
            let DecodePoll::Frame(frame) = event else {
                panic!("RGBA controlled decoder published {event:?}");
            };
            let index = (frame.pts.as_millis() / 10) as usize;
            assert_eq!(frame.rgba, [index as u8 + 1; 16], "frame {index}");
            if index < 2 {
                // Held storage is never handed back to the decoder while readable.
                assert!(
                    held.iter()
                        .all(|h: &VideoFrame| h.rgba.as_ptr() != frame.rgba.as_ptr())
                );
                held.push(frame);
            } else {
                dropped.push(frame.rgba.as_ptr());
                drop(frame);
            }
        })
        .unwrap();
        assert_reaped(pid);
        for (index, frame) in held.iter().enumerate() {
            assert_eq!(
                frame.rgba,
                [index as u8 + 1; 16],
                "held frame {index} overwritten"
            );
        }
        // Frame 3 is decoded into frame 2's storage, returned when frame 2 was dropped.
        assert_eq!(dropped[0], dropped[1]);
        assert!(held.iter().all(|h| h.rgba.as_ptr() != dropped[0]));
    }

    #[cfg(unix)]
    #[test]
    fn nv12_payload_sampling_detects_persistent_desync_at_the_next_sample() {
        // 2x2 NV12 frames of 6 bytes; frame 1 carries a wrong checksum that is
        // not sampled, frame CHECKSUM_INTERVAL carries one that is.
        let interval = frame::CHECKSUM_INTERVAL;
        let script = format!(
            r#"import os,zlib
n={count}
lines=['#tb 0: 1/1000','#dimensions 0: 2x2','#sar 0: 1/1']
for i in range(n):
    p=bytes([i % 251])*6
    crc=zlib.adler32(p,0) & 0xffffffff
    if i in (1,{interval}): crc ^= 1
    # Padding keeps one 512-byte stderr read below the 16 queued-packet limit.
    lines.append('0, 0, %d, 10, 6,%s0x%08x' % (i*10,' '*80,crc))
os.write(2,('\n'.join(lines)+'\n').encode())
os.write(1,b''.join(bytes([i % 251])*6 for i in range(n)))
"#,
            count = interval + 2
        );
        let mut decoder = controlled(&script);
        decoder.output = DecodeOutput::NV12_BT709_LIMITED;
        let pid = decoder.process.as_ref().unwrap().child.id();
        let mut published = 0_u64;
        let result = drain(&mut decoder, |event| {
            let DecodePoll::Yuv420Frame(frame) = event else {
                panic!("NV12 controlled decoder published {event:?}");
            };
            assert_eq!(frame.bytes, [(published % 251) as u8; 6]);
            published += 1;
        });
        decoder.stop().unwrap();
        assert_reaped(pid);
        assert!(matches!(
            result,
            Err(VideoError::Protocol("YUV 4:2:0 framecrc checksum mismatch"))
        ));
        assert_eq!(
            published, interval,
            "frames before the failing sample are published"
        );
    }

    #[cfg(unix)]
    #[test]
    fn nv12_owned_pipe_checks_payload_crc_pts_eof_and_rejects_corruption() {
        for corrupt in [false, true] {
            let script = format!(
                r#"import os,zlib
p=bytes(range(12))
crc=zlib.adler32(p,0) & 0xffffffff
if {corrupt}: crc ^= 1
os.write(2,('#tb 0: 1/1000\n#dimensions 0: 4x2\n#sar 0: 1/1\n0, 0, -20, 20, 12, 0x%08x\n0, 0, 0, 20, 12, 0x%08x\n' % (crc,crc)).encode())
os.write(1,p+p)
"#,
                corrupt = if corrupt { "True" } else { "False" }
            );
            let mut decoder = controlled(&script);
            decoder.output = DecodeOutput::NV12_BT709_LIMITED;
            decoder.info.width = 4;
            decoder.info.height = 2;
            let pid = decoder.process.as_ref().unwrap().child.id();
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut frames = Vec::new();
            let result = loop {
                match decoder.poll_frame() {
                    Ok(DecodePoll::Yuv420Frame(frame)) => frames.push(frame),
                    Ok(DecodePoll::Pending) => thread::sleep(Duration::from_millis(1)),
                    Ok(DecodePoll::Eof) => break Ok(()),
                    Ok(DecodePoll::Frame(_) | DecodePoll::DmabufFrame(_)) => {
                        break Err(VideoError::Protocol("wrong output mode"));
                    }
                    Err(error) => break Err(error),
                }
                if Instant::now() >= deadline {
                    break Err(VideoError::Timeout("controlled NV12"));
                }
            };
            let stopped = decoder.stop();
            stopped.unwrap();
            assert_reaped(pid);
            if corrupt {
                assert!(matches!(
                    result,
                    Err(VideoError::Protocol("YUV 4:2:0 framecrc checksum mismatch"))
                ));
            } else {
                result.unwrap();
                assert_eq!(frames.len(), 2);
                for (index, frame) in frames.iter().enumerate() {
                    frame.validate().unwrap();
                    assert_eq!(frame.bytes, (0_u8..12).collect::<Vec<_>>());
                    assert_eq!(frame.pts, Duration::from_millis(index as u64 * 20));
                    assert_eq!(frame.source_pts, -20_000_000 + index as i64 * 20_000_000);
                    assert_eq!(frame.duration, Duration::from_millis(20));
                }
            }
        }
    }
}
