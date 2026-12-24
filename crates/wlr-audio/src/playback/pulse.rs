//! Playback worker on a PulseAudio-compatible server (including PipeWire).
//!
//! Alone owns the thread-confined Pulse context and stream; the producer side
//! sees only the portable `Shared` state of the parent module.

use super::{
    BLOCK_SAMPLES, BufferRequest, CHANNELS, DESIRED_PREFILL_FRAMES, GROUP_PROPERTY, GapVerdict,
    PLAYBACK_POLL, PlaybackFinishReport, PlaybackOptions, PlaybackRecoveryReason, PlaybackState,
    PrefillGate, QUERY_POLL, QUEUE_FRAMES, RECOVERY_POLL, SAMPLE_RATE, ServerRead, Shared,
    UnderrunPolicy, UnderrunRecovery, WorkerOutcome, check_finish_deadline, default_output_changed,
    finish_ready, frame_time, gap_since, gap_verdict, group_property_matches, held_played,
    invalidate, mute::MuteRamp, observe_underflows, prefill_gate, unix_millis,
};
use crate::{
    AudioError, BLOCK_FRAMES, OWNER_PROPERTY,
    pulse::{self, Pulse},
};
use libpulse_binding::{
    def::BufferAttr,
    operation::State as OperationState,
    proplist::Proplist,
    sample::{Format, Spec},
    stream::{FlagSet, Latency, SeekMode, State, Stream},
};
use std::{
    collections::VecDeque,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

/// The Pulse backend is always compiled in on Linux; the server is probed by the worker.
pub(super) fn ensure_available() -> Result<(), AudioError> {
    Ok(())
}

fn verify_group_retired(pulse: &mut Pulse, shared: &Shared, group: &str) -> Result<(), AudioError> {
    let found = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicU32::new(0));
    let count = Arc::new(AtomicU32::new(0));
    let callback_found = Arc::clone(&found);
    let callback_done = Arc::clone(&done);
    let mut expected = group.as_bytes().to_vec();
    expected.push(0);
    let mut operation = pulse
        .context
        .introspect()
        .get_sink_input_info_list(move |result| {
            use libpulse_binding::callbacks::ListResult;
            match result {
                ListResult::Item(info) => {
                    if count.fetch_add(1, Ordering::Relaxed) >= 4096 {
                        callback_done.store(3, Ordering::Release);
                    }
                    if group_property_matches(info.proplist.get(GROUP_PROPERTY), &expected) {
                        callback_found.store(true, Ordering::Release);
                    }
                }
                ListResult::End => {
                    let _ =
                        callback_done.compare_exchange(0, 1, Ordering::Release, Ordering::Relaxed);
                }
                ListResult::Error => callback_done.store(2, Ordering::Release),
            }
        });
    let deadline = Instant::now() + Duration::from_secs(2);
    let result = (|| {
        while done.load(Ordering::Acquire) == 0 {
            if shared.cancelled.load(Ordering::Acquire) {
                return Err(AudioError::Backend(
                    "playback group verification cancelled".into(),
                ));
            }
            if Instant::now() >= deadline {
                return Err(AudioError::Timeout(
                    "verifying native playback group retirement",
                ));
            }
            pulse.wait(QUERY_POLL)?;
        }
        if done.load(Ordering::Acquire) != 1 {
            return Err(AudioError::Backend(
                "native playback group query failed or exceeded bounds".into(),
            ));
        }
        if found.load(Ordering::Acquire) {
            return Err(AudioError::Backend(
                "native playback group input has not retired".into(),
            ));
        }
        Ok(())
    })();
    operation.cancel();
    result
}

fn playback_properties(group: Option<&str>) -> Result<Proplist, AudioError> {
    let mut properties = Proplist::new()
        .ok_or_else(|| AudioError::Backend("allocating playback properties".into()))?;
    properties
        .set_str(OWNER_PROPERTY, "wallarium")
        .map_err(|()| AudioError::Backend("tagging playback owner".into()))?;
    if let Some(group) = group {
        properties
            .set_str(GROUP_PROPERTY, group)
            .map_err(|()| AudioError::Backend("tagging playback group".into()))?;
    }
    Ok(properties)
}

pub(super) fn run(
    shared: &Arc<Shared>,
    options: &PlaybackOptions,
    group: Option<&str>,
    buffer: BufferRequest,
) -> WorkerOutcome {
    let trace_enabled = std::env::var_os("WLR_AUDIO_TRACE").is_some();
    let pid = std::process::id();
    let mut pulse = match Pulse::connect(&shared.cancelled) {
        Ok(pulse) => pulse,
        Err(error) => return WorkerOutcome::operational(Err(error)),
    };
    let spec = Spec {
        format: Format::F32le,
        channels: CHANNELS as u8,
        rate: SAMPLE_RATE,
    };
    if let Some(group) = group
        && let Err(error) = verify_group_retired(&mut pulse, shared, group)
    {
        return WorkerOutcome::operational(Err(error));
    }
    let mut properties = match playback_properties(group) {
        Ok(properties) => properties,
        Err(error) => return WorkerOutcome::operational(Err(error)),
    };
    if trace_enabled && let Some(group) = group {
        let generation = shared
            .control
            .lock()
            .expect("playback lock poisoned")
            .snapshot
            .generation;
        eprintln!(
            "audio-group-fence phase=pre-stream-open group={group} generation={generation} pid={pid} matching_count=0 at={:?} wall_unix_ms={}",
            Instant::now(),
            unix_millis()
        );
    }
    let Some(mut stream) = Stream::new_with_proplist(
        &mut pulse.context,
        "wallpaper PCM",
        &spec,
        None,
        &mut properties,
    ) else {
        return WorkerOutcome::operational(Err(AudioError::Backend(
            "allocating playback stream".into(),
        )));
    };
    // Keep native owners outside the panic boundary so any other binding/worker
    // panic still executes disconnect and Drop. No playback resumes after panic.
    // OwnedDrain itself handles a null native operation without panicking.
    let operational = catch_unwind(AssertUnwindSafe(|| {
        stream_loop(
            shared,
            options,
            group,
            buffer,
            trace_enabled,
            &mut pulse,
            &mut stream,
        )
    }))
    .unwrap_or_else(|_| {
        Err(AudioError::Backend(
            "playback native operation panicked".into(),
        ))
    });
    stream.set_underflow_callback(None);
    stream.set_write_callback(None);
    let cleanup = if matches!(
        stream.get_state(),
        State::Unconnected | State::Failed | State::Terminated
    ) {
        Ok(())
    } else {
        stream.disconnect().map_err(pulse::error)
    };
    drop(stream);
    drop(pulse);
    let mut outcome = match operational {
        Ok(finish) => WorkerOutcome {
            operational_fault: None,
            cleanup: Ok(()),
            finish,
        },
        Err(error) => WorkerOutcome::operational(Err(error)),
    };
    outcome.cleanup = cleanup;
    outcome
}

