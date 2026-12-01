//! Output-monitor capture on a PulseAudio-compatible server (including PipeWire).
//!
//! Resolves and reciprocally verifies the sink/monitor pair, then records it on
//! the capture worker; native objects never leave this module.

use super::{
    Analyzer, CaptureEnd, CaptureProfile, Halt, MonitorFailureKind, MonitorTarget, Shared,
    query_progress,
};
use crate::{
    AudioError,
    monitor_trace::{MonitorRawIdentity, MonitorRawTiming, Recorder},
    pulse::{self, Pulse},
    scene_spectrum::frame_duration,
};
use libpulse_binding::{
    channelmap::{Map, Position},
    context::introspect::OwnedIntrospection,
    def::BufferAttr,
    sample::{Format, Spec},
    stream::{FlagSet, Latency, PeekResult, State, Stream},
};
use std::{
    cell::RefCell,
    rc::Rc,
    time::{Duration, Instant},
};

/// Upper bound of one blocking Pulse wait while capturing. Monitor fragments
/// arrive every 10 ms, so a live stream wakes per fragment; the bound only
/// limits stop/pause latency and wakeups of a suspended (silent) sink.
const CAPTURE_POLL: Duration = Duration::from_millis(50);

/// The Pulse backend is always compiled in on Linux; the server is probed by the worker.
pub(super) fn ensure_available() -> Result<(), AudioError> {
    Ok(())
}
impl CaptureProfile {
    fn spec(self) -> Spec {
        Spec {
            format: Format::F32le,
            channels: 2,
            rate: self.rate(),
        }
    }
    fn verify(self, spec: Option<Spec>, positions: &[Position]) -> Result<(), AudioError> {
        let expected = self.spec();
        if spec.is_none_or(|actual| {
            actual.format != expected.format || actual.rate != expected.rate || actual.channels != 2
        }) || positions != [Position::FrontLeft, Position::FrontRight]
        {
            return Err(AudioError::Input(
                "negotiated monitor spec or stereo map mismatch",
            ));
        }
        Ok(())
    }
}
// Rc/RefCell share item data; the operation separately records End/Error.
fn wait<T, F>(
    pulse: &mut Pulse,
    halt: Halt<'_>,
    result: &Rc<RefCell<Option<T>>>,
    operation: &OwnedIntrospection<'_, F>,
) -> Result<Option<T>, AudioError> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if query_progress(
            halt.now(),
            operation.completion(),
            Instant::now() >= deadline,
        )? {
            return Ok(result.borrow_mut().take());
        }
        pulse.wait(CAPTURE_POLL)?;
    }
}
#[derive(Debug, PartialEq, Eq)]
struct Sink {
    index: u32,
    monitor: u32,
}
#[derive(Debug, PartialEq, Eq)]
struct Source {
    index: u32,
    sink: Option<u32>,
    name: String,
}
fn sink(
    pulse: &mut Pulse,
    halt: Halt<'_>,
    name: Option<&str>,
    index: u32,
) -> Result<Sink, AudioError> {
    let result = Rc::new(RefCell::new(None));
    let output = Rc::clone(&result);
    let mut introspector = pulse.context.introspect();
    #[allow(
        unsafe_code,
        reason = "Root-authorized local owned Pulse introspection boundary"
    )]
    let operation = {
        // SAFETY: capture exclusively owns Pulse's standard nonthreaded mainloop
        // on this worker. Registration, dispatch, guard access and Drop are serial,
        // outside callbacks; the callback only copies item fields into local state.
        // The borrowed introspector retains a context ref. Both it and the guard
        // drop before this function returns to capture, so Pulse/context/mainloop
        // outlive every callback and cancel/unref/userdata cleanup, also on unwind.
        unsafe {
            introspector.get_sink_info_owned_local(name, index, move |info| {
                *output.borrow_mut() = Some(Sink {
                    index: info.index,
                    monitor: info.monitor_source,
                });
            })
        }
    }
    .ok_or_else(|| AudioError::Backend("creating output sink query".into()))?;
    wait(pulse, halt, &result, &operation)?
        .ok_or_else(|| AudioError::Backend("output sink unavailable".into()))
}
fn source(
    pulse: &mut Pulse,
    halt: Halt<'_>,
    name: Option<&str>,
    index: u32,
) -> Result<Source, AudioError> {
    let result = Rc::new(RefCell::new(None));
    let output = Rc::clone(&result);
    let mut introspector = pulse.context.introspect();
    #[allow(
        unsafe_code,
        reason = "Root-authorized local owned Pulse introspection boundary"
    )]
    let operation = {
        // SAFETY: the capture worker owns and serially dispatches the standard
        // nonthreaded Pulse loop. The callback only copies item data, never
        // reenters native code. Guard and borrowed context-ref introspector drop
        // before returning to capture; Pulse/context/mainloop remain alive through
        // cancel/unref/userdata cleanup on every return and unwind path.
        unsafe {
            introspector.get_source_info_owned_local(name, index, move |info| {
                *output.borrow_mut() = info.name.as_ref().map(|name| Source {
                    index: info.index,
                    sink: info.monitor_of_sink,
                    name: name.to_string(),
                });
            })
        }
    }
    .ok_or_else(|| AudioError::Backend("creating monitor source query".into()))?;
    wait(pulse, halt, &result, &operation)?
        .ok_or_else(|| AudioError::Backend("monitor source unavailable".into()))
}
fn default_sink(pulse: &mut Pulse, halt: Halt<'_>) -> Result<String, AudioError> {
    let result = Rc::new(RefCell::new(None));
    let output = Rc::clone(&result);
    let mut introspector = pulse.context.introspect();
    #[allow(
        unsafe_code,
        reason = "Root-authorized local owned Pulse introspection boundary"
    )]
    let operation = {
        // SAFETY: same local nonthreaded capture worker owns registration and all
        // dispatch/access/cleanup. Callback only copies the name, without native
        // reentry. Guard borrows the context-ref introspector; both drop here while
        // caller's Pulse, context and mainloop remain alive, including on unwind.
        unsafe {
            introspector.get_server_info_owned_local(move |info| {
                *output.borrow_mut() = info.default_sink_name.as_ref().map(ToString::to_string);
            })
        }
    }
    .ok_or_else(|| AudioError::Backend("creating default output query".into()))?;
    wait(pulse, halt, &result, &operation)?
        .ok_or_else(|| AudioError::Backend("default output sink unavailable".into()))
}
fn resolve(
    pulse: &mut Pulse,
    halt: Halt<'_>,
    target: &MonitorTarget,
) -> Result<Source, AudioError> {
    let (sink, source) = match target {
        MonitorTarget::MonitorSource(name) => {
            let source = source(pulse, halt, Some(name), 0)?;
            let index = source
                .sink
                .ok_or(AudioError::Input("source is not an output monitor"))?;
            (sink(pulse, halt, None, index)?, source)
        }
        _ => {
            let default;
            let name = match target {
                MonitorTarget::Sink(name) => name.as_str(),
                _ => {
                    halt.shared.step(MonitorFailureKind::NoDefaultSink);
                    default = default_sink(pulse, halt)?;
                    halt.shared.step(MonitorFailureKind::MonitorOpenFailed);
                    default.as_str()
                }
            };
            let sink = sink(pulse, halt, Some(name), 0)?;
            let source = source(pulse, halt, None, sink.monitor)?;
            (sink, source)
        }
    };
    if source.sink != Some(sink.index)
        || source.index != sink.monitor
        || source.name.is_empty()
        || source.name.len() > 256
        || source.name.contains('\0')
    {
        return Err(AudioError::Input(
            "monitor and sink do not reciprocally match",
        ));
    }
    Ok(source)
}

