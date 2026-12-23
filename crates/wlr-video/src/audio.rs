//! Owned FFmpeg PCM decode; no audio device or callback is touched here.
use crate::{
    VideoError,
    prepare::PrepareStage,
    probe,
    process::{self, Process, read_available},
};
use serde_json::Value;
use std::{
    fs::File,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Metadata of the first audio stream. Source timestamps may precede zero.
#[derive(Debug, Clone)]
pub struct AudioInfo {
    /// Codec selected by the demuxer.
    pub codec: String,
    /// Original sample rate before conversion.
    pub source_rate: u32,
    /// Original channel count before stereo downmix.
    pub source_channels: u32,
    /// Stream header start in nanoseconds; actual block timestamps are authoritative.
    pub header_start_ns: Option<i64>,
    /// Header duration is a resync hint; actual decoded EOF remains authoritative.
    pub source_duration: Option<Duration>,
}
/// Explicit absence is distinct from successful PCM decoding.
#[derive(Debug)]
pub enum AudioSource {
    NoAudio,
    Decoder(AudioDecoder),
}
/// One bounded, interleaved 48 kHz stereo block.
#[derive(Debug)]
pub struct AudioBlock {
    /// Finite samples in [-1,1], at most 480 stereo frames.
    pub samples: Vec<f32>,
    /// Absolute source presentation timestamp in nanoseconds, including negative lead.
    pub source_pts_ns: i64,
}
/// Explicit owned-worker faults for downstream integration regression tests only.
#[cfg(feature = "test-support")]
#[derive(Debug, Clone, Copy)]
pub enum AudioTestFault {
    /// The actual replacement decoder worker panics before its join is consumed.
    DecoderPanic,
    /// The actual replacement worker reports fatal process retirement failure.
    DecoderCleanup,
    /// First retirement times out on a real blocked worker, then releases it for retry.
    DecoderTimeout,
    /// A queued operational decode error accompanies successful worker retirement.
    OperationalDecode,
}
/// Nonblocking decode result. EOF persists until restart.
#[derive(Debug)]
pub enum AudioPoll {
    Pending,
    Block(AudioBlock),
    Eof,
}
type Event = Result<AudioPoll, VideoError>;
const AUDIO_FORMATS: &str = "wav,mp3,ogg,flac,aac,mov,matroska,webm,avi";
// Under swap and I/O pressure a live FFmpeg audio decoder can go more than five
// seconds without output. Playback covers a late block itself: an underrun
// silences audio, the picture keeps the session clock and the audio path resumes
// at the picture's position. Thirty seconds, as for video frames, retires only a
// hung decoder; process exit and decode errors still fail at once.
const AUDIO_DECODE_STALL_WATCHDOG: Duration = Duration::from_secs(30);
/// Owns the input, a bounded 100 ms queue and one cancellable decode worker.
#[derive(Debug)]
pub struct AudioDecoder {
    input: File,
    info: AudioInfo,
    receiver: Receiver<Event>,
    cancelled: Arc<AtomicBool>,
    worker: Option<JoinHandle<Result<(), VideoError>>>,
    eof: bool,
    cleanup_fault: Option<Arc<str>>,
    retiring_since: Option<Instant>,
    #[cfg(feature = "test-support")]
    injected_timeout: Option<SyncSender<()>>,
    #[cfg(feature = "test-support")]
    delivery_not_before: Option<Instant>,
    #[cfg(test)]
    test_probe: Option<Box<TestProbe>>,
    /// Test latencies on a shared clock of producer media frames (one box, so
    /// the decoder stays as small as without them).
    #[cfg(test)]
    test_hooks: Option<Box<TestHooks>>,
}
#[cfg(test)]
#[derive(Debug, Default)]
struct TestHooks {
    /// Start latency: no block before the clock reaches this frame (models a
    /// slow cold FFmpeg start).
    release_at: Option<(Arc<std::sync::atomic::AtomicU64>, u64)>,
    /// Exit latency, see [`AudioDecoder::hold_eof`].
    eof_hold: Option<EofHold>,
    /// Decode failures still to report, see [`AudioDecoder::fail_polls`].
    failures: u32,
    /// See [`AudioDecoder::never_late`].
    never_late: bool,
}
/// EOF reaches the owner only `delay` frames after it arrived, at `due`
/// (models an FFmpeg that wrote everything but is slow to exit).
#[cfg(test)]
#[derive(Debug)]
struct EofHold {
    clock: Arc<std::sync::atomic::AtomicU64>,
    delay: u64,
    due: Option<u64>,
}
impl AudioDecoder {
    /// Probe a securely opened regular file, retaining the handle rather than its pathname.
    /// # Errors
    /// Invalid media, resource limits, unavailable tools or worker creation failures.
    pub fn open(input: File) -> Result<AudioSource, VideoError> {
        Self::open_cancellable(input, &crate::PrepareCancel::new())
    }
    /// Probe within a shared overall preparation deadline/cancellation owner.
    /// # Errors
    /// Cancellation, overall timeout, invalid media or worker creation failure.
    /// A failed probe retains its child in local quarantine until actual reap;
    /// this exceptional path can exceed the normal deadline and belongs on a
    /// preparation worker, never the output actor or UI thread.
    pub fn open_cancellable(
        input: File,
        control: &crate::PrepareCancel,
    ) -> Result<AudioSource, VideoError> {
        Self::open_owned_cancellable(input, control).map_err(process::OwnedProcessFailure::finish)
    }

    pub(crate) fn open_owned_cancellable(
        input: File,
        control: &crate::PrepareCancel,
    ) -> Result<AudioSource, process::OwnedProcessFailure> {
        control.check_stage(
            PrepareStage::Probe,
            Instant::now(),
            format_args!("owner=none"),
        )?;
        probe::local_file(&input)?;
        let ffprobe = crate::tools::ffprobe()?;
        let output = process::capture_owned_controlled(
            Command::new(ffprobe).args([
                "-v",
                "error",
                "-max_alloc",
                "67108864",
                "-threads",
                "1",
                "-probesize",
                "8388608",
                "-analyzeduration",
                "2000000",
                "-protocol_whitelist",
                "file,pipe",
                "-format_whitelist",
                AUDIO_FORMATS,
                "-select_streams",
                "a:0",
                "-show_entries",
                "stream=codec_name,sample_rate,channels,start_time,duration",
                "-of",
                "json",
                "-i",
                crate::ffmpeg_input::stdin_path()?,
            ]),
            &input,
            control,
        )?;
        let Some(info) = parse_info(&output)? else {
            return Ok(AudioSource::NoAudio);
        };
        #[cfg(test)]
        let (observer, seen) = test_observer();
        #[cfg(test)]
        let (receiver, cancelled, worker) =
            spawn_inner(input.try_clone()?, None, Some(Arc::clone(&observer)))?;
        #[cfg(not(test))]
        let (receiver, cancelled, worker) = spawn(input.try_clone()?)?;
        Ok(AudioSource::Decoder(Self {
            input,
            info,
            receiver,
            cancelled,
            worker: Some(worker),
            eof: false,
            cleanup_fault: None,
            retiring_since: None,
            #[cfg(feature = "test-support")]
            injected_timeout: None,
            #[cfg(feature = "test-support")]
            delivery_not_before: None,
            #[cfg(test)]
            test_probe: Some(Box::new(TestProbe { observer, seen })),
            #[cfg(test)]
            test_hooks: None,
        }))
    }
    pub(crate) fn check_preparation(
        &self,
        control: &crate::PrepareCancel,
        stage: PrepareStage,
        started: Instant,
    ) -> Result<(), VideoError> {
        control.check_stage(
            stage,
            started,
            format_args!(
                "owner=decoder worker_present={} worker_finished={} eof={} cleanup_fault={}",
                self.worker.is_some(),
                self.worker.as_ref().is_some_and(JoinHandle::is_finished),
                self.eof,
                self.cleanup_fault.is_some(),
            ),
        )
    }

    #[cfg(test)]
    pub(crate) fn wait_payload_full_after(&self, accepted: usize) -> usize {
        let probe = self.test_probe.as_ref().expect("real decoder observer");
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let (_, count, samples) = probe
                .seen
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("real PCM queue never filled");
            if count >= accepted {
                assert_eq!(samples, 960);
                return count;
            }
        }
    }
    /// Validated first audio stream metadata.
    pub fn info(&self) -> &AudioInfo {
        &self.info
    }
    /// Container duration in 48 kHz output frames: a hint for timing only,
    /// never an exact cycle length.
    #[must_use]
    pub fn length_hint_frames(&self) -> Option<u64> {
        self.info
            .source_duration
            .map(|duration| (duration.as_nanos() * 48_000 / 1_000_000_000) as u64)
    }
    /// Poll without waiting for decoder I/O or queue space.
    /// # Errors
    /// Explicit decode/protocol failure; the owned worker is stopped before returning.
    pub fn poll_block(&mut self) -> Result<AudioPoll, VideoError> {
        if let Some(fault) = &self.cleanup_fault {
            return Err(VideoError::Cleanup(Arc::clone(fault)));
        }
        if self.eof {
            return Ok(AudioPoll::Eof);
        }
        #[cfg(test)]
        if let Some(hooks) = self.test_hooks.as_deref_mut() {
            if hooks.failures > 0 {
                hooks.failures -= 1;
                self.stop()
                    .map_err(|error| VideoError::Cleanup(error.to_string().into()))?;
                return Err(VideoError::Backend("ffmpeg", Some(1)));
            }
            if let Some(hold) = &hooks.eof_hold
                && let Some(due) = hold.due
            {
                if hold.clock.load(Ordering::Acquire) < due {
                    return Ok(AudioPoll::Pending);
                }
                hooks.eof_hold = None;
                self.stop()
                    .map_err(|error| VideoError::Cleanup(error.to_string().into()))?;
                return Ok(AudioPoll::Eof);
            }
            if let Some((clock, at)) = &hooks.release_at {
                if clock.load(Ordering::Acquire) < *at {
                    return Ok(AudioPoll::Pending);
                }
                hooks.release_at = None;
            }
        }
        #[cfg(feature = "test-support")]
        if let Some(at) = self.delivery_not_before {
            if Instant::now() < at {
                return Ok(AudioPoll::Pending);
            }
            self.delivery_not_before = None;
        }
        match self.next_event() {
            #[cfg(test)]
            Ok(Ok(AudioPoll::Eof))
                if self
                    .test_hooks
                    .as_ref()
                    .is_some_and(|hooks| hooks.eof_hold.is_some()) =>
            {
                let hooks = self.test_hooks.as_deref_mut().expect("checked hooks");
                let hold = hooks.eof_hold.as_mut().expect("checked EOF hold");
                hold.due = Some(hold.clock.load(Ordering::Acquire) + hold.delay);
                Ok(AudioPoll::Pending)
            }
            Ok(Ok(AudioPoll::Eof)) => {
                self.stop()
                    .map_err(|error| VideoError::Cleanup(error.to_string().into()))?;
                Ok(AudioPoll::Eof)
            }
            Ok(Ok(block)) => Ok(block),
            Ok(Err(error)) => {
                self.stop()
                    .map_err(|error| VideoError::Cleanup(error.to_string().into()))?;
                Err(error)
            }
            Err(TryRecvError::Empty) => Ok(AudioPoll::Pending),
            Err(TryRecvError::Disconnected) => {
                self.stop()
                    .map_err(|error| VideoError::Cleanup(error.to_string().into()))?;
                Err(VideoError::Protocol("audio worker exited without EOF"))
            }
        }
    }
    /// The worker's next event if it is already queued; under
    /// [`Self::never_late`] the poll waits for it.
    fn next_event(&self) -> Result<Event, TryRecvError> {
        #[cfg(test)]
        if self
            .test_hooks
            .as_deref()
            .is_some_and(|hooks| hooks.never_late)
        {
            return self
                .receiver
                .recv()
                .map_err(|mpsc::RecvError| TryRecvError::Disconnected);
        }
        self.receiver.try_recv()
    }
    /// Test hook: FFmpeg is never late on a test clock. A poll waits for the
    /// worker's next event instead of reporting `Pending`, so a real start or
    /// decode takes no clock time however loaded the machine is; latency is
    /// only what [`Self::delay_start_until`] models. Kept across restarts.
    #[cfg(test)]
    pub(crate) fn never_late(&mut self) {
        self.test_hooks.get_or_insert_default().never_late = true;
    }
    /// Test hook: withhold every block until `clock` reaches `frame`.
    #[cfg(test)]
    pub(crate) fn delay_start_until(
        &mut self,
        clock: Arc<std::sync::atomic::AtomicU64>,
        frame: u64,
    ) {
        self.test_hooks.get_or_insert_default().release_at = Some((clock, frame));
    }
    /// Test hook: the next `count` polls fail as a crashed FFmpeg does, each
    /// after reaping the worker; a restart or seek keeps the remaining count.
    #[cfg(test)]
    pub(crate) fn fail_polls(&mut self, count: u32) {
        self.test_hooks.get_or_insert_default().failures = count;
    }
    /// Test hook: deliver EOF only `delay` frames of `clock` after it arrived.
    #[cfg(test)]
    pub(crate) fn hold_eof(&mut self, clock: Arc<std::sync::atomic::AtomicU64>, delay: u64) {
        self.test_hooks.get_or_insert_default().eof_hold = Some(EofHold {
            clock,
            delay,
            due: None,
        });
    }
    #[cfg(feature = "test-support")]
    pub(crate) fn delay_reads_for(&mut self, delay: Duration) -> Result<(), VideoError> {
        if delay > Duration::from_secs(1) {
            return Err(VideoError::Limit("test audio delivery delay"));
        }
        self.delivery_not_before = Some(Instant::now() + delay);
        Ok(())
    }
    #[cfg(feature = "test-support")]
    pub(crate) fn inject_test_fault(&mut self, fault: AudioTestFault) -> Result<(), VideoError> {
        // Retire the real original worker/FFmpeg before changing any owner state.
        self.stop()?;
        let (sender, receiver) = mpsc::sync_channel(10);
        if matches!(
            fault,
            AudioTestFault::OperationalDecode | AudioTestFault::DecoderTimeout
        ) {
            sender
                .send(Err(VideoError::Protocol(
                    "injected operational audio decode failure",
                )))
                .map_err(|_| VideoError::Protocol("test fault channel disconnected"))?;
        }
        let (release, wait) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("audio-test-fault".into())
            .spawn(move || {
                drop(sender);
                match fault {
                    AudioTestFault::DecoderPanic => panic!("injected owned audio decoder panic"),
                    AudioTestFault::DecoderCleanup => Err(VideoError::Cleanup(
                        "injected audio decoder cleanup failure".into(),
                    )),
                    AudioTestFault::OperationalDecode => Ok(()),
                    AudioTestFault::DecoderTimeout => {
                        wait.recv().map_err(|_| {
                            VideoError::Protocol("test timeout release disconnected")
                        })?;
                        Ok(())
                    }
                }
            })?;
        self.receiver = receiver;
        self.cancelled = Arc::new(AtomicBool::new(false));
        self.worker = Some(worker);
        self.eof = false;
        if matches!(fault, AudioTestFault::DecoderTimeout) {
            self.injected_timeout = Some(release);
            return Ok(());
        }
        drop(release);
        // Make the first downstream poll observe the injected result deterministically,
        // retaining the actual JoinHandle for production stop/retirement to consume.
        let deadline = Instant::now() + Duration::from_secs(1);
        while !self
            .worker
            .as_ref()
            .expect("installed fault worker")
            .is_finished()
        {
            if Instant::now() >= deadline {
                return Err(VideoError::Timeout("preparing audio test fault"));
            }
            thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }
    /// Seek to an absolute source PTS, decoding/resampling on the worker.
    /// # Errors
    /// Explicit retirement, seek or worker creation failure. Beyond EOF is clean EOF.
    pub fn seek_to_source(&mut self, source_pts_ns: i64) -> Result<(), VideoError> {
        self.stop()?;
        #[cfg(test)]
        if let Some(probe) = &self.test_probe {
            while probe.seen.try_recv().is_ok() {}
            probe.observer.accepted.store(0, Ordering::Relaxed);
        }
        let (receiver, cancelled, worker) = spawn_inner(
            self.input.try_clone()?,
            Some(AudioSeek {
                source_pts: source_pts_ns,
                header_start: self.info.header_start_ns.unwrap_or(0),
            }),
            #[cfg(test)]
            self.test_probe
                .as_ref()
                .map(|probe| Arc::clone(&probe.observer)),
        )?;
        self.receiver = receiver;
        self.cancelled = cancelled;
        self.worker = Some(worker);
        self.eof = false;
        self.retiring_since = None;
        Ok(())
    }
    pub(crate) fn retirement_pending(&self) -> bool {
        // Finished is not joined: only consuming JoinHandle discharges ownership.
        self.worker.is_some()
    }
    pub(crate) fn retirement_started(&self) -> Option<Instant> {
        self.retiring_since
    }
    #[cfg(test)]
    pub(crate) fn worker_finished(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }
    /// Cancel without waiting; true means the actual worker has been joined.
    /// # Errors
    /// Sticky cleanup failure or a one-second retirement deadline (ownership retained).
    /// Explicit retries still join finished workers after a prior cleanup failure.
    pub fn poll_stop(&mut self) -> Result<bool, VideoError> {
        self.eof = true;
        self.cancelled.store(true, Ordering::Release);
        let since = *self.retiring_since.get_or_insert_with(Instant::now);
        if self.worker.as_ref().is_some_and(|w| !w.is_finished()) {
            if since.elapsed() >= Duration::from_secs(1) {
                self.cleanup_fault
                    .get_or_insert_with(|| "audio retirement deadline".into());
            }
            return match &self.cleanup_fault {
                Some(fault) => Err(VideoError::Cleanup(Arc::clone(fault))),
                None => Ok(false),
            };
        }
        self.stop_with_timeout(Duration::ZERO)?;
        Ok(true)
    }
    /// Restart the same retained source, with the same original source timestamps.
    /// # Errors
    /// Bounded shutdown or worker creation failure.
    pub fn restart(&mut self) -> Result<(), VideoError> {
        self.stop()?;
        probe::local_file(&self.input)?;
        let (receiver, cancelled, worker) = spawn(self.input.try_clone()?)?;
        self.receiver = receiver;
        self.cancelled = cancelled;
        self.worker = Some(worker);
        self.eof = false;
        Ok(())
    }
    /// A second, independent decoder of the same retained source from its first frame.
    ///
    /// Only the worker is started here; FFmpeg starts on it, decodes ahead into the
    /// bounded 100 ms queue and then waits on it. A looping owner keeps one as a
    /// standby so a loop boundary never waits for a cold FFmpeg start.
    /// # Errors
    /// Source handle duplication or worker creation failure.
    pub fn respawn(&self) -> Result<Self, VideoError> {
        probe::local_file(&self.input)?;
        let input = self.input.try_clone()?;
        let (receiver, cancelled, worker) = spawn(input.try_clone()?)?;
        Ok(Self {
            input,
            info: self.info.clone(),
            receiver,
            cancelled,
            worker: Some(worker),
            eof: false,
            cleanup_fault: None,
            retiring_since: None,
            #[cfg(feature = "test-support")]
            injected_timeout: None,
            #[cfg(feature = "test-support")]
            delivery_not_before: None,
            #[cfg(test)]
            test_probe: None,
            #[cfg(test)]
            test_hooks: None,
        })
    }
    /// Cancel queued work, reap the owned child and join within one second.
    /// # Errors
    /// Fatal worker/cleanup failures remain sticky as [`VideoError::Cleanup`].
    /// A worker completion timeout retains ownership and permits a later retry.
    pub fn stop(&mut self) -> Result<(), VideoError> {
        #[cfg(feature = "test-support")]
        if let Some(release) = self.injected_timeout.take() {
            let result = self.stop_with_timeout(Duration::ZERO);
            let _ = release.send(());
            return result;
        }
        self.stop_with_timeout(Duration::from_secs(1))
    }
    pub(crate) fn stop_with_timeout(&mut self, timeout: Duration) -> Result<(), VideoError> {
        #[cfg(feature = "test-support")]
        {
            self.delivery_not_before = None;
        }
        self.eof = true;
        self.cancelled.store(true, Ordering::Release);
        let since = *self.retiring_since.get_or_insert_with(Instant::now);
        let deadline = (since + Duration::from_secs(1)).min(Instant::now() + timeout);
        if let Some(worker) = &self.worker {
            while !worker.is_finished() {
                if Instant::now() >= deadline {
                    let fault = self
                        .cleanup_fault
                        .get_or_insert_with(|| "joining audio decoder deadline".into());
                    return Err(VideoError::Cleanup(Arc::clone(fault)));
                }
                thread::sleep(Duration::from_millis(1));
            }
        }
        while self.receiver.try_recv().is_ok() {}
        let result = self
            .worker
            .take()
            .map(|worker| {
                worker
                    .join()
                    .unwrap_or(Err(VideoError::Protocol("audio worker panicked")))
            })
            .unwrap_or(Ok(()));
        if let Err(error) = result {
            self.cleanup_fault
                .get_or_insert_with(|| error.to_string().into());
        }
        match &self.cleanup_fault {
            Some(fault) => Err(VideoError::Cleanup(Arc::clone(fault))),
            None => {
                self.retiring_since = None;
                Ok(())
            }
        }
    }
}
impl Drop for AudioDecoder {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}
/// Decoders a [`LoopStandby`] keeps draining at once; see [`LoopStandby::hand_over`].
const MAX_DRAINING: usize = 2;
/// How far before the end of a cycle (48 kHz frames) the next cycle's decoder
/// starts: 10 s (decision `audio/loop-boundary-last-block-swap`). A cold FFmpeg start under swap took more than
/// the 2.4 s reserve (decision `audio/looped-source-spare-decoder`) and an exit stalled 2-6 s on the live desk;
/// 10 s is four times that floor and beyond the 5 s no-progress watchdog,
/// yet the standby no longer idles (and swaps out) for the rest of the cycle.
pub const LOOP_STANDBY_LEAD_FRAMES: u64 = 480_000;
/// Whether the next cycle's decoder should be running at `position` frames
/// into a cycle of `length` frames with this `lead`. An unknown length, or a
/// cycle no longer than twice the lead, keeps it running for the whole cycle:
/// the saving is small and a short cycle leaves no room for a late start.
#[must_use]
pub fn loop_standby_due(position: u64, length: Option<u64>, lead: u64) -> bool {
    length.is_none_or(|length| {
        length <= lead.saturating_mul(2) || length.saturating_sub(position) <= lead
    })
}
/// The next cycle of a looping decoder, started from the first frame ahead of time.
///
/// It starts [`LOOP_STANDBY_LEAD_FRAMES`] before the end of the cycle
/// ([`Self::keep`]). Its FFmpeg fills its 100 ms queue and waits on it, so a loop boundary only
/// swaps owners ([`Self::take_over`]) and never waits for a cold start. When
/// the owner knows the cycle length, [`Self::hand_over`] swaps right after the
/// last block, without waiting for the EOF of the previous decoder (that is,
/// for its FFmpeg to exit); the previous decoder drains here to its EOF
/// ([`Self::poll_draining`]). The owner retires them with its current decoder:
/// `poll_stop`, `retirement_pending`, `retirement_started` and `stop` here
/// cover the standby and the draining decoders only.
#[derive(Debug, Default)]
pub(crate) struct LoopStandby {
    next: Option<AudioDecoder>,
    /// Previous cycles' decoders after [`Self::hand_over`], until their EOF.
    draining: Vec<AudioDecoder>,
    /// Start latency of every decoder started here, in producer media frames of
    /// a shared test clock (see [`AudioDecoder::delay_start_until`]).
    #[cfg(test)]
    pub(crate) start_delay: Option<(Arc<std::sync::atomic::AtomicU64>, u64)>,
    /// Exit latency of every decoder started here (see [`AudioDecoder::hold_eof`]).
    #[cfg(test)]
    exit_delay: Option<(Arc<std::sync::atomic::AtomicU64>, u64)>,
    /// Test override of [`LOOP_STANDBY_LEAD_FRAMES`].
    #[cfg(test)]
    pub(crate) lead: Option<u64>,
    /// Cycle position of every start through [`Self::keep`] (test record).
    #[cfg(test)]
    pub(crate) started_at: Vec<u64>,
    /// Playback rate of the owner in hundredths (0 reads as 1x): the lead is
    /// a cold-start budget in wall time, so above 1x it covers more media
    /// frames (decision `audio/rate-loop-standby-lead`).
    rate: u16,
}
impl LoopStandby {
    fn lead(&self) -> u64 {
        #[cfg(test)]
        if let Some(lead) = self.lead {
            return lead;
        }
        let rate = u64::from(self.rate.max(100));
        LOOP_STANDBY_LEAD_FRAMES * rate / 100
    }
    /// The owner plays at `hundredths / 100` of normal speed.
    pub(crate) fn set_rate(&mut self, hundredths: u16) {
        self.rate = hundredths;
    }
    /// A new decoder of `current`'s source at its first frame.
    fn spawn(&self, current: &AudioDecoder) -> Result<AudioDecoder, VideoError> {
        let decoder = current.respawn()?;
        #[cfg(test)]
        let decoder = {
            let mut decoder = decoder;
            self.delay(&mut decoder);
            decoder
        };
        Ok(decoder)
    }
    /// Apply the test start latency to a decoder started at the current test clock.
    #[cfg(test)]
    pub(crate) fn delay(&self, decoder: &mut AudioDecoder) {
        if let Some((clock, delay)) = &self.start_delay {
            let now = clock.load(Ordering::Acquire);
            decoder.delay_start_until(Arc::clone(clock), now + delay);
        }
        if let Some((clock, delay)) = &self.exit_delay {
            decoder.hold_eof(Arc::clone(clock), *delay);
        }
    }
    /// Hold the EOF of the running standby and of every later one.
    #[cfg(test)]
    pub(crate) fn hold_eof(&mut self, clock: Arc<std::sync::atomic::AtomicU64>, delay: u64) {
        if let Some(next) = self.next.as_mut() {
            next.hold_eof(Arc::clone(&clock), delay);
        }
        self.exit_delay = Some((clock, delay));
    }
    /// Start the standby of `current`'s source unless one is already running.
    /// # Errors
    /// Source handle duplication or worker creation failure.
    pub(crate) fn ensure(&mut self, current: &AudioDecoder) -> Result<(), VideoError> {
        if self.next.is_none() {
            self.next = Some(self.spawn(current)?);
        }
        Ok(())
    }
    /// Start the standby once `current` is `position` frames into a cycle of
    /// `length` frames and the end is within the lead ([`loop_standby_due`]).
    /// Call it as the position advances, after a boundary, seek or resume.
    /// # Errors
    /// Source handle duplication or worker creation failure.
    pub(crate) fn keep(
        &mut self,
        current: &AudioDecoder,
        position: u64,
        length: Option<u64>,
    ) -> Result<(), VideoError> {
        if self.next.is_some() || !loop_standby_due(position, length, self.lead()) {
            return Ok(());
        }
        #[cfg(test)]
        self.started_at.push(position);
        self.ensure(current)
    }
    /// Retire `current` and continue from the first frame on the standby, or on a
    /// new decoder when none was started. The next standby is the caller's choice.
    /// # Errors
    /// Retirement of `current`, or starting the replacement when no standby ran.
    pub(crate) fn take_over(&mut self, current: &mut AudioDecoder) -> Result<(), VideoError> {
        // A decoder at its EOF is already joined; one replaced before EOF is
        // retired here. Either way the old owner is gone before the swap.
        current.stop()?;
        *current = match self.next.take() {
            Some(next) => next,
            None => self.spawn(current)?,
        };
        Ok(())
    }
    /// Continue on the standby right after `current` delivered the last block
    /// of its cycle, before its EOF. `current` keeps draining here until that
    /// EOF, so an FFmpeg slow to exit holds no PCM back. Its no-progress
    /// watchdog ends each draining decoder within 5 s; past
    /// [`MAX_DRAINING`] of them (short loops) this returns false, as without a
    /// standby, and the caller waits for the EOF and uses [`Self::take_over`].
    pub(crate) fn hand_over(&mut self, current: &mut AudioDecoder) -> bool {
        if self.draining.len() >= MAX_DRAINING {
            return false;
        }
        let Some(next) = self.next.take() else {
            return false;
        };
        self.draining.push(std::mem::replace(current, next));
        true
    }
    /// Poll the draining decoders without waiting; each is dropped at its EOF.
    /// PCM past the measured cycle is discarded: the cycle already restarted.
    /// # Errors
    /// Its decode failure, as the current decoder would report it.
    pub(crate) fn poll_draining(&mut self) -> Result<(), VideoError> {
        let mut index = 0;
        'decoders: while index < self.draining.len() {
            for _ in 0..32 {
                match self.draining[index].poll_block()? {
                    AudioPoll::Pending => break,
                    AudioPoll::Block(_) => {}
                    AudioPoll::Eof => {
                        // At EOF the worker is joined: dropping it waits for nothing.
                        self.draining.swap_remove(index);
                        continue 'decoders;
                    }
                }
            }
            index += 1;
        }
        Ok(())
    }
    /// Cancel the standby and the draining decoders without waiting; true once
    /// all are joined (or absent).
    /// # Errors
    /// Sticky cleanup failure or the retirement deadline.
    pub(crate) fn poll_stop(&mut self) -> Result<bool, VideoError> {
        let mut result = self.next.as_mut().map_or(Ok(true), AudioDecoder::poll_stop);
        if matches!(result, Ok(true)) {
            // Joined: dropping it waits for nothing.
            self.next = None;
        }
        let mut index = 0;
        while index < self.draining.len() {
            match self.draining[index].poll_stop() {
                Ok(true) => {
                    self.draining.swap_remove(index);
                    continue;
                }
                Ok(false) => result = result.map(|_| false),
                Err(error) => {
                    if result.is_ok() {
                        result = Err(error);
                    }
                }
            }
            index += 1;
        }
        result
    }
    /// Cancel and join the standby and the draining decoders within one second.
    /// # Errors
    /// See [`AudioDecoder::stop`]; a failed decoder stays owned for a retry.
    pub(crate) fn stop(&mut self) -> Result<(), VideoError> {
        let mut draining = Ok(());
        self.draining.retain_mut(|decoder| match decoder.stop() {
            Ok(()) => false,
            Err(error) => {
                if draining.is_ok() {
                    draining = Err(error);
                }
                true
            }
        });
        self.next.as_mut().map_or(Ok(()), AudioDecoder::stop)?;
        self.next = None;
        draining
    }
    pub(crate) fn retirement_pending(&self) -> bool {
        self.next
            .iter()
            .chain(&self.draining)
            .any(AudioDecoder::retirement_pending)
    }
    pub(crate) fn retirement_started(&self) -> Option<Instant> {
        self.next
            .iter()
            .chain(&self.draining)
            .filter_map(AudioDecoder::retirement_started)
            .min()
    }
}
fn parse_info(output: &[u8]) -> Result<Option<AudioInfo>, VideoError> {
    let json: Value = serde_json::from_slice(output)?;
    let streams = json["streams"]
        .as_array()
        .ok_or(VideoError::Protocol("missing audio streams"))?;
    let Some(stream) = streams.first() else {
        return Ok(None);
    };
    let rate = stream["sample_rate"]
        .as_str()
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|r| (8000..=384000).contains(r))
        .ok_or(VideoError::Limit("audio sample rate"))?;
    let channels = stream["channels"]
        .as_u64()
        .filter(|c| (1..=8).contains(c))
        .ok_or(VideoError::Limit("audio channel count"))?;
    let header_start_ns = stream["start_time"].as_str().map(timestamp).transpose()?;
    Ok(Some(AudioInfo {
        codec: stream["codec_name"]
            .as_str()
            .unwrap_or("unknown")
            .to_owned(),
        source_rate: rate,
        source_channels: channels as u32,
        header_start_ns,
        source_duration: stream["duration"]
            .as_str()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|s| s.is_finite() && *s > 0. && *s < 604800.)
            .map(Duration::from_secs_f64),
    }))
}
fn timestamp(text: &str) -> Result<i64, VideoError> {
    let seconds = text
        .parse::<f64>()
        .map_err(|_| VideoError::Protocol("audio start time"))?;
    if !seconds.is_finite() || seconds.abs() > 604800.0 {
        return Err(VideoError::Limit("audio start time"));
    }
    Ok((seconds * 1e9).round() as i64)
}
#[derive(Debug, Clone, Copy)]
struct AudioSeek {
    source_pts: i64,
    header_start: i64,
}
type Spawned = (
    Receiver<Event>,
    Arc<AtomicBool>,
    JoinHandle<Result<(), VideoError>>,
);
fn spawn(input: File) -> Result<Spawned, VideoError> {
    spawn_inner(
        input,
        None,
        #[cfg(test)]
        None,
    )
}
fn spawn_inner(
    input: File,
    seek: Option<AudioSeek>,
    #[cfg(test)] observer: Option<Arc<TestObserver>>,
) -> Result<Spawned, VideoError> {
    let (sender, receiver) = mpsc::sync_channel(10);
    let cancelled = Arc::new(AtomicBool::new(false));
    let cancel_worker = Arc::clone(&cancelled);
    let worker = thread::Builder::new()
        .name("audio-decode".into())
        .spawn(move || {
            #[cfg(test)]
            if let Some(observer) = &observer {
                let tid = std::fs::read_link("/proc/thread-self")
                    .unwrap()
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .parse::<usize>()
                    .unwrap();
                observer.thread.store(tid, Ordering::Relaxed);
            }
            let result = decode(
                &input,
                &sender,
                &cancel_worker,
                seek,
                #[cfg(test)]
                observer.as_deref(),
            );
            if let Err(error) = result {
                if matches!(error, VideoError::Cleanup(_)) {
                    return Err(error);
                }
                deliver(
                    &sender,
                    Err(error),
                    &cancel_worker,
                    #[cfg(test)]
                    observer.as_deref(),
                );
            }
            Ok(())
        })?;
    Ok((receiver, cancelled, worker))
}
fn deliver(
    sender: &SyncSender<Event>,
    mut event: Event,
    cancel: &AtomicBool,
    #[cfg(test)] observer: Option<&TestObserver>,
) -> bool {
    loop {
        if cancel.load(Ordering::Acquire) {
            return false;
        }
        match sender.try_send(event) {
            Ok(()) => {
                #[cfg(test)]
                if let Some(observer) = observer {
                    observer.accepted.fetch_add(1, Ordering::Relaxed);
                }
                return true;
            }
            Err(TrySendError::Disconnected(_)) => return false,
            Err(TrySendError::Full(returned)) => {
                #[cfg(test)]
                if let Some(observer) = observer
                    && let Ok(AudioPoll::Block(block)) = &returned
                {
                    let _ = observer.full.try_send((
                        observer.child.load(Ordering::Relaxed),
                        observer.accepted.load(Ordering::Relaxed),
                        block.samples.len(),
                    ));
                }
                event = returned;
                thread::sleep(Duration::from_millis(1));
            }
        }
    }
}
fn decode(
    input: &File,
    sender: &SyncSender<Event>,
    cancel: &AtomicBool,
    seek: Option<AudioSeek>,
    #[cfg(test)] observer: Option<&TestObserver>,
) -> Result<(), VideoError> {
    let mut command = Command::new(crate::tools::ffmpeg()?);
    command.args([
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "quiet",
        "-xerror",
        "-max_alloc",
        "67108864",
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
        AUDIO_FORMATS,
        "-copyts",
    ]);
    if let Some(seek) = seek {
        let preroll =
            (i128::from(seek.source_pts) - i128::from(seek.header_start.max(0)) - 2_000_000_000)
                .max(0);
        command.args(["-ss", &format!("{:.9}", preroll as f64 / 1e9)]);
    }
    let filter = seek
        .map(|seek| {
            format!(
                "atrim=start={:.9},aresample=48000,asetnsamples=n=480:p=0",
                seek.source_pts as f64 / 1e9
            )
        })
        .unwrap_or_else(|| "aresample=48000,asetnsamples=n=480:p=0".into());
    command.args([
        "-i",
        crate::ffmpeg_input::stdin_path()?,
        "-map",
        "0:a:0",
        "-vn",
        "-sn",
        "-dn",
        "-af",
        &filter,
        "-ac",
        "2",
        "-ar",
        "48000",
        "-c:a",
        "pcm_f32le",
        "-f",
        "tee",
        "[f=f32le]pipe:1|[f=framecrc]pipe:2",
    ]);
    let mut process = Process::spawn(&mut command, input)?;
    #[cfg(test)]
    if let Some(observer) = observer {
        observer
            .child
            .store(process.child.id() as usize, Ordering::Relaxed);
    }
    let result = decode_inner(
        &mut process,
        sender,
        cancel,
        seek.is_some(),
        #[cfg(test)]
        observer,
    );
    // Keep the child on this thread until reap is confirmed. The JoinHandle owner
    // enforces its own deadline. A slow reap leaves the decode result intact.
    process
        .stop_until_reaped()
        .map_err(|error| VideoError::Cleanup(error.to_string().into()))?;
    result
}
fn decode_inner(
    process: &mut Process,
    sender: &SyncSender<Event>,
    cancel: &AtomicBool,
    allow_empty: bool,
    #[cfg(test)] observer: Option<&TestObserver>,
) -> Result<(), VideoError> {
    decode_since(
        process,
        sender,
        cancel,
        allow_empty,
        Instant::now(),
        #[cfg(test)]
        observer,
    )
}
/// Decode loop whose stall watchdog counts from `since`, the last observed progress.
fn decode_since(
    process: &mut Process,
    sender: &SyncSender<Event>,
    cancel: &AtomicBool,
    allow_empty: bool,
    mut since: Instant,
    #[cfg(test)] observer: Option<&TestObserver>,
) -> Result<(), VideoError> {
    let mut metadata = Vec::new();
    let mut pcm = Vec::new();
    let mut stdout_eof = false;
    let mut stderr_eof = false;
    let mut packet = None;
    let mut last_end = None;
    let mut count = 0;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut progressed = false;
        let mut buffer = [0; 3840];
        if pcm.len() < 3840
            && !stdout_eof
            && let Some(n) = read_available(&mut process.stdout, &mut buffer[..3840 - pcm.len()])?
        {
            stdout_eof = n == 0;
            pcm.extend_from_slice(&buffer[..n]);
            progressed |= n > 0;
        }
        if packet.is_none() && !stderr_eof {
            let mut byte = [0];
            for _ in 0..2048 {
                match read_available(&mut process.stderr, &mut byte)? {
                    Some(0) => {
                        stderr_eof = true;
                        break;
                    }
                    Some(_) if byte[0] == b'\n' => {
                        let line = std::str::from_utf8(&metadata)
                            .map_err(|_| VideoError::Protocol("audio metadata UTF8"))?;
                        if line.starts_with("#tb 0: ") && line != "#tb 0: 1/48000" {
                            return Err(VideoError::Protocol("audio timebase"));
                        }
                        if !line.starts_with('#') && !line.is_empty() {
                            let fields: Vec<_> = line.split(',').map(str::trim).collect();
                            if fields.len() != 6 || fields[0] != "0" {
                                return Err(VideoError::Protocol("audio packet"));
                            }
                            let value = |i: usize| {
                                fields[i]
                                    .parse::<i64>()
                                    .map_err(|_| VideoError::Protocol("audio packet integer"))
                            };
                            let pts = value(2)?;
                            let frames = value(3)?;
                            let bytes = value(4)?;
                            if !(1..=480).contains(&frames) || bytes != frames * 8 {
                                return Err(VideoError::Protocol("audio block size"));
                            }
                            if last_end.is_some_and(|end| pts != end) {
                                return Err(VideoError::Protocol("noncontiguous audio timestamps"));
                            }
                            packet = Some((pts, frames as usize));
                        }
                        metadata.clear();
                        progressed = true;
                        if packet.is_some() {
                            break;
                        }
                    }
                    Some(_) => {
                        if metadata.len() >= 1024 {
                            return Err(VideoError::Limit("audio metadata line"));
                        }
                        metadata.push(byte[0]);
                        progressed = true;
                    }
                    None => break,
                }
            }
        }
        if stdout_eof && packet.is_some_and(|(_, frames)| pcm.len() < frames * 8) {
            return Err(VideoError::Protocol("truncated audio block"));
        }
        if let Some((pts, frames)) = packet
            && pcm.len() >= frames * 8
        {
            let mut samples = pcm[..frames * 8]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes(*b))
                .collect::<Vec<_>>();
            normalize_pcm(&mut samples)?;
            let nanos = i128::from(pts) * 1_000_000_000 / 48000;
            let source_pts_ns =
                i64::try_from(nanos).map_err(|_| VideoError::Limit("audio timestamp"))?;
            if !deliver(
                sender,
                Ok(AudioPoll::Block(AudioBlock {
                    samples,
                    source_pts_ns,
                })),
                cancel,
                #[cfg(test)]
                observer,
            ) {
                return Ok(());
            }
            pcm.drain(..frames * 8);
            packet = None;
            last_end = pts.checked_add(frames as i64);
            count += 1;
            progressed = true;
        }
        if stdout_eof
            && stderr_eof
            && let Some(status) = process.status()?
        {
            if !status.success() {
                return Err(VideoError::Backend("audio ffmpeg", status.code()));
            }
            if !pcm.is_empty()
                || packet.is_some()
                || !metadata.is_empty()
                || (count == 0 && !allow_empty)
            {
                return Err(VideoError::Protocol("incomplete audio EOF"));
            }
            deliver(
                sender,
                Ok(AudioPoll::Eof),
                cancel,
                #[cfg(test)]
                observer,
            );
            return Ok(());
        }
        if progressed {
            since = Instant::now();
        } else {
            if since.elapsed() > AUDIO_DECODE_STALL_WATCHDOG {
                return Err(VideoError::Timeout("audio decode progress"));
            }
            thread::sleep(Duration::from_micros(250));
        }
    }
}