fn verify_sink(pulse: &mut Pulse, shared: &Shared, sink: &str) -> Result<u32, AudioError> {
    let found = Arc::new(AtomicU32::new(u32::MAX));
    let done = Arc::new(AtomicBool::new(false));
    let callback_found = Arc::clone(&found);
    let callback_done = Arc::clone(&done);
    let expected = sink.to_owned();
    let _operation = pulse
        .context
        .introspect()
        .get_sink_info_by_name(sink, move |result| match result {
            libpulse_binding::callbacks::ListResult::Item(info) => {
                if info.name.as_deref() == Some(expected.as_str()) {
                    callback_found.store(info.index, Ordering::Release);
                }
            }
            libpulse_binding::callbacks::ListResult::End
            | libpulse_binding::callbacks::ListResult::Error => {
                callback_done.store(true, Ordering::Release);
            }
        });
    let deadline = Instant::now() + Duration::from_secs(2);
    while !done.load(Ordering::Acquire) {
        if shared.cancelled.load(Ordering::Acquire) {
            return Err(AudioError::Backend(
                "playback verification cancelled".into(),
            ));
        }
        if Instant::now() >= deadline {
            return Err(AudioError::Timeout("verifying explicit playback sink"));
        }
        pulse.wait(QUERY_POLL)?;
    }
    let index = found.load(Ordering::Acquire);
    if index != u32::MAX {
        Ok(index)
    } else {
        Err(AudioError::Backend(
            "explicit playback sink unavailable".into(),
        ))
    }
}

// Retain evidence in memory; formatting and I/O happen only when the worker exits.
const CONTINUITY_SAMPLES: usize = 256;
#[derive(Debug, Clone, Copy)]
struct ContinuitySample {
    at_us: u64,
    dispatch_us: u64,
    iteration_gap_us: u64,
    credit_before: Option<usize>,
    credit_after: Option<usize>,
    request_count: u64,
    request_bytes: u64,
    accepted_frames: u64,
    queued_frames: usize,
    written_frames: usize,
    write_frames: usize,
    write_us: u64,
    corked: bool,
}
#[derive(Default)]
struct RequestTrace {
    count: AtomicU64,
    bytes: AtomicU64,
}
struct ContinuityTrace {
    epoch: Instant,
    generation: u64,
    samples: VecDeque<ContinuitySample>,
    requests: Arc<RequestTrace>,
}
impl ContinuityTrace {
    fn new(generation: u64) -> Self {
        Self {
            epoch: Instant::now(),
            generation,
            samples: VecDeque::with_capacity(CONTINUITY_SAMPLES),
            requests: Arc::new(RequestTrace::default()),
        }
    }
    fn push(&mut self, sample: ContinuitySample) {
        if self.samples.len() == CONTINUITY_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
    }
    fn native_state(&self, stream: &mut Stream) {
        // Timing indexes are cached server observations, not a synchronous query.
        eprintln!(
            "audio-continuity-native generation={} pid={} epoch={:?} wall_unix_ms={} attrs={:?} timing_cached={:?} underflow_index={:?} state={:?}",
            self.generation,
            std::process::id(),
            self.epoch,
            unix_millis(),
            stream.get_buffer_attr().copied(),
            stream.get_timing_info().copied(),
            stream.get_underflow_index(),
            stream.get_state(),
        );
    }
}
impl Drop for ContinuityTrace {
    fn drop(&mut self) {
        for sample in &self.samples {
            // Explicit fields keep units and the diagnostic schema stable.
            eprintln!(
                "audio-continuity generation={} pid={} at_us={} dispatch_us={} iteration_gap_us={} credit_before={:?} credit_after={:?} request_count={} request_bytes={} accepted_frames={} queued_frames={} written_frames={} write_frames={} write_us={} corked={}",
                self.generation,
                std::process::id(),
                sample.at_us,
                sample.dispatch_us,
                sample.iteration_gap_us,
                sample.credit_before,
                sample.credit_after,
                sample.request_count,
                sample.request_bytes,
                sample.accepted_frames,
                sample.queued_frames,
                sample.written_frames,
                sample.write_frames,
                sample.write_us,
                sample.corked,
            );
        }
    }
}
fn diagnostic_micros(duration: Duration) -> u64 {
    duration.as_micros().min(u128::from(u64::MAX)) as u64
}

