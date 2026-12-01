//! Finite, test-owned monitor observer and optional in-memory stereo stimulus.
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    num::NonZeroU64,
    path::PathBuf,
    thread,
    time::{Duration, Instant, SystemTime},
};
use wlr_audio::{
    MONITOR_RAW_MAX_FRAMES, MonitorCapture, MonitorRawLimits, MonitorRawRecording,
    MonitorRawStatus, MonitorTarget, Playback, PlaybackOptions, SubmitStatus,
};

#[derive(Debug)]
struct Segment {
    hz: [f64; 2],
    amplitude: [f64; 2],
    frames: u64,
}
struct RawOutput {
    directory: PathBuf,
    binding: String,
}
struct Config {
    monitor: String,
    duration: Duration,
    stimulus: Option<String>,
    segments: Vec<Segment>,
    raw: Option<RawOutput>,
}
fn owned_name(value: &str, monitor: bool) -> bool {
    value.starts_with("wlr_audio_test_")
        && value.len() <= 256
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.:-".contains(&byte))
        && value.ends_with(".monitor") == monitor
}
fn segments(value: &str) -> Result<Vec<Segment>, String> {
    if value.len() > 16_384 {
        return Err("segment list exceeds bounds".into());
    }
    let mut result = Vec::new();
    let mut total_ms = 0_u64;
    for segment in value.split(',') {
        if result.len() >= 64 {
            return Err("at most64 segments allowed".into());
        }
        let fields: Vec<_> = segment.split(':').collect();
        if fields.len() != 5 {
            return Err("segments use LHz:RHz:LAmp:RAmp:milliseconds".into());
        }
        let number = |index: usize| -> Result<f64, String> {
            let value: f64 = fields[index]
                .parse()
                .map_err(|_| "invalid segment number")?;
            if !value.is_finite() {
                return Err("finite segment numbers required".into());
            }
            Ok(value)
        };
        let hz = [number(0)?, number(1)?];
        let amplitude = [number(2)?, number(3)?];
        let millis: u64 = fields[4]
            .parse()
            .map_err(|_| "integer segment milliseconds required")?;
        if hz
            .iter()
            .any(|hz| *hz != 0. && !(20.0..=20_000.).contains(hz))
            || amplitude.iter().any(|a| !(0.0..=1.0).contains(a))
            || millis == 0
            || millis > 600_000
        {
            return Err("frequency/amplitude/duration outside declared bounds".into());
        }
        total_ms = total_ms
            .checked_add(millis)
            .ok_or("segment duration overflow")?;
        if total_ms > 600_000 {
            return Err("segments exceed600seconds".into());
        }
        result.push(Segment {
            hz,
            amplitude,
            frames: millis * 48,
        });
    }
    Ok(result)
}
fn config(args: impl IntoIterator<Item = String>) -> Result<Config, String> {
    let mut args = args.into_iter();
    let mut monitor = None;
    let mut duration = None;
    let mut stimulus = None;
    let mut schedule = None;
    let mut raw_directory = None;
    let mut raw_binding = None;
    while let Some(flag) = args.next() {
        let value = args.next().ok_or("each flag requires a value")?;
        match flag.as_str() {
            "--monitor" if monitor.is_none() => monitor = Some(value),
            "--duration" if duration.is_none() => {
                let seconds: f64 = value.parse().map_err(|_| "duration requires seconds")?;
                if !seconds.is_finite() || !(0.001..=600.).contains(&seconds) {
                    return Err("duration must be0.001..600seconds".into());
                }
                duration = Some(Duration::from_secs_f64(seconds));
            }
            "--stimulus" if stimulus.is_none() => stimulus = Some(value),
            "--segments" if schedule.is_none() => schedule = Some(segments(&value)?),
            "--raw-output-dir" if raw_directory.is_none() => {
                raw_directory = Some(PathBuf::from(value))
            }
            "--raw-binding" if raw_binding.is_none() => raw_binding = Some(value),
            _ => return Err("unknown or repeated flag".into()),
        }
    }
    let monitor = monitor.ok_or("--monitor required")?;
    if !owned_name(&monitor, true) {
        return Err("--monitor requires an owned wlr_audio_test_*.monitor source".into());
    }
    if let Some(sink) = &stimulus {
        if !owned_name(sink, false) || monitor != format!("{sink}.monitor") {
            return Err("stimulus sink must match owned monitor".into());
        }
        if schedule.is_none() {
            return Err("--stimulus requires --segments".into());
        }
    } else if schedule.is_some() {
        return Err("--segments requires --stimulus".into());
    }
    let duration = duration.ok_or("--duration required")?;
    let raw = match (raw_directory, raw_binding) {
        (None, None) => None,
        (Some(directory), Some(binding)) => {
            if binding.len() != 64 || !binding.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err("--raw-binding requires64hex SHA256".into());
            }
            if duration > Duration::from_secs(10) {
                return Err("raw wall duration must be<=10seconds".into());
            }
            if directory.as_os_str().is_empty() {
                return Err("raw directory required".into());
            }
            Some(RawOutput { directory, binding })
        }
        _ => return Err("--raw-output-dir and --raw-binding required together".into()),
    };
    if raw.is_some() && stimulus.is_some() {
        return Err(
            "raw observer requires an external owned producer; no internal stimulus".into(),
        );
    }
    Ok(Config {
        monitor,
        duration,
        stimulus,
        segments: schedule.unwrap_or_default(),
        raw,
    })
}
fn sample(segments: &[Segment], frame: u64) -> [f32; 2] {
    let mut offset = frame;
    for segment in segments {
        if offset < segment.frames {
            return std::array::from_fn(|channel| {
                (segment.amplitude[channel]
                    * (std::f64::consts::TAU * segment.hz[channel] * frame as f64 / 48_000.).sin())
                    as f32
            });
        }
        offset -= segment.frames;
    }
    [0.; 2]
}
fn wall_ns() -> Result<u128, String> {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|time| time.as_nanos())
        .map_err(|e| e.to_string())
}
const EVENTS_FILE_CAP: usize = 512 * 1024;
const RECEIPT_CAP: usize = 16 * 1024;
fn fault_json(fault: Option<wlr_audio::MonitorRawFault>) -> String {
    fault.map_or_else(|| "null".into(), |fault| format!("\"{fault:?}\""))
}
fn identity_json(identity: Option<wlr_audio::MonitorRawIdentity>) -> String {
    identity.map_or_else(||"null".into(),|i|format!("{{\"source\":{},\"sink\":{},\"source_output\":{},\"format_code\":{},\"rate\":{},\"channels\":{},\"channel_map\":{:?}}}",i.source_index,i.sink_index,i.source_output_index,i.format_code,i.rate,i.channels,i.channel_map))
}
fn option_json<T: std::fmt::Display>(value: Option<T>) -> String {
    value.map_or_else(|| "null".into(), |value| value.to_string())
}
struct RawFiles {
    payload: File,
    events: File,
    receipt: File,
    binding: String,
}
impl RawFiles {
    fn create(config: &RawOutput) -> Result<Self, String> {
        // A fresh directory also prevents interpreting old outputs as this run.
        fs::create_dir(&config.directory).map_err(|e| e.to_string())?;
        let create = |name: &str| {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(config.directory.join(name))
                .map_err(|e| e.to_string())
        };
        Ok(Self {
            payload: create("capture.f32le")?,
            events: create("capture.events.jsonl")?,
            receipt: create("capture.receipt.json")?,
            binding: config.binding.clone(),
        })
    }
    fn persist(
        &mut self,
        recording: &MonitorRawRecording,
        declared: Duration,
        observer_failed: bool,
    ) -> Result<(), String> {
        if !recording.status.joined || !recording.status.stopped {
            return Err("raw writer requires successful explicit join".into());
        }
        let mut payload_bytes = 0;
        let mut event_bytes = 0;
        let mut write_error = None;
        let mut write_all = || -> Result<(), String> {
            write_bounded(
                &mut self.payload,
                &recording.bytes,
                3_072_000,
                &mut payload_bytes,
            )?;
            self.payload.sync_all().map_err(|e| e.to_string())?;
            let header = format!(
                "{{\"event\":\"header\",\"binding\":\"{}\",\"format\":\"f32le\",\"rate\":48000,\"channels\":2,\"max_frames\":{},\"max_events\":{},\"generation_final\":{},\"stored_bytes\":{},\"events\":{},\"server_record_overflow\":\"UNKNOWN\"}}\n",
                self.binding,
                recording.status.max_frames,
                recording.status.max_events,
                recording.status.generation,
                recording.status.stored_bytes,
                recording.events.len()
            );
            write_bounded(
                &mut self.events,
                header.as_bytes(),
                EVENTS_FILE_CAP,
                &mut event_bytes,
            )?;
            for event in &recording.events {
                let identity=event.identity().map_or_else(||"null".into(),|i|format!("{{\"source\":{},\"sink\":{},\"source_output\":{},\"format_code\":{},\"rate\":{},\"channels\":{},\"channel_map\":{:?}}}",i.source_index,i.sink_index,i.source_output_index,i.format_code,i.rate,i.channels,i.channel_map));
                let timing = event.timing();
                let latency = timing.latency.map_or_else(
                    || "null".into(),
                    |(negative, us)| format!("{{\"negative\":{negative},\"micros\":{us}}}"),
                );
                let read = timing.read_index.map_or_else(
                    || "null".into(),
                    |(index, corrupt)| format!("{{\"index\":{index},\"corrupt\":{corrupt}}}"),
                );
                let range = event.raw_byte_range().map_or_else(
                    || "null".into(),
                    |(offset, bytes)| format!("[{offset},{bytes}]"),
                );
                let line = format!(
                    "{{\"event\":\"{:?}\",\"observed_ns\":{},\"generation\":{},\"ordinal\":{},\"chunk_ordinal\":{},\"first_capture_frame\":{},\"frames\":{},\"observed_bytes\":{},\"raw_range\":{},\"identity\":{},\"latency_advisory\":{},\"read_index_advisory\":{}}}\n",
                    event.kind,
                    event
                        .observed_at
                        .saturating_duration_since(recording.armed_at)
                        .as_nanos(),
                    event.generation,
                    event.ordinal,
                    event.chunk_ordinal,
                    option_json(event.first_capture_frame()),
                    option_json(event.frame_count()),
                    event.raw_byte_len,
                    range,
                    identity,
                    latency,
                    read
                );
                write_bounded(
                    &mut self.events,
                    line.as_bytes(),
                    EVENTS_FILE_CAP,
                    &mut event_bytes,
                )?;
            }
            let footer = format!(
                "{{\"event\":\"footer\",\"binding\":\"{}\",\"joined\":true,\"format\":\"f32le\",\"rate\":48000,\"channels\":2,\"generation_final\":{},\"max_frames\":{},\"max_events\":{},\"stored_bytes\":{},\"stored_frames\":{},\"events\":{},\"first_fault\":{},\"admission_fault\":{},\"server_record_overflow\":\"UNKNOWN\"}}\n",
                self.binding,
                recording.status.generation,
                recording.status.max_frames,
                recording.status.max_events,
                recording.status.stored_bytes,
                option_json(recording.status.stored_frames),
                recording.events.len(),
                fault_json(recording.status.first_fault),
                fault_json(recording.status.admission_fault)
            );
            write_bounded(
                &mut self.events,
                footer.as_bytes(),
                EVENTS_FILE_CAP,
                &mut event_bytes,
            )?;
            self.events.sync_all().map_err(|e| e.to_string())?;
            Ok(())
        };
        if let Err(error) = write_all() {
            write_error = Some(error);
        }
        let status: &MonitorRawStatus = &recording.status;
        let mut covered = 0_usize;
        let ranges_match = recording
            .events
            .iter()
            .filter_map(|event| event.raw_byte_range())
            .all(|(offset, bytes)| {
                if offset as usize != covered {
                    return false;
                }
                covered += bytes as usize;
                true
            })
            && covered == recording.bytes.len();
        let counts_match = payload_bytes == status.stored_bytes
            && status.stored_bytes == recording.bytes.len()
            && status.events == recording.events.len()
            && ranges_match;
        let receipt = format!(
            "{{\"schema\":\"monitor-raw-postjoin-v1\",\"binding\":\"{}\",\"finalized\":false,\"declared_wall_ns\":{},\"observer_failed\":{},\"first_ready_ns\":{},\"first_data_ns\":{},\"capture_stopped_ns\":{},\"acquisition\":\"PENDING_OPERATOR_FINALIZATION\",\"continuity\":\"NOT_EVALUATED\",\"joined\":{},\"stopped\":{},\"generation\":{},\"observed_bytes\":{},\"observed_frames\":{},\"stored_bytes\":{},\"stored_frames\":{},\"written_payload_bytes\":{},\"written_event_bytes\":{},\"events\":{},\"counts_match\":{},\"write_failed\":{},\"first_fault\":{},\"admission_fault\":{},\"server_record_overflow\":\"UNKNOWN\",\"payload_sha256\":null,\"metadata_sha256\":null}}\n",
            self.binding,
            declared.as_nanos(),
            observer_failed,
            option_json(
                status
                    .first_ready
                    .map(|at| at.saturating_duration_since(recording.armed_at).as_nanos())
            ),
            option_json(
                status
                    .first_data
                    .map(|at| at.saturating_duration_since(recording.armed_at).as_nanos())
            ),
            option_json(
                status
                    .stopped_at
                    .map(|at| at.saturating_duration_since(recording.armed_at).as_nanos())
            ),
            status.joined,
            status.stopped,
            status.generation,
            status.observed_bytes,
            option_json(status.observed_frames),
            status.stored_bytes,
            option_json(status.stored_frames),
            payload_bytes,
            event_bytes,
            status.events,
            counts_match,
            write_error.is_some(),
            fault_json(status.first_fault),
            fault_json(status.admission_fault)
        );
        let mut receipt_bytes = 0;
        write_bounded(
            &mut self.receipt,
            receipt.as_bytes(),
            RECEIPT_CAP,
            &mut receipt_bytes,
        )?;
        self.receipt.sync_all().map_err(|e| e.to_string())?;
        if let Some(error) = write_error {
            return Err(error);
        }
        if !counts_match {
            return Err("raw persisted counters disagree".into());
        }
        if status.first_fault.is_some() {
            return Err("raw acquisition invalid; forensic files retained".into());
        }
        Ok(())
    }
}
fn write_bounded(
    writer: &mut impl Write,
    bytes: &[u8],
    cap: usize,
    written: &mut usize,
) -> Result<(), String> {
    if bytes.len() > cap.saturating_sub(*written) {
        return Err("raw output file cap".into());
    }
    let mut remaining = bytes;
    while !remaining.is_empty() {
        match writer.write(remaining) {
            Ok(0) => return Err("raw output write returnedzero".into()),
            Ok(count) => {
                *written += count;
                remaining = &remaining[count..];
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(())
}
// A failed retirement retains its owner until main terminates the process. It is
// not a join acknowledgement; the outer supervisor must prove process/native absence.
struct RunFailure<T = MonitorCapture> {
    message: String,
    retained_monitor: Option<Box<T>>,
}
impl<T> RunFailure<T> {
    fn retaining(message: String, owner: T) -> Self {
        Self {
            message,
            retained_monitor: Some(Box::new(owner)),
        }
    }
}
impl From<String> for RunFailure {
    fn from(message: String) -> Self {
        Self {
            message,
            retained_monitor: None,
        }
    }
}
fn emit_raw_event(
    output: &mut impl Write,
    event: &str,
    config: &Config,
    status: MonitorRawStatus,
    start: Instant,
) -> Result<(), String> {
    writeln!(output, "{{\"event\":\"{event}\",\"binding\":\"{}\",\"monitor\":\"{}\",\"elapsed_ns\":{},\"generation\":{},\"identity\":{},\"ready\":{},\"first_data\":{},\"stored_bytes\":{},\"first_fault\":{},\"admission_fault\":{},\"joined\":{},\"server_record_overflow\":\"UNKNOWN\"}}",
        config.raw.as_ref().expect("raw config").binding, config.monitor,
        start.elapsed().as_nanos(), status.generation, identity_json(status.identity),
        status.ready, status.first_data.is_some(), status.stored_bytes,
        fault_json(status.first_fault), fault_json(status.admission_fault), status.joined)
        .map_err(|error| error.to_string())?;
    output.flush().map_err(|error| error.to_string())
}
fn run(config: Config) -> Result<(), RunFailure> {
    // All output paths are exclusively created before any native acquisition.
    let mut raw_files = config.raw.as_ref().map(RawFiles::create).transpose()?;
    let raw_arm = Instant::now();
    let target = MonitorTarget::MonitorSource(config.monitor.clone());
    let mut monitor = if raw_files.is_some() {
        MonitorCapture::new_with_raw_trace(
            target,
            MonitorRawLimits::new(NonZeroU64::new(MONITOR_RAW_MAX_FRAMES).expect("positive cap"))
                .map_err(|e| e.to_string())?,
        )
    } else {
        MonitorCapture::new(target)
    }
    .map_err(|e| e.to_string())?;
    let mut playback: Option<Playback> = None;
    let mut frames = 0;
    let mut start = Instant::now();
    let mut output = io::BufWriter::new(io::stdout().lock());
    let operation = (|| -> Result<(), String> {
        playback = config
            .stimulus
            .as_ref()
            .map(|sink| {
                Playback::new(PlaybackOptions {
                    sink: Some(sink.clone()),
                    volume: 1.,
                    muted: false,
                })
            })
            .transpose()
            .map_err(|e| e.to_string())?;
        start = if raw_files.is_some() {
            raw_arm
        } else {
            Instant::now()
        };
        writeln!(output, "{{\"event\":\"start\",\"wall_unix_ms\":{},\"monitor\":\"{}\",\"duration_ms\":{},\"stimulus\":{},\"post_segments\":\"silence\"}}", wall_ns()? as f64 / 1_000_000., config.monitor, config.duration.as_millis(), playback.is_some()).map_err(|e| e.to_string())?;
        output.flush().map_err(|e| e.to_string())?;
        if let Some(playback) = &playback {
            playback.start();
        }
        let mut last_raw = None;
        let mut raw_ready_sent = false;
        let mut raw_data_sent = false;
        let mut last = None;
        while start.elapsed() < config.duration {
            if let Some(playback) = &playback {
                for _ in 0..8 {
                    let snapshot = playback.snapshot();
                    if let Some(error) = snapshot.error {
                        return Err(error.to_string());
                    }
                    if snapshot.queued_frames >= 2400 {
                        break;
                    }
                    let mut pcm = [0.; 960];
                    for (i, frame) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                        *frame = sample(&config.segments, frames + i as u64);
                    }
                    match playback
                        .submit(&pcm, Duration::from_secs_f64(frames as f64 / 48_000.))
                        .map_err(|e| e.to_string())?
                    {
                        SubmitStatus::Accepted => frames += 480,
                        SubmitStatus::Full => break,
                    }
                }
            }
            let now = Instant::now();
            if let Some(status) = monitor.raw_status() {
                let key = (
                    status.generation,
                    status.ready,
                    status.first_data.is_some(),
                    status.first_fault,
                    status.admission_fault,
                );
                if last_raw != Some(key) {
                    last_raw = Some(key);
                    if status.first_ready.is_some() && !raw_ready_sent {
                        emit_raw_event(&mut output, "raw_ready", &config, status, start)?;
                        raw_ready_sent = true;
                    }
                    if status.first_data.is_some() && !raw_data_sent {
                        emit_raw_event(&mut output, "raw_first_data", &config, status, start)?;
                        raw_data_sent = true;
                    }
                    emit_raw_event(&mut output, "raw_status", &config, status, start)?;
                }
            }
            let snapshot = monitor.snapshot(now);
            let key = (snapshot.generation, snapshot.sequence, snapshot.state);
            if raw_files.is_none() && last != Some(key) {
                last = Some(key);
                let now_unix_ns = wall_ns()?;
                let wall = now_unix_ns as f64 / 1_000_000.;
                let age_ms = snapshot
                    .captured_at
                    .map(|at| now.saturating_duration_since(at).as_secs_f64() * 1000.);
                let age_ns = snapshot
                    .captured_at
                    .map(|at| now.saturating_duration_since(at).as_nanos());
                let captured_age_ns = age_ns.map_or_else(|| "null".into(), |age| age.to_string());
                let capture_epoch_ns = age_ns.map_or_else(
                    || "null".into(),
                    |age| now_unix_ns.saturating_sub(age).to_string(),
                );
                let age = age_ms.map_or_else(|| "null".into(), |age| age.to_string());
                let captured_wall =
                    age_ms.map_or_else(|| "null".into(), |age| (wall - age).to_string());
                let monotonic = snapshot
                    .captured_at
                    .map_or_else(|| "null".into(), |at| format!("\"{at:?}\""));
                writeln!(output, "{{\"event\":\"spectrum\",\"now_unix_ns\":{now_unix_ns},\"captured_age_ns\":{captured_age_ns},\"captured_unix_ns_estimate\":{capture_epoch_ns},\"wall_unix_ms\":{wall},\"captured_unix_ms_estimate\":{captured_wall},\"capture_age_ms\":{age},\"captured_at_monotonic\":{monotonic},\"generation\":{},\"sequence\":{},\"state\":\"{:?}\",\"rms\":{:?},\"peak\":{:?},\"left\":{:?},\"right\":{:?}}}", snapshot.generation, snapshot.sequence, snapshot.state, snapshot.rms, snapshot.peak, snapshot.left, snapshot.right).map_err(|e| e.to_string())?;
                output.flush().map_err(|e| e.to_string())?;
            }
            thread::sleep(Duration::from_millis(2));
        }
        if let Some(error) = playback
            .as_ref()
            .and_then(|playback| playback.snapshot().error)
        {
            return Err(error.to_string());
        }
        writeln!(output, "{{\"event\":\"stop_request\",\"wall_unix_ns\":{},\"elapsed_ns\":{},\"submitted_frames\":{frames}}}", wall_ns()?, start.elapsed().as_nanos()).map_err(|e| e.to_string())?;
        output.flush().map_err(|e| e.to_string())?;
        Ok(())
    })();
    // Always attempt all native retirements, even after observer/stdout failure.
    let mut failure = operation.err();
    if let Some(playback) = &mut playback
        && let Err(error) = playback.retire()
    {
        failure.get_or_insert(error.to_string());
    }
    let cleanup = monitor.stop();
    if let Err(error) = &cleanup {
        failure.get_or_insert(error.to_string());
        return Err(RunFailure::retaining(
            failure.expect("cleanup error"),
            monitor,
        ));
    }
    if let Some(status) = monitor.raw_status()
        && let Err(error) = emit_raw_event(&mut output, "raw_stop", &config, status, start)
    {
        failure.get_or_insert(error);
    }
    if cleanup.is_ok()
        && let Some(files) = raw_files.as_mut()
    {
        match monitor.take_raw_recording() {
            Ok(recording) => {
                if let Err(error) = files.persist(&recording, config.duration, failure.is_some()) {
                    failure.get_or_insert(error);
                }
            }
            Err(error) => {
                failure.get_or_insert(error.to_string());
            }
        }
    }
    if let Some(error) = failure {
        return Err(error.into());
    }
    writeln!(output, "{{\"event\":\"stop\",\"wall_unix_ms\":{},\"elapsed_ms\":{},\"submitted_frames\":{frames}}}", wall_ns()? as f64 / 1_000_000., start.elapsed().as_millis()).map_err(|e| e.to_string())?;
    output.flush().map_err(|e| e.to_string().into())
}

fn main() -> std::process::ExitCode {
    let result = config(std::env::args().skip(1))
        .map_err(RunFailure::from)
        .and_then(run);
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("audio_daily_probe: {}", error.message);
            if error.retained_monitor.is_some() {
                // exit does not unwind/drop the live owner or retry the 3s stop.
                // No recording is exported; cleanup remains unconfirmed externally.
                std::process::exit(1);
            }
            std::process::ExitCode::FAILURE
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn raw_trace_terminal_failure_retains_owner_through_reporting() {
        struct Owner(std::sync::Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Owner {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let failure = RunFailure::retaining("unconfirmed join".into(), Owner(dropped.clone()));
        assert_eq!(failure.message, "unconfirmed join");
        assert!(failure.retained_monitor.is_some());
        assert!(!dropped.load(std::sync::atomic::Ordering::SeqCst));
        // main calls process::exit while this value is alive. The test does not exit.
        drop(failure);
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    }
    #[test]
    fn rejects_unsafe_names_unbounded_duration_and_invalid_schedule_without_native_work() {
        let args = |values: &[&str]| values.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>();
        assert!(config(args(&["--monitor", "microphone", "--duration", "1"])).is_err());
        assert!(
            config(args(&[
                "--monitor",
                "wlr_audio_test_x.monitor",
                "--duration",
                "601"
            ]))
            .is_err()
        );
        assert!(segments("nan:440:1:1:100").is_err());
        assert!(segments("10:440:1:1:100").is_err());
        assert!(segments("440:440:1:1:600001").is_err());
        let schedule = segments("750:3000:0.5:0.25:100,0:0:0:0:100").unwrap();
        assert!(sample(&schedule, 48).iter().any(|sample| *sample != 0.));
        assert_eq!(sample(&schedule, 4800), [0.; 2]);
        assert_eq!(sample(&schedule, 9600), [0.; 2]);
        assert!(
            config(args(&[
                "--monitor",
                "wlr_audio_test_x.monitor",
                "--duration",
                "1",
                "--stimulus",
                "wlr_audio_test_y",
                "--segments",
                "0:0:0:0:100"
            ]))
            .is_err()
        );
    }
    fn raw_args(extra: &[&str]) -> Vec<String> {
        let mut args = vec![
            "--monitor".into(),
            "wlr_audio_test_x.monitor".into(),
            "--duration".into(),
            "1".into(),
        ];
        args.extend(extra.iter().map(|value| (*value).into()));
        args
    }
    struct Directory(PathBuf);
    impl Directory {
        fn new() -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "wlr-raw-files-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn forensic(joined: bool) -> MonitorRawRecording {
        MonitorRawRecording {
            armed_at: Instant::now(),
            bytes: Vec::new(),
            events: Vec::new(),
            status: MonitorRawStatus {
                generation: 1,
                identity: None,
                ready: false,
                first_ready: None,
                first_data: None,
                observed_bytes: 0,
                observed_frames: Some(0),
                stored_bytes: 0,
                stored_frames: Some(0),
                events: 0,
                max_frames: 480,
                max_events: 4096,
                first_fault: Some(wlr_audio::MonitorRawFault::NoData),
                admission_fault: None,
                stopped: true,
                stopped_at: Some(Instant::now()),
                joined,
                server_overflow_observable: false,
                server_overflow_count: None,
            },
        }
    }
    #[test]
    fn raw_trace_barrier_schema_preserves_both_faults_and_named_events() {
        let config = config(raw_args(&[
            "--raw-output-dir",
            "unused",
            "--raw-binding",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ]))
        .unwrap();
        let mut status = forensic(true).status;
        status.admission_fault = Some(wlr_audio::MonitorRawFault::FrameCap);
        let mut output = Vec::new();
        for event in ["raw_ready", "raw_first_data", "raw_stop"] {
            emit_raw_event(&mut output, event, &config, status, Instant::now()).unwrap();
        }
        let output = String::from_utf8(output).unwrap();
        assert_eq!(output.lines().count(), 3);
        for event in ["raw_ready", "raw_first_data", "raw_stop"] {
            assert!(output.contains(&format!("\"event\":\"{event}\"")));
        }
        assert_eq!(output.matches("\"first_fault\":\"NoData\"").count(), 3);
        assert_eq!(
            output.matches("\"admission_fault\":\"FrameCap\"").count(),
            3
        );
        assert_eq!(
            output
                .matches("\"server_record_overflow\":\"UNKNOWN\"")
                .count(),
            3
        );
    }
    #[test]
    fn raw_trace_cli_requires_binding_pair_owned_route_and_bounded_wall() {
        let hash = "ab".repeat(32);
        assert!(config(raw_args(&["--raw-output-dir", "out"])).is_err());
        assert!(config(raw_args(&["--raw-binding", &hash])).is_err());
        assert!(
            config(raw_args(&[
                "--raw-output-dir",
                "out",
                "--raw-binding",
                "bad"
            ]))
            .is_err()
        );
        let mut args = raw_args(&["--raw-output-dir", "out", "--raw-binding", &hash]);
        args[3] = "10.001".into();
        assert!(config(args).is_err());
        assert!(
            config(raw_args(&[
                "--raw-output-dir",
                "out",
                "--raw-binding",
                &hash
            ]))
            .unwrap()
            .raw
            .is_some()
        );
        assert!(
            config(raw_args(&[
                "--raw-output-dir",
                "out",
                "--raw-binding",
                &hash,
                "--stimulus",
                "wlr_audio_test_x",
                "--segments",
                "750:3000:0.5:0.25:100"
            ]))
            .is_err()
        );
    }
    #[test]
    fn raw_trace_files_refuse_overwrite_and_export_only_postjoin() {
        let root = Directory::new();
        let directory = root.0.join("run");
        let config = RawOutput {
            directory: directory.clone(),
            binding: "ab".repeat(32),
        };
        let mut files = RawFiles::create(&config).unwrap();
        assert!(RawFiles::create(&config).is_err());
        assert!(
            files
                .persist(&forensic(false), Duration::from_secs(1), false)
                .is_err()
        );
        assert_eq!(
            fs::metadata(directory.join("capture.f32le")).unwrap().len(),
            0
        );
        assert_eq!(
            fs::metadata(directory.join("capture.receipt.json"))
                .unwrap()
                .len(),
            0
        );
        assert!(
            files
                .persist(&forensic(true), Duration::from_secs(1), false)
                .is_err()
        );
        let receipt = fs::read_to_string(directory.join("capture.receipt.json")).unwrap();
        assert!(receipt.contains("\"first_fault\":\"NoData\""));
        assert!(receipt.contains("\"finalized\":false"));
        assert!(receipt.contains("\"payload_sha256\":null"));
        assert!(receipt.contains("PENDING_OPERATOR_FINALIZATION"));
        assert!(!receipt.contains("COMPLETE"));
        let metadata = fs::read_to_string(directory.join("capture.events.jsonl")).unwrap();
        assert_eq!(metadata.lines().count(), 2);
        assert!(metadata.contains("UNKNOWN"));
    }
    #[test]
    fn raw_trace_file_cap_and_partial_io_failure_keep_truthful_byte_counts() {
        struct Broken {
            bytes: Vec<u8>,
        }
        impl Write for Broken {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if self.bytes.len() >= 3 {
                    return Err(io::Error::other("injected output failure"));
                }
                let count = bytes.len().min(3 - self.bytes.len());
                self.bytes.extend_from_slice(&bytes[..count]);
                Ok(count)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut bytes = Vec::new();
        let mut written = 0;
        assert!(write_bounded(&mut bytes, &[0; 8], 7, &mut written).is_err());
        assert!(bytes.is_empty());
        assert_eq!(written, 0);
        let mut broken = Broken { bytes: Vec::new() };
        assert!(write_bounded(&mut broken, &[1; 8], 8, &mut written).is_err());
        assert_eq!(written, 3);
        assert_eq!(broken.bytes, [1; 3]);
        let root = Directory::new();
        let directory = root.0.join("run");
        let mut files = RawFiles::create(&RawOutput {
            directory: directory.clone(),
            binding: "ab".repeat(32),
        })
        .unwrap();
        // Read-only payload forces an actual filesystem write error, postjoin only.
        files.payload = File::open(directory.join("capture.f32le")).unwrap();
        let mut recording = forensic(true);
        recording.bytes = vec![1; 8];
        recording.status.stored_bytes = 8;
        recording.status.stored_frames = Some(1);
        assert!(
            files
                .persist(&recording, Duration::from_secs(1), false)
                .is_err()
        );
        let receipt = fs::read_to_string(directory.join("capture.receipt.json")).unwrap();
        assert!(receipt.contains("\"write_failed\":true"));
        assert!(receipt.contains("\"written_payload_bytes\":0"));
        assert!(receipt.contains("\"counts_match\":false"));
    }
}