fn normalize_pcm(samples: &mut [f32]) -> Result<(), VideoError> {
    if samples.iter().any(|s| !s.is_finite()) {
        return Err(VideoError::Protocol("nonfinite audio sample"));
    }
    // Lossy reconstruction/resampling can overshoot full scale; clip finite
    // PCM before the fixed playback contract, as a physical output would.
    for sample in samples {
        *sample = sample.clamp(-1.0, 1.0);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn finite_lossy_overshoot_clips_but_nonfinite_is_error() {
        let mut samples = [-1.2, -0.5, 0.0, 0.5, 1.2];
        normalize_pcm(&mut samples).unwrap();
        assert_eq!(samples, [-1.0, -0.5, 0.0, 0.5, 1.0]);
        for sample in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert!(normalize_pcm(&mut [sample]).is_err());
        }
    }
    #[test]
    fn metadata_no_audio_invalid_layout_and_negative_start() {
        assert!(parse_info(br#"{"streams":[]}"#).unwrap().is_none());
        let info = parse_info(
            br#"{"streams":[{"sample_rate":"48000","channels":2,"start_time":"-0.25"}]}"#,
        )
        .unwrap()
        .unwrap();
        assert_eq!(info.header_start_ns, Some(-250_000_000));
        for source in [
            br#"{"streams":[{"sample_rate":"0","channels":2}]}"#.as_slice(),
            br#"{"streams":[{"sample_rate":"48000","channels":9}]}"#,
        ] {
            assert!(parse_info(source).is_err());
        }
        assert!(timestamp("NaN").is_err());
    }
    #[cfg(unix)]
    #[test]
    fn truncated_pcm_and_nonfinite_samples_fail_closed_and_reap() {
        for script in [
            "import os;os.write(2,b'#tb 0: 1/48000\\n0,0,-480,480,3840,0x00\\n');os.write(1,b'bad')",
            "import os,struct;os.write(2,b'#tb 0: 1/48000\\n0,0,-480,480,3840,0x00\\n');os.write(1,struct.pack('<f',float('nan'))*960)",
        ] {
            let input = File::open("/dev/null").unwrap();
            let mut process = Process::spawn(
                Command::new("/usr/bin/python3").args(["-c", script]),
                &input,
            )
            .unwrap();
            let pid = process.child.id();
            let (sender, _receiver) = mpsc::sync_channel(10);
            assert!(matches!(
                decode_inner(&mut process, &sender, &AtomicBool::new(false), false, None),
                Err(VideoError::Protocol(_))
            ));
            process.stop().unwrap();
            assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
        }
    }
    #[cfg(unix)]
    #[test]
    fn late_audio_block_within_watchdog_is_not_fatal() {
        // A live decoder under load: the second block is later than five seconds
        // on the real clock, but well within the stall watchdog.
        let script = "import os,time,struct
pcm=struct.pack('<f',0.25)*960
os.write(2,b'#tb 0: 1/48000\\n0,0,0,480,3840,0x00\\n');os.write(1,pcm)
time.sleep(6)
os.write(2,b'0,480,480,480,3840,0x00\\n');os.write(1,pcm)";
        let input = File::open("/dev/null").unwrap();
        let mut process = Process::spawn(
            Command::new("/usr/bin/python3").args(["-c", script]),
            &input,
        )
        .unwrap();
        let pid = process.child.id();
        let (sender, receiver) = mpsc::sync_channel(10);
        let result = decode_inner(&mut process, &sender, &AtomicBool::new(false), false, None);
        process.stop().unwrap();
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
        assert!(result.is_ok(), "late block ended the decoder: {result:?}");
        let pts: Vec<_> = receiver
            .try_iter()
            .map(|event| match event {
                Ok(AudioPoll::Block(block)) => Some(block.source_pts_ns),
                Ok(AudioPoll::Eof) => None,
                other => panic!("unexpected audio event: {other:?}"),
            })
            .collect();
        assert_eq!(pts, [Some(0), Some(10_000_000), None]);
    }
    #[cfg(unix)]
    #[test]
    fn audio_decoder_without_progress_past_watchdog_times_out() {
        let input = File::open("/dev/null").unwrap();
        let mut process = Process::spawn(
            Command::new("/usr/bin/python3").args(["-c", "import time;time.sleep(30)"]),
            &input,
        )
        .unwrap();
        let pid = process.child.id();
        let (sender, receiver) = mpsc::sync_channel(10);
        let started = Instant::now();
        let result = decode_since(
            &mut process,
            &sender,
            &AtomicBool::new(false),
            false,
            Instant::now() - (AUDIO_DECODE_STALL_WATCHDOG + Duration::from_secs(1)),
            None,
        );
        let elapsed = started.elapsed();
        process.stop().unwrap();
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
        assert!(
            matches!(result, Err(VideoError::Timeout("audio decode progress"))),
            "{result:?}"
        );
        assert!(elapsed < Duration::from_secs(2), "took {elapsed:?}");
        assert!(receiver.try_recv().is_err());
    }
}

#[cfg(test)]
#[derive(Debug)]
struct TestObserver {
    thread: std::sync::atomic::AtomicUsize,
    child: std::sync::atomic::AtomicUsize,
    accepted: std::sync::atomic::AtomicUsize,
    full: SyncSender<(usize, usize, usize)>,
}
#[cfg(test)]
#[derive(Debug)]
struct TestProbe {
    observer: Arc<TestObserver>,
    seen: Receiver<(usize, usize, usize)>,
}
#[cfg(test)]
fn test_observer() -> (Arc<TestObserver>, Receiver<(usize, usize, usize)>) {
    use std::sync::atomic::AtomicUsize;
    let (full, seen) = mpsc::sync_channel(1);
    (
        Arc::new(TestObserver {
            thread: AtomicUsize::new(0),
            child: AtomicUsize::new(0),
            accepted: AtomicUsize::new(0),
            full,
        }),
        seen,
    )
}
#[cfg(test)]
pub(crate) fn panicking_decoder() -> AudioDecoder {
    let (_sender, receiver) = mpsc::sync_channel(10);
    AudioDecoder {
        input: File::open("/dev/null").unwrap(),
        info: AudioInfo {
            codec: "test".into(),
            source_rate: 48000,
            source_channels: 2,
            header_start_ns: None,
            source_duration: None,
        },
        receiver,
        cancelled: Arc::new(AtomicBool::new(false)),
        worker: Some(thread::spawn(|| {
            panic!("injected owned audio worker panic")
        })),
        eof: false,
        cleanup_fault: None,
        retiring_since: None,
        #[cfg(feature = "test-support")]
        injected_timeout: None,
        #[cfg(feature = "test-support")]
        delivery_not_before: None,
        test_probe: None,
        test_hooks: None,
    }
}

#[cfg(test)]
mod queue_retirement_tests {
    #[cfg(target_os = "linux")]
    use super::*;
    #[cfg(target_os = "linux")]
    #[test]
    fn confirmed_full_pcm_payload_stop_reaps_exact_worker_and_ffmpeg() {
        let path = std::env::temp_dir().join(format!("wlr-audio-full-{}.mkv", std::process::id()));
        assert!(
            Command::new("/usr/bin/ffmpeg")
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=750:sample_rate=48000:duration=2",
                    "-c:a",
                    "pcm_f32le",
                    "-n"
                ])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let AudioSource::Decoder(mut decoder) =
            AudioDecoder::open(File::open(&path).unwrap()).unwrap()
        else {
            panic!("expected audio")
        };
        let probe = decoder.test_probe.as_ref().unwrap();
        let (child, accepted, held_samples) = probe
            .seen
            .recv_timeout(Duration::from_secs(3))
            .expect("must observe TrySend Full for actual PCM payload");
        let tid = probe.observer.thread.load(Ordering::Relaxed);
        assert_eq!(accepted, 10);
        assert_eq!(held_samples, 960);

        assert!(tid > 0 && child > 0);
        let worker_path = format!("/proc/self/task/{tid}");
        let child_path = format!("/proc/{child}");
        assert!(std::path::Path::new(&worker_path).exists());
        assert!(std::path::Path::new(&child_path).exists());
        assert!(
            std::fs::read_to_string(format!("{worker_path}/children"))
                .unwrap()
                .split_whitespace()
                .any(|pid| pid == child.to_string())
        );
        let worker_exit = crate::tests::watch_thread_exit(
            rustix::thread::Pid::from_raw(i32::try_from(tid).unwrap()).unwrap(),
        );
        let started = Instant::now();
        decoder.stop().unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        crate::tests::assert_thread_exits(&worker_exit, "audio decode worker");
        assert!(!std::path::Path::new(&child_path).exists());
        decoder.stop().unwrap();
        assert!(matches!(
            decoder.receiver.try_recv(),
            Err(TryRecvError::Disconnected)
        ));
        assert!(matches!(decoder.poll_block().unwrap(), AudioPoll::Eof));
        eprintln!(
            "AU05_PCM_FULL accepted_blocks={accepted} held_samples={held_samples} worker_tid={tid} ffmpeg_pid={child} retired_in={:?}",
            started.elapsed()
        );
        std::fs::remove_file(path).unwrap();
    }
}

#[cfg(test)]
pub(crate) fn completed_decoder() -> AudioDecoder {
    let (_sender, receiver) = mpsc::sync_channel(10);
    AudioDecoder {
        input: File::open("/dev/null").unwrap(),
        info: AudioInfo {
            codec: "test".into(),
            source_rate: 48000,
            source_channels: 2,
            header_start_ns: None,
            source_duration: None,
        },
        receiver,
        cancelled: Arc::new(AtomicBool::new(false)),
        worker: Some(thread::spawn(|| Ok(()))),
        eof: false,
        cleanup_fault: None,
        retiring_since: None,
        #[cfg(feature = "test-support")]
        injected_timeout: None,
        #[cfg(feature = "test-support")]
        delivery_not_before: None,
        test_probe: None,
        test_hooks: None,
    }
}

#[cfg(test)]
pub(crate) fn cleanup_failed_decoder() -> AudioDecoder {
    let mut decoder = completed_decoder();
    decoder.stop().unwrap();
    decoder.worker = Some(thread::spawn(|| {
        Err(VideoError::Cleanup(
            "injected process retirement failure".into(),
        ))
    }));
    decoder.eof = false;
    decoder
}

#[cfg(test)]
pub(crate) fn timeout_decoder() -> (AudioDecoder, SyncSender<()>) {
    let mut decoder = completed_decoder();
    decoder.stop().unwrap();
    let (release, wait) = mpsc::sync_channel(1);
    decoder.worker = Some(thread::spawn(move || {
        wait.recv().unwrap();
        Ok(())
    }));
    decoder.eof = false;
    (decoder, release)
}

#[cfg(all(test, feature = "test-support"))]
mod timeout_injection_tests {
    use super::*;
    #[test]
    fn actual_poll_marks_first_cleanup_timeout_and_retry_joins_without_clearing_fault() {
        let mut decoder = completed_decoder();
        decoder
            .inject_test_fault(AudioTestFault::DecoderTimeout)
            .unwrap();
        // The queued operational event calls real stop while its worker is gate-blocked.
        assert!(matches!(decoder.poll_block(), Err(VideoError::Cleanup(_))));
        // First timeout released the worker; retry must really join it while the
        // observed ownership uncertainty stays fatal for this decoder lifecycle.
        assert!(matches!(decoder.stop(), Err(VideoError::Cleanup(_))));
        assert!(decoder.worker.is_none());
        assert!(matches!(decoder.poll_block(), Err(VideoError::Cleanup(_))));
    }
}

#[cfg(test)]
pub(crate) fn controlled_first_audio(
    event: Result<AudioPoll, VideoError>,
) -> (AudioDecoder, SyncSender<()>) {
    let (mut decoder, release) = timeout_decoder();
    let (sender, receiver) = mpsc::sync_channel(1);
    sender.send(event).expect("controlled first audio event");
    decoder.receiver = receiver;
    (decoder, release)
}

/// A real worker reports that cancellation reached it before awaiting explicit release.
#[cfg(test)]
pub(crate) fn expired_retirement_decoder() -> (AudioDecoder, SyncSender<()>, Receiver<()>) {
    let mut decoder = completed_decoder();
    decoder.stop().unwrap();
    let cancelled = Arc::new(AtomicBool::new(false));
    let observe_cancel = Arc::clone(&cancelled);
    let (release, wait) = mpsc::sync_channel(1);
    let (entered, cleanup_entered) = mpsc::sync_channel(1);
    decoder.worker = Some(thread::spawn(move || {
        while !observe_cancel.load(Ordering::Acquire) {
            thread::yield_now();
        }
        entered.send(()).unwrap();
        wait.recv().unwrap();
        Ok(())
    }));
    decoder.cancelled = cancelled;
    decoder.retiring_since = Some(Instant::now() - Duration::from_secs(2));
    decoder.eof = false;
    (decoder, release, cleanup_entered)
}