struct AudioTrace {
    enabled: bool,
    epoch: Instant,
    remaining: u8,
    uncork_gate: Option<&'static str>,
    first_write_age: Option<Duration>,
}
impl AudioTrace {
    fn emit(
        &mut self,
        event: &str,
        shared: &Shared,
        stream: &Stream,
        written: usize,
        gap: Duration,
    ) {
        // Three one-shot lifecycle events remain observable after the 16 routine events.
        let mandatory = matches!(
            event,
            "first-write" | "first-uncork" | "underflow" | "underrun-resumed" | "suspend-gap-hold"
        );
        if !self.enabled || (!mandatory && self.remaining == 0) {
            return;
        }
        if !mandatory {
            self.remaining -= 1;
        }
        let (accepted, queued, running, base_pts_ns) = {
            let control = shared.control.lock().expect("playback lock poisoned");
            (
                control.accepted,
                control.pcm.len() / CHANNELS,
                control.running,
                control.base_pts.map(|pts| pts.as_nanos()),
            )
        };
        let at = Instant::now();
        eprintln!(
            "audio-trace event={event} at={at:?} elapsed_ms={:.3} worker_gap_ms={:.3} accepted={accepted} written={written} app_queue={queued} running={running} base_pts_ns={base_pts_ns:?} server_writable={:?} played={:?} latency={:?} native_state={:?} uncork_gate={:?} first_write_age_ms={:?}",
            at.duration_since(self.epoch).as_secs_f64() * 1000.,
            gap.as_secs_f64() * 1000.,
            stream.writable_size(),
            stream.get_time(),
            stream.get_latency(),
            stream.get_state(),
            self.uncork_gate,
            self.first_write_age.map(|age| age.as_secs_f64() * 1000.),
        );
    }
}

/// How long after the first uncork every worker iteration is recorded.
/// Longest wait for a new stream to become ready, separate from the connect
/// stage; cancellation and a finish deadline are still checked every poll.
const STREAM_READY_TIMEOUT: Duration = Duration::from_secs(5);
const START_TRACE_WINDOW: Duration = Duration::from_millis(300);
const START_TRACE_SAMPLES: usize = 512;
/// One worker iteration around the start, recorded in memory (`WLR_AUDIO_TRACE`).
#[derive(Debug, Clone, Copy)]
struct StartSample {
    at_us: u64,
    corked: bool,
    accepted: u64,
    written: usize,
    app_queue: usize,
    writable: Option<usize>,
    played_us: Option<u64>,
    latency_us: Option<u64>,
    /// `(read_index, write_index, playing, sink_usec)` of the cached timing reply, in frames.
    timing: Option<(i64, i64, i32, u64)>,
    timing_new: bool,
    underruns: u64,
}
/// Bounded start chronology, printed when the worker exits: no I/O on the
/// timing-critical start path.
struct StartTrace {
    epoch: Instant,
    uncork_at: Option<Instant>,
    last_timing: Option<(i64, i64, u64, u64)>,
    samples: Vec<StartSample>,
    generation: u64,
}
impl StartTrace {
    fn active(&self, now: Instant) -> bool {
        self.samples.len() < START_TRACE_SAMPLES
            && self
                .uncork_at
                .is_none_or(|at| now.saturating_duration_since(at) <= START_TRACE_WINDOW)
    }
    fn record(&mut self, shared: &Shared, stream: &mut Stream, corked: bool, written: usize) {
        let now = Instant::now();
        if !self.active(now) {
            return;
        }
        let frame = (CHANNELS * std::mem::size_of::<f32>()) as i64;
        let info = stream.get_timing_info().copied();
        let key = info.map(|info| {
            (
                info.read_index,
                info.write_index,
                info.sink_usec.0,
                info.transport_usec.0,
            )
        });
        let timing_new = key.is_some() && key != self.last_timing;
        self.last_timing = key;
        let (accepted, app_queue) = {
            let control = shared.control.lock().expect("playback lock poisoned");
            (control.accepted, control.pcm.len() / CHANNELS)
        };
        self.samples.push(StartSample {
            at_us: diagnostic_micros(now.duration_since(self.epoch)),
            corked,
            accepted,
            written,
            app_queue,
            writable: stream.writable_size().map(|bytes| bytes / frame as usize),
            played_us: stream.get_time().ok().flatten().map(|time| time.0),
            latency_us: match stream.get_latency() {
                Ok(Latency::Positive(value)) => Some(value.0),
                _ => None,
            },
            timing: info.map(|info| {
                (
                    info.read_index / frame,
                    info.write_index / frame,
                    info.playing,
                    info.sink_usec.0,
                )
            }),
            timing_new,
            underruns: shared.underruns.load(Ordering::Relaxed),
        });
    }
}
impl Drop for StartTrace {
    fn drop(&mut self) {
        let uncork_us = self
            .uncork_at
            .map(|at| diagnostic_micros(at.duration_since(self.epoch)));
        eprintln!(
            "audio-start generation={} pid={} samples={} uncork_us={uncork_us:?}",
            self.generation,
            std::process::id(),
            self.samples.len()
        );
        for sample in &self.samples {
            let since_uncork_ms =
                uncork_us.map(|uncork| (sample.at_us as f64 - uncork as f64) / 1000.);
            eprintln!(
                "audio-start generation={} t_ms={since_uncork_ms:?} corked={} accepted={} written={} app_queue={} writable={:?} played_us={:?} latency_us={:?} timing(read,write,playing,sink_us)={:?} timing_new={} underruns={}",
                self.generation,
                sample.corked,
                sample.accepted,
                sample.written,
                sample.app_queue,
                sample.writable,
                sample.played_us,
                sample.latency_us,
                sample.timing,
                sample.timing_new,
                sample.underruns,
            );
        }
    }
}

fn prefill_target_frames(attributes: Option<&BufferAttr>) -> usize {
    let Some(attributes) = attributes else {
        return DESIRED_PREFILL_FRAMES;
    };
    let frame_bytes = (CHANNELS * std::mem::size_of::<f32>()) as u32;
    let capacity = attributes.tlength;
    if capacity == 0
        || capacity == u32::MAX
        || !capacity.is_multiple_of(frame_bytes)
        || (attributes.maxlength != u32::MAX && capacity > attributes.maxlength)
        || (attributes.prebuf != u32::MAX && attributes.prebuf > capacity)
        || (attributes.minreq != u32::MAX && attributes.minreq > capacity)
    {
        return DESIRED_PREFILL_FRAMES;
    }
    // Start by fill: the server starts playing only with `prebuf` buffered,
    // so uncorking earlier gains nothing; a larger start threshold raises the
    // gate, capped by what the server accepts before it starts.
    let prebuf = if attributes.prebuf == u32::MAX {
        0
    } else {
        (attributes.prebuf / frame_bytes) as usize
    };
    DESIRED_PREFILL_FRAMES
        .max(prebuf)
        .min((capacity / frame_bytes) as usize)
}