pub(super) fn capture<const RAW: bool>(
    shared: &Shared,
    target: &MonitorTarget,
    generation: u64,
    profile: CaptureProfile,
    raw: &mut Option<Recorder>,
) -> Result<CaptureEnd, AudioError> {
    let halt = Halt {
        shared,
        honor_pause: !RAW,
    };
    shared.step(MonitorFailureKind::BackendUnavailable);
    let mut pulse = Pulse::connect_until(|| halt.now())?;
    shared.step(MonitorFailureKind::MonitorOpenFailed);
    let selected = resolve(&mut pulse, halt, target)?;
    let spec = profile.spec();
    let mut map = Map::default();
    map.init_stereo();
    let mut stream = Stream::new(
        &mut pulse.context,
        "wallpaper output monitor",
        &spec,
        Some(&map),
    )
    .ok_or_else(|| AudioError::Backend("allocating monitor stream".into()))?;
    let attr = BufferAttr {
        maxlength: profile.maximum_bytes() as u32,
        tlength: u32::MAX,
        prebuf: u32::MAX,
        minreq: u32::MAX,
        fragsize: profile.fragment_bytes() as u32,
    };
    stream
        .connect_record(
            Some(&selected.name),
            Some(&attr),
            FlagSet::DONT_MOVE | FlagSet::AUTO_TIMING_UPDATE | FlagSet::ADJUST_LATENCY,
        )
        .map_err(pulse::error)?;
    let deadline = Instant::now() + Duration::from_secs(2);
    while stream.get_state() != State::Ready {
        if halt.now() {
            return Ok(CaptureEnd::RequestedStop);
        }
        pulse.wait(CAPTURE_POLL)?;
        if matches!(stream.get_state(), State::Failed | State::Terminated) {
            return Err(AudioError::Backend("monitor stream failed".into()));
        }
        if Instant::now() >= deadline {
            return Err(AudioError::Timeout("opening monitor"));
        }
    }
    let actual = stream.get_sample_spec().copied();
    let actual_map = stream
        .get_channel_map()
        .ok_or(AudioError::Input("monitor channel map unavailable"))?;
    profile.verify(actual, actual_map.get())?;
    if RAW {
        let identity = stream.get_sample_spec().copied().and_then(|actual| {
            let map = stream.get_channel_map()?;
            let positions = map.get();
            if positions.len() != 2 {
                return None;
            }
            let channel_map = [positions[0] as u8, positions[1] as u8];
            Some(MonitorRawIdentity {
                source_index: selected.index,
                sink_index: selected.sink?,
                source_output_index: stream.get_index()?,
                format_code: actual.format as i32,
                rate: actual.rate,
                channels: actual.channels,
                channel_map,
            })
        });
        raw.as_mut().expect("raw recorder").ready(identity);
    }
    let mut analyzer = Analyzer::new(profile, generation);
    let mut pcm = [0_f32; 960];
    let mut checked = Instant::now();
    let end = loop {
        if halt.now() {
            break CaptureEnd::RequestedStop;
        }
        if RAW && raw.as_mut().expect("raw recorder").expired() {
            break CaptureEnd::RawDeadline;
        }
        // Sleep until the server delivers the next fragment (every ~10 ms) or the
        // poll bound passes; no busy polling between fragments.
        pulse.wait(CAPTURE_POLL)?;
        if stream.get_state() != State::Ready || stream.get_device_index() != Some(selected.index) {
            return Err(AudioError::Backend("monitor disconnected".into()));
        }
        if checked.elapsed() >= Duration::from_secs(1) {
            if resolve(&mut pulse, halt, target)? != selected {
                return Err(AudioError::Backend("output monitor changed".into()));
            }
            checked = Instant::now();
        }
        if RAW && raw.as_mut().expect("raw recorder").expired() {
            break CaptureEnd::RawDeadline;
        }
        // One wakeup may carry several fragments: drain them all before sleeping,
        // since already-buffered data raises no further native event.
        loop {
            // Estimate final captured sample time from monotonic observation minus positive
            // server latency. Transport scheduling and server timing uncertainty remain.
            let now = Instant::now();
            let captured = match stream.get_latency() {
                Ok(Latency::Positive(latency)) => now
                    .checked_sub(Duration::from_micros(latency.0))
                    .unwrap_or(now),
                _ => now,
            };
            let mut advisory = MonitorRawTiming::default();
            if RAW {
                advisory.latency = match stream.get_latency() {
                    Ok(Latency::Positive(value)) => Some((false, value.0)),
                    Ok(Latency::Negative(value)) => Some((true, value.0)),
                    _ => None,
                };
                advisory.read_index = stream
                    .get_timing_info()
                    .map(|info| (info.read_index, info.read_index_corrupt != 0));
            }
            match stream.peek().map_err(pulse::error)? {
                PeekResult::Empty => break,
                PeekResult::Hole(bytes) => {
                    if RAW {
                        raw.as_mut()
                            .expect("raw recorder")
                            .hole(bytes, now, advisory);
                    }
                    analyzer.reset(shared);
                    stream.discard().map_err(pulse::error)?;
                }
                PeekResult::Data(bytes) => {
                    if bytes.len() > profile.maximum_bytes()
                        || !bytes.len().is_multiple_of(CaptureProfile::FRAME_BYTES)
                    {
                        if RAW {
                            let recorder = raw.as_mut().expect("raw recorder");
                            recorder.bad_frame(0);
                            let bounded = bytes.len().min(profile.maximum_bytes());
                            for chunk in bytes[..bounded].chunks(profile.fragment_bytes()) {
                                recorder.data(chunk, now, advisory);
                            }
                            recorder.bad_frame(bytes.len() - bounded);
                        }
                        return Err(AudioError::Input("unaligned monitor PCM"));
                    }
                    let mut consumed = 0;
                    for chunk in bytes.chunks(profile.fragment_bytes()) {
                        if RAW {
                            raw.as_mut()
                                .expect("raw recorder")
                                .data(chunk, now, advisory);
                        }
                        for (sample, raw) in pcm.iter_mut().zip(chunk.as_chunks::<4>().0) {
                            *sample = f32::from_le_bytes(*raw);
                        }
                        consumed += chunk.len();
                        // Scene timestamps refer to this chunk's last frame, not the end
                        // of a larger server peek. Raw/Web metadata/schema stays unchanged.
                        let at = if profile == CaptureProfile::Scene {
                            let trailing = frame_duration(
                                (bytes.len() - consumed) / CaptureProfile::FRAME_BYTES,
                                profile.rate(),
                            )?;
                            captured
                                .checked_sub(trailing)
                                .ok_or(AudioError::Input("monitor timestamp underflow"))?
                        } else {
                            captured
                        };
                        analyzer.push(shared, &pcm[..chunk.len() / 4], at)?;
                    }
                    stream.discard().map_err(pulse::error)?;
                }
            }
        }
    };
    stream.disconnect().map_err(pulse::error)?;
    Ok(end)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn capture_profiles_verify_actual_spec_and_stereo_order() {
        for profile in [CaptureProfile::Web, CaptureProfile::Scene] {
            let stereo = [Position::FrontLeft, Position::FrontRight];
            assert!(profile.verify(Some(profile.spec()), &stereo).is_ok());
            assert!(profile.verify(None, &stereo).is_err());
            assert!(
                profile
                    .verify(
                        Some(profile.spec()),
                        &[Position::FrontRight, Position::FrontLeft]
                    )
                    .is_err()
            );
            assert!(
                profile
                    .verify(Some(profile.spec()), &[Position::Mono])
                    .is_err()
            );
            let mut wrong = profile.spec();
            wrong.rate = 32000;
            assert!(profile.verify(Some(wrong), &stereo).is_err());
            let mut wrong = profile.spec();
            wrong.format = Format::S16le;
            assert!(profile.verify(Some(wrong), &stereo).is_err());
            let mut wrong = profile.spec();
            wrong.channels = 1;
            assert!(profile.verify(Some(wrong), &stereo).is_err());
        }
    }
    #[test]
    fn raw_identity_codes_match_the_pulse_wire_values() {
        assert_eq!(crate::monitor_trace::FORMAT_F32LE, Format::F32le as i32);
        assert_eq!(
            [Position::FrontLeft as u8, Position::FrontRight as u8],
            [1, 2]
        );
    }
}