/// Native request for a validated [`BufferRequest`]. The scheduling reserve
/// stays inside the 250 ms application maximum; with `ADJUST_LATENCY` the
/// target includes the device latency.
fn buffer_attr(buffer: BufferRequest) -> BufferAttr {
    let frame_bytes = (CHANNELS * std::mem::size_of::<f32>()) as u32;
    BufferAttr {
        maxlength: QUEUE_FRAMES as u32 * frame_bytes,
        tlength: buffer.target_frames * frame_bytes,
        prebuf: buffer.prebuf_frames * frame_bytes,
        minreq: buffer.min_request_frames * frame_bytes,
        fragsize: u32::MAX,
    }
}

fn stream_loop(
    shared: &Arc<Shared>,
    options: &PlaybackOptions,
    group: Option<&str>,
    buffer: BufferRequest,
    trace_enabled: bool,
    pulse: &mut Pulse,
    stream: &mut Stream,
) -> Result<Option<PlaybackFinishReport>, AudioError> {
    let sink = options.sink.as_deref();
    let pid = std::process::id();
    let expected_sink = sink
        .map(|sink| verify_sink(pulse, shared, sink))
        .transpose()?;
    let attr = buffer_attr(buffer);
    let flags = FlagSet::START_CORKED
        | FlagSet::AUTO_TIMING_UPDATE
        | FlagSet::INTERPOLATE_TIMING
        | FlagSet::ADJUST_LATENCY
        | FlagSet::DONT_MOVE;
    stream
        .connect_playback(sink, Some(&attr), flags, None, None)
        .map_err(pulse::error)?;
    let underflow_armed = Arc::new(AtomicBool::new(false));
    let armed_callback = Arc::clone(&underflow_armed);
    let counter = Arc::clone(shared);
    stream.set_underflow_callback(Some(Box::new(move || {
        if armed_callback.load(Ordering::Acquire) {
            // The safe callback has no Stream argument. Resolve its native index
            // immediately after dispatch, before any further native write.
            counter
                .underflow_notifications
                .fetch_add(1, Ordering::Release);
        }
    })));
    let deadline = Instant::now() + STREAM_READY_TIMEOUT;
    while stream.get_state() != State::Ready {
        pulse.wait(QUERY_POLL)?;
        if matches!(stream.get_state(), State::Failed | State::Terminated) {
            return Err(AudioError::Backend("playback stream failed".into()));
        }
        if shared.cancelled.load(Ordering::Acquire) {
            return Ok(None);
        }
        check_finish_deadline(shared)?;
        if Instant::now() >= deadline {
            return Err(AudioError::Timeout("opening playback stream"));
        }
    }
    if expected_sink.is_some_and(|index| stream.get_device_index() != Some(index)) {
        return Err(AudioError::Backend(
            "explicit playback sink changed before connection".into(),
        ));
    }
    if trace_enabled && let Some(group) = group {
        let generation = shared
            .control
            .lock()
            .expect("playback lock poisoned")
            .snapshot
            .generation;
        eprintln!(
            "audio-group-fence phase=ready group={group} generation={generation} pid={pid} native_input={:?} at={:?} wall_unix_ms={}",
            stream.get_index(),
            Instant::now(),
            unix_millis()
        );
    }
    // START_CORKED prevents consumption during initial prefill. Filling the actual
    // negotiated capacity is sufficient when the server grants less than 50ms.
    let prefill_target = prefill_target_frames(stream.get_buffer_attr());
    let initial_device = stream.get_device_index();
    let default_name = if sink.is_none() {
        Some(
            stream
                .get_device_name()
                .ok_or_else(|| AudioError::Backend("default playback device unknown".into()))?
                .into_owned(),
        )
    } else {
        None
    };
    let default_changed = Arc::new(AtomicBool::new(false));
    let default_done = Arc::new(AtomicBool::new(true));
    let mut default_query = None;
    let mut default_checked = Instant::now();
    let mut trace = AudioTrace {
        enabled: trace_enabled,
        epoch: Instant::now(),
        remaining: 16,
        uncork_gate: None,
        first_write_age: None,
    };
    let mut continuity = std::env::var_os("WLR_AUDIO_CONTINUITY_TRACE").map(|_| {
        let generation = shared
            .control
            .lock()
            .expect("playback lock poisoned")
            .snapshot
            .generation;
        ContinuityTrace::new(generation)
    });
    if let Some(diagnostic) = &continuity {
        let requests = Arc::clone(&diagnostic.requests);
        stream.set_write_callback(Some(Box::new(move |bytes| {
            requests.bytes.store(bytes as u64, Ordering::Relaxed);
            requests.count.fetch_add(1, Ordering::Release);
        })));
        diagnostic.native_state(stream);
    }
    let mut start_trace = trace_enabled.then(|| {
        eprintln!(
            "audio-start-attrs requested={:?} negotiated={:?} prefill_target={prefill_target}",
            attr,
            stream.get_buffer_attr().copied()
        );
        StartTrace {
            epoch: Instant::now(),
            uncork_at: None,
            last_timing: None,
            samples: Vec::with_capacity(START_TRACE_SAMPLES),
            generation: shared
                .control
                .lock()
                .expect("playback lock poisoned")
                .snapshot
                .generation,
        }
    });
    let mut previous_iteration = Instant::now();
    let mut traced_uncork = false;
    let mut queue_was_empty = false;
    let mut bytes = [0_u8; BLOCK_SAMPLES * 4];
    let mut mute_ramp = MuteRamp::new(options.muted);
    let mut corked = true;
    let mut pending_cork = None;
    let mut written_frames = 0;
    let mut first_write = None;
    let mut handled_underruns = 0;
    let mut recovery: Option<UnderrunRecovery> = None;
    let mut timing_request: Option<libpulse_binding::operation::Operation<dyn FnMut(bool)>> = None;
    let mut timing_requested_at: Option<Instant> = None;
    let mut server_read: Option<(libpulse_binding::time::UnixTs, ServerRead)> = None;
    loop {
        if shared.cancelled.load(Ordering::Acquire) {
            break;
        }
        check_finish_deadline(shared)?;
        let mut gap_hold = None;
        let observed_at = Instant::now();
        let wall = SystemTime::now();
        {
            let mut control = shared.control.lock().expect("playback lock poisoned");
            let gap = control
                .observed
                .filter(|_| control.running)
                .map(|previous| gap_since(previous, observed_at, wall));
            match gap.map(|gap| gap_verdict(control.underrun_policy, gap)) {
                Some(GapVerdict::Resync) => invalidate(
                    &mut control,
                    PlaybackRecoveryReason::SuspendGap,
                    "running playback dispatch gap; resynchronization required",
                ),
                Some(GapVerdict::Hold) if control.snapshot.error.is_none() => {
                    // Neither the server's consumption nor its timing during
                    // the gap is known: hold the audible position like an
                    // underrun until a fresh reply shows the read index moving.
                    let held = control.snapshot.played;
                    control.stall.get_or_insert(held);
                    gap_hold = gap;
                }
                _ => {}
            }
            if let Some(error) = &control.snapshot.error {
                return Err(AudioError::Backend(error.to_string()));
            }
            control.observed = Some((observed_at, wall));
        }
        if let Some(stalled) = gap_hold {
            trace.emit("suspend-gap-hold", shared, stream, written_frames, stalled);
            // Only an underflow brings a server index; otherwise the first
            // fresh reply is the baseline and the next one must pass it.
            recovery.get_or_insert_with(|| UnderrunRecovery::new(None));
            timing_request = None;
            timing_requested_at = None;
        }
        let iteration_at = Instant::now();
        let gap = iteration_at.duration_since(previous_iteration);
        previous_iteration = iteration_at;
        let credit_before = continuity.as_ref().and_then(|_| stream.writable_size());
        let queued_before = continuity.as_ref().map(|_| {
            let control = shared.control.lock().expect("playback lock poisoned");
            (control.accepted, control.pcm.len() / CHANNELS)
        });
        let dispatch_at = continuity.as_ref().map(|_| Instant::now());
        // Sleep until a server event or the poll bound; PCM submitted meanwhile
        // waits at most PLAYBACK_POLL, well inside the 50 ms prefill.
        pulse.wait(PLAYBACK_POLL)?;
        observe_underflows(shared, stream.get_underflow_index());
        if let Some(diagnostic) = &mut continuity {
            let dispatched_at = Instant::now();
            let (accepted_frames, queued_frames) = queued_before.expect("enabled diagnostics");
            diagnostic.push(ContinuitySample {
                at_us: diagnostic_micros(dispatched_at.duration_since(diagnostic.epoch)),
                dispatch_us: diagnostic_micros(
                    dispatched_at.duration_since(dispatch_at.expect("enabled diagnostics")),
                ),
                iteration_gap_us: diagnostic_micros(gap),
                credit_before,
                credit_after: stream.writable_size(),
                request_count: diagnostic.requests.count.load(Ordering::Acquire),
                request_bytes: diagnostic.requests.bytes.load(Ordering::Relaxed),
                accepted_frames,
                queued_frames,
                written_frames,
                write_frames: 0,
                write_us: 0,
                corked,
            });
        }
        if gap > Duration::from_millis(20) {
            trace.emit("worker-gap", shared, stream, written_frames, gap);
        }
        if pulse.context.get_state() != libpulse_binding::context::State::Ready
            || matches!(stream.get_state(), State::Failed | State::Terminated)
        {
            return Err(AudioError::Backend(
                "playback server or stream disconnected".into(),
            ));
        }
        if stream.get_device_index() != initial_device {
            let mut control = shared.control.lock().expect("playback lock poisoned");
            invalidate(
                &mut control,
                PlaybackRecoveryReason::BackendUnavailable,
                "playback device moved; resynchronization required",
            );
            return Err(AudioError::Backend("playback device moved".into()));
        }
        if let Some(expected) = &default_name {
            if default_changed.load(Ordering::Acquire) {
                let mut control = shared.control.lock().expect("playback lock poisoned");
                invalidate(
                    &mut control,
                    PlaybackRecoveryReason::DefaultOutputChanged,
                    "default playback output changed; resynchronization required",
                );
                return Err(AudioError::Backend(
                    "default playback output changed".into(),
                ));
            }
            if default_done.load(Ordering::Acquire) {
                default_query = None;
            }
            if default_query.is_some() && default_checked.elapsed() > Duration::from_secs(2) {
                return Err(AudioError::Timeout("checking default playback output"));
            }
            if default_query.is_none() && default_checked.elapsed() >= Duration::from_millis(500) {
                let expected = expected.clone();
                let changed = Arc::clone(&default_changed);
                let done = Arc::clone(&default_done);
                done.store(false, Ordering::Release);
                default_query = Some(pulse.context.introspect().get_server_info(move |info| {
                    changed.store(
                        default_output_changed(&expected, info.default_sink_name.as_deref()),
                        Ordering::Release,
                    );
                    done.store(true, Ordering::Release);
                }));
                default_checked = Instant::now();
            }
        }
        let underruns = shared.underruns.load(Ordering::Acquire);
        if underruns > handled_underruns {
            handled_underruns = underruns;
            trace.emit("underflow", shared, stream, written_frames, gap);
            if let Some(diagnostic) = &continuity {
                diagnostic.native_state(stream);
            }
            let hold = {
                let mut control = shared.control.lock().expect("playback lock poisoned");
                if control.underrun_policy == UnderrunPolicy::Hold {
                    // Writes stay relative at the stream's absolute write index,
                    // so frame N keeps byte offset 8N: the PTS mapping survives.
                    // Hold the audible position until the server plays again.
                    let held = control.snapshot.played;
                    control.stall.get_or_insert(held);
                    true
                } else {
                    // Retire this generation before accepting any more native writes.
                    control.pcm.clear();
                    control.snapshot.state = PlaybackState::Failed;
                    control.snapshot.recovery_reason = Some(PlaybackRecoveryReason::Underrun);
                    control.snapshot.error = Some("playback underrun; restart required".into());
                    false
                }
            };
            if !hold {
                return Err(AudioError::Backend(
                    "playback underrun; restart required".into(),
                ));
            }
            // A later underflow restarts the evidence from its own index.
            recovery = Some(UnderrunRecovery::new(stream.get_underflow_index()));
            timing_request = None;
            timing_requested_at = None;
        }
        if let Some(progress) = &mut recovery {
            let mut resumed = false;
            if timing_request
                .as_ref()
                .is_some_and(|operation| operation.get_state() != OperationState::Running)
            {
                timing_request = None;
                resumed = stream
                    .get_timing_info()
                    .filter(|info| info.read_index_corrupt == 0)
                    .and_then(|info| u64::try_from(info.read_index).ok())
                    .is_some_and(|read| progress.resumed(read));
            }
            if resumed {
                recovery = None;
                shared.control.lock().expect("playback lock poisoned").stall = None;
                trace.emit("underrun-resumed", shared, stream, written_frames, gap);
            } else if timing_request.is_none()
                && timing_requested_at.is_none_or(|at| at.elapsed() >= RECOVERY_POLL)
            {
                timing_request = Some(stream.update_timing_info(None));
                timing_requested_at = Some(Instant::now());
            }
        }
        let writable = stream
            .writable_size()
            .ok_or_else(|| AudioError::Backend("querying writable playback size".into()))?;
        let (count, running) = {
            let mut control = shared.control.lock().expect("playback lock poisoned");
            let count = (writable / 8).min(BLOCK_FRAMES).min(control.pcm.len() / 2);
            let (muted, volume) = (control.muted, control.volume);
            mute_ramp.write(muted, volume, &mut control.pcm, &mut bytes[..count * 8]);
            (count, control.running && !control.policy_paused)
        };
        if count > 0 {
            first_write.get_or_insert_with(Instant::now);
            let write_at = continuity.as_ref().map(|_| Instant::now());
            stream
                .write_copy(&bytes[..count * 8], 0, SeekMode::Relative)
                .map_err(pulse::error)?;
            written_frames += count;
            shared
                .control
                .lock()
                .expect("playback lock poisoned")
                .native_written = written_frames as u64;
            if let Some(sample) = continuity
                .as_mut()
                .and_then(|trace| trace.samples.back_mut())
            {
                sample.write_frames = count;
                sample.write_us =
                    diagnostic_micros(write_at.expect("enabled diagnostics").elapsed());
            }
        }
        if count > 0 && written_frames == count {
            trace.emit("first-write", shared, stream, written_frames, gap);
        }
        if trace.enabled && written_frames > 0 {
            let queue_empty = shared
                .control
                .lock()
                .expect("playback lock poisoned")
                .pcm
                .is_empty();
            if queue_empty && !queue_was_empty {
                trace.emit("queue-empty", shared, stream, written_frames, gap);
            }
            queue_was_empty = queue_empty;
        }
        // Keep the bounded short-source fallback and leave empty starts corked.
        let prefill = prefill_gate(
            written_frames,
            prefill_target,
            first_write.map(|at| at.elapsed()),
        );
        let should_cork = !running || prefill.is_none();
        underflow_armed.store(!should_cork, Ordering::Release);
        if should_cork != corked {
            if !should_cork && !traced_uncork {
                trace.uncork_gate = prefill.as_ref().map(PrefillGate::label);
                trace.first_write_age = first_write.map(|at| at.elapsed());
                trace.emit("first-uncork", shared, stream, written_frames, gap);
                traced_uncork = true;
            }
            pending_cork = Some(stream.set_corked_state(should_cork, None));
            corked = should_cork;
            if !corked && let Some(start) = &mut start_trace {
                start.uncork_at.get_or_insert_with(Instant::now);
            }
        }
        if let Some(start) = &mut start_trace
            && written_frames > 0
        {
            start.record(shared, stream, corked, written_frames);
        }
        let finish = {
            let control = shared.control.lock().expect("playback lock poisoned");
            finish_ready(&control)
        };
        if let Some(seal) = finish
            && (seal.final_frame == 0 || !corked)
        {
            if seal.final_frame != 0 {
                drain_stream(shared, pulse, stream, seal.deadline, trace_enabled)?;
            }
            if let Some(diagnostic) = &continuity {
                diagnostic.native_state(stream);
            }
            let control = shared.control.lock().expect("playback lock poisoned");
            return Ok(Some(PlaybackFinishReport {
                generation: control.snapshot.generation,
                final_frame: seal.final_frame,
                base_pts: control.base_pts,
                empty: seal.final_frame == 0,
                drained: seal.final_frame != 0,
                terminal_underflows: shared.terminal_underflows.load(Ordering::Acquire),
            }));
        }
        let played = stream
            .get_time()
            .map_err(pulse::error)?
            .map(|v| Duration::from_micros(v.0));
        let latency = match stream.get_latency().map_err(pulse::error)? {
            Latency::Positive(v) => Some(Duration::from_micros(v.0)),
            _ => None,
        };
        let observed_at = Instant::now();
        if let Some(info) = stream
            .get_timing_info()
            .filter(|info| info.read_index_corrupt == 0)
            && server_read.is_none_or(|(reply, _)| reply != info.timestamp)
            && let Ok(read) = u64::try_from(info.read_index)
        {
            let read = ServerRead {
                frames: read / (CHANNELS * std::mem::size_of::<f32>()) as u64,
                playing: info.playing != 0,
                at: observed_at,
            };
            server_read = Some((info.timestamp, read));
        }
        {
            let mut control = shared.control.lock().expect("playback lock poisoned");
            control.snapshot.state = if corked {
                PlaybackState::Ready
            } else if control.stall.is_some() {
                PlaybackState::Underrun
            } else {
                PlaybackState::Playing
            };
            let estimate = played.and_then(|v| {
                control
                    .base_pts
                    .map(|base| base + v.min(frame_time(control.accepted)))
            });
            control.snapshot.played = held_played(&control, estimate);
            control.snapshot.consumed =
                server_read.zip(control.base_pts).map(|((_, read), base)| {
                    base + frame_time(read.frames(written_frames as u64, observed_at))
                });
            control.snapshot.latency = latency;
            control.snapshot.timing_at = Some(observed_at);
        }
        if pending_cork.as_ref().is_some_and(|operation| {
            operation.get_state() != libpulse_binding::operation::State::Running
        }) {
            pending_cork = None;
        }
    }
    Ok(None)
}

const TRIGGER_PENDING: u8 = 0;
const TRIGGER_OK: u8 = 1;
const TRIGGER_FAILED: u8 = 2;

fn drain_observation(callback: Option<bool>, state: OperationState) -> Result<bool, AudioError> {
    if state == OperationState::Cancelled {
        return Err(AudioError::Input("playback drain operation cancelled"));
    }
    match callback {
        Some(true) => Ok(true),
        Some(false) => Err(AudioError::Backend("playback drain callback failed".into())),
        _ if state != OperationState::Running => Err(AudioError::Backend(
            "playback drain ended without successful callback".into(),
        )),
        _ => Ok(false),
    }
}

fn drain_stream(
    shared: &Shared,
    pulse: &mut Pulse,
    stream: &mut Stream,
    deadline: Instant,
    trace_enabled: bool,
) -> Result<(), AudioError> {
    // A tail shorter than the start threshold would otherwise wait for
    // `prebuf` forever: start playback explicitly before draining. A refused
    // trigger does not fail the drain by itself (the tail may already exceed
    // prebuf), but it is traced: it explains a later finish timeout.
    let trigger = Arc::new(AtomicU8::new(TRIGGER_PENDING));
    let trigger_reply = Arc::clone(&trigger);
    let _trigger_operation = stream.trigger(Some(Box::new(move |success| {
        trigger_reply.store(
            if success { TRIGGER_OK } else { TRIGGER_FAILED },
            Ordering::Release,
        );
    })));
    let mut trigger_traced = false;
    let trace_trigger = |when: &str| {
        eprintln!(
            "audio-trace event=drain-trigger outcome={} when={when} at={:?} wall_unix_ms={}",
            match trigger.load(Ordering::Acquire) {
                TRIGGER_OK => "ok",
                TRIGGER_FAILED => "failed",
                _ => "no-reply",
            },
            Instant::now(),
            unix_millis()
        );
    };
    #[allow(
        unsafe_code,
        reason = "Root-authorized thread-confined owned Pulse drain bridge"
    )]
    let operation = {
        // SAFETY: `run` creates and exclusively owns Pulse's standard nonthreaded
        // Mainloop, Context and Stream on this worker. This call, every subsequent
        // mainloop dispatch, guard access/cancel/Drop, and native disconnect occur
        // on that same worker, serially and outside native callbacks. `pulse` stays
        // alive through guard Drop; `run` drops Stream before Context/Mainloop.
        // The guard's exclusive Stream borrow prevents writes, another drain or
        // stream destruction while pending. Its !Send/!Sync marker prevents transfer
        // to another thread; this function does not store or leak it. Every exit
        // (including unwind) drops the guard before run removes native callbacks
        // and disconnects the stream. Only the guard owns drain callback userdata;
        // pending cancel disables the callback before unref and userdata release.
        unsafe { stream.drain_owned_local() }
    };
    let operation =
        operation.ok_or_else(|| AudioError::Backend("creating owned playback drain".into()))?;
    // A recovered `Hold` underrun before the seal is history; only a new one
    // while draining contradicts the final-write evidence.
    let underruns_before_drain = shared.underruns.load(Ordering::Acquire);
    loop {
        if shared.cancelled.load(Ordering::Acquire) {
            return Err(AudioError::Input("playback drain cancelled"));
        }
        if Instant::now() >= deadline {
            if trace_enabled {
                trace_trigger("finish-timeout");
            }
            return Err(AudioError::Timeout("draining playback"));
        }
        if trace_enabled && !trigger_traced && trigger.load(Ordering::Acquire) == TRIGGER_FAILED {
            trace_trigger("reply");
            trigger_traced = true;
        }
        if shared.underruns.load(Ordering::Acquire) > underruns_before_drain {
            return Err(AudioError::Backend(
                "playback underrun before final write".into(),
            ));
        }
        if drain_observation(operation.completion(), operation.get_state())? {
            return Ok(());
        }
        pulse.wait(QUERY_POLL)?;
        observe_underflows(shared, operation.get_underflow_index());
        if pulse.context.get_state() != libpulse_binding::context::State::Ready
            || operation.stream_state() != State::Ready
        {
            return Err(AudioError::Backend(
                "playback backend lost during drain".into(),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_properties_tag_ungrouped_streams() {
        let properties = playback_properties(None).unwrap();
        assert_eq!(
            properties.get_str("wallarium.owner").as_deref(),
            Some("wallarium")
        );
        assert_eq!(properties.contains(GROUP_PROPERTY), Some(false));
    }

    #[test]
    fn playback_properties_tag_grouped_streams_with_both_keys() {
        let properties = playback_properties(Some("leased-group")).unwrap();
        assert_eq!(
            properties.get_str("wallarium.owner").as_deref(),
            Some("wallarium")
        );
        assert_eq!(
            properties.get_str(GROUP_PROPERTY).as_deref(),
            Some("leased-group")
        );
    }

    #[test]
    fn continuity_history_retains_current_dispatch_and_bounded_order() {
        let mut trace = ContinuityTrace::new(42);
        for i in 0..CONTINUITY_SAMPLES + 3 {
            trace.push(ContinuitySample {
                at_us: i as u64,
                dispatch_us: if i == CONTINUITY_SAMPLES + 2 {
                    80_000
                } else {
                    5
                },
                iteration_gap_us: 1_000,
                credit_before: Some(0),
                credit_after: Some(3840),
                request_count: i as u64,
                request_bytes: 3840,
                accepted_frames: 12000,
                queued_frames: 11888,
                written_frames: 480,
                write_frames: 0,
                write_us: 0,
                corked: false,
            });
        }
        assert_eq!(trace.samples.len(), CONTINUITY_SAMPLES);
        assert_eq!(trace.samples.front().unwrap().at_us, 3);
        let last = trace.samples.back().unwrap();
        assert_eq!(last.dispatch_us, 80_000);
        assert_eq!(last.iteration_gap_us, 1_000);
        assert_eq!(last.credit_before, Some(0));
        assert_eq!(last.credit_after, Some(3840));
        // Suppress diagnostic output from this pure storage test.
        trace.samples.clear();
    }
    #[test]
    fn default_buffer_request_is_the_historical_native_request() {
        let attr = buffer_attr(BufferRequest::default());
        assert_eq!(
            (
                attr.maxlength,
                attr.tlength,
                attr.prebuf,
                attr.minreq,
                attr.fragsize
            ),
            (96_000, 38_400, 3_840, 3_840, u32::MAX)
        );
    }
    fn baseline_buffer_attributes() -> BufferAttr {
        BufferAttr {
            maxlength: 96_000,
            tlength: 13_440,
            prebuf: 3_840,
            minreq: 3_840,
            fragsize: u32::MAX,
        }
    }
    #[test]
    fn negotiated_capacity_prefill_does_not_wait_for_impossible_extra_frames() {
        let target = prefill_target_frames(Some(&baseline_buffer_attributes()));
        assert_eq!(target, 1680);
        assert_eq!(
            prefill_gate(1680, target, Some(Duration::from_millis(4))),
            Some(PrefillGate::NegotiatedCapacity)
        );
        assert_eq!(
            prefill_gate(1679, target, Some(Duration::from_millis(49))),
            None
        );
        assert_eq!(
            prefill_gate(480, target, Some(Duration::from_millis(50))),
            Some(PrefillGate::ShortSourceTimer)
        );
        assert_eq!(prefill_gate(0, target, None), None);
    }
    #[test]
    fn unknown_or_invalid_native_capacity_preserves_original_prefill_gate() {
        assert_eq!(prefill_target_frames(None), 2400);
        for capacity in [0, u32::MAX, 13_441, 96_008, 3_832] {
            let attributes = BufferAttr {
                tlength: capacity,
                ..baseline_buffer_attributes()
            };
            let target = prefill_target_frames(Some(&attributes));
            assert_eq!(target, 2400, "invalid capacity {capacity}");
            assert_eq!(
                prefill_gate(1680, target, Some(Duration::from_millis(49))),
                None
            );
            assert_eq!(
                prefill_gate(1680, target, Some(Duration::from_millis(50))),
                Some(PrefillGate::ShortSourceTimer)
            );
        }
        for capacity in [19_200, 32_640, 96_000] {
            let attributes = BufferAttr {
                tlength: capacity,
                ..baseline_buffer_attributes()
            };
            let target = prefill_target_frames(Some(&attributes));
            assert_eq!(target, 2400);
            assert_eq!(
                prefill_gate(2400, target, Some(Duration::from_millis(4))),
                Some(PrefillGate::DesiredFrames)
            );
        }
    }
    #[test]
    fn a_start_threshold_above_50ms_is_the_gate_within_the_negotiated_buffer() {
        // Managed request on PipeWire: buffer 4576 frames, prebuf 4096.
        let attributes = BufferAttr {
            tlength: 4_576 * 8,
            prebuf: 4_096 * 8,
            ..baseline_buffer_attributes()
        };
        let target = prefill_target_frames(Some(&attributes));
        assert_eq!(target, 4096);
        assert_eq!(
            prefill_gate(4095, target, Some(Duration::from_millis(4))),
            None
        );
        assert_eq!(
            prefill_gate(4096, target, Some(Duration::from_millis(4))),
            Some(PrefillGate::ServerPrebuf)
        );
        // Never more than the server accepts before it starts.
        let capped = BufferAttr {
            tlength: 3_000 * 8,
            prebuf: 3_000 * 8,
            ..baseline_buffer_attributes()
        };
        assert_eq!(prefill_target_frames(Some(&capped)), 3000);
    }
    #[test]
    fn scheduling_reserve_does_not_require_filling_it_before_start() {
        // 100ms adjusted request minus the observed 15ms sink latency is 85ms
        // of native PCM; startup still uses the independent 50ms prefill.
        let attributes = BufferAttr {
            tlength: 32_640,
            ..baseline_buffer_attributes()
        };
        assert_eq!(attributes.tlength as usize / (CHANNELS * 4), 4080);
        let target = prefill_target_frames(Some(&attributes));
        assert_eq!(target, 2400);
        assert_eq!(
            prefill_gate(2400, target, Some(Duration::from_millis(5))),
            Some(PrefillGate::DesiredFrames)
        );
        assert_eq!(
            prefill_gate(2399, target, Some(Duration::from_millis(49))),
            None
        );
        assert_eq!(
            prefill_gate(480, target, Some(Duration::from_millis(50))),
            Some(PrefillGate::ShortSourceTimer)
        );
    }
    #[test]
    fn only_successful_callback_is_drain_evidence() {
        for state in [
            OperationState::Running,
            OperationState::Done,
            OperationState::Cancelled,
        ] {
            assert!(drain_observation(Some(false), state).is_err());
            if state == OperationState::Running {
                assert!(!drain_observation(None, state).unwrap());
            } else {
                assert!(drain_observation(None, state).is_err());
            }
        }
        assert!(drain_observation(Some(true), OperationState::Done).unwrap());
        assert!(drain_observation(Some(true), OperationState::Cancelled).is_err());
    }
}
