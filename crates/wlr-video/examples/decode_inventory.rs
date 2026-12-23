//! Bounded retained-file evidence; private hardware profile requires an explicit build variant.
mod decode_profile;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::Path,
    thread,
    time::{Duration, Instant},
};
use wlr_video::{DecodePoll, PrepareCancel, VideoDecoder, VideoError, VideoFrame};

const MAX_FRAME_BYTES: usize = 8_388_608 * 4;
const MAX_CASE_BYTES: usize = 16 * MAX_FRAME_BYTES;

fn kind(error: &VideoError) -> &'static str {
    match error {
        VideoError::Cancelled => "cancelled",
        VideoError::Cleanup(_) => "cleanup",
        VideoError::Io(_) => "io",
        VideoError::Json(_) => "json",
        VideoError::Limit(_) => "limit",
        VideoError::Unsupported(_) => "unsupported",
        VideoError::Protocol(_) => "protocol",
        VideoError::Timeout(_) => "timeout",
        VideoError::Unreadable(_) | VideoError::Undecodable(_) | VideoError::Backend(_, _) => {
            "backend"
        }
    }
}
fn error_fact(error: &VideoError) -> Value {
    json!({"kind":kind(error),"reason":error.to_string()})
}
fn children() -> Result<Vec<u32>, VideoError> {
    let mut children = Vec::new();
    for task in fs::read_dir("/proc/self/task")? {
        let text = match fs::read_to_string(task?.path().join("children")) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        for pid in text.split_whitespace() {
            children.push(pid.parse().map_err(|_| VideoError::Protocol("child PID"))?);
        }
    }
    children.sort_unstable();
    children.dedup();
    Ok(children)
}
fn shape(frame: &VideoFrame, previous: Option<Duration>) -> Result<(), VideoError> {
    shape_timing(frame, previous)?;
    opaque(frame)
}

fn shape_timing(frame: &VideoFrame, previous: Option<Duration>) -> Result<(), VideoError> {
    let bytes = (frame.width as usize)
        .checked_mul(frame.height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or(VideoError::Limit("frame extent"))?;
    if frame.width == 0
        || frame.height == 0
        || bytes > MAX_FRAME_BYTES
        || bytes != frame.rgba.len()
        || frame.stride != frame.width as usize * 4
    {
        return Err(VideoError::Protocol("prefix RGBA shape"));
    }
    if frame.duration.is_zero()
        || frame.duration > Duration::from_secs(60)
        || previous.is_some_and(|pts| frame.pts <= pts)
        || (previous.is_none() && !frame.pts.is_zero())
    {
        return Err(VideoError::Protocol("prefix frame timing"));
    }
    Ok(())
}

fn opaque(frame: &VideoFrame) -> Result<(), VideoError> {
    if frame.alpha != wlr_video::VideoAlphaMode::Opaque {
        return Err(VideoError::Protocol("opaque verifier requires Opaque mode"));
    }
    if frame
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .any(|pixel| pixel[3] != 255)
    {
        return Err(VideoError::Protocol("prefix opaque alpha"));
    }
    Ok(())
}
fn prefix(
    input: File,
    output: &Path,
    count: usize,
    timeout: Duration,
    byte_cap: usize,
    seek: Option<i64>,
    require_eof: bool,
) -> Value {
    let started = Instant::now();
    let mut records = Vec::new();
    let mut used = 0usize;
    let mut eof = false;
    let mut decoder = match VideoDecoder::open_cancellable(input, &PrepareCancel::new()) {
        Ok(decoder) => decoder,
        Err(error) => {
            return json!({"decode":"failed","error":error_fact(&error),"frames":records,
            "stop":{"status":"open_failed","children_after":children().ok()}});
        }
    };
    let info = json!({"width":decoder.info().width,"height":decoder.info().height,
        "codec":decoder.info().codec,"color_assumptions":decoder.info().color_assumptions});
    let result: Result<(), VideoError> = (|| {
        if let Some(source) = seek {
            decoder.seek_to_source(source)?;
        }
        let mut previous = None;
        let mut first_source = None;
        for index in 0..count {
            let frame = loop {
                if started.elapsed() >= timeout {
                    return Err(VideoError::Timeout("prefix case"));
                }
                match decoder.poll_frame()? {
                    DecodePoll::Frame(frame) => break frame,
                    DecodePoll::Yuv420Frame(_) => {
                        return Err(VideoError::Protocol(
                            "RGBA-only evidence mode received YUV 4:2:0",
                        ));
                    }
                    DecodePoll::DmabufFrame(_) => {
                        return Err(VideoError::Protocol(
                            "RGBA-only evidence mode received dmabuf",
                        ));
                    }
                    DecodePoll::Pending => thread::sleep(Duration::from_millis(1)),
                    DecodePoll::Eof => {
                        eof = true;
                        return Ok(());
                    }
                }
            };
            shape(&frame, previous)?;
            if frame.width != decoder.info().width || frame.height != decoder.info().height {
                return Err(VideoError::Protocol("prefix changed extent"));
            }
            let first = *first_source.get_or_insert(frame.source_pts);
            let normalized = i128::from(frame.source_pts) - i128::from(first);
            if normalized < 0 || (normalized - frame.pts.as_nanos() as i128).abs() > 1 {
                return Err(VideoError::Protocol("source/normalized prefix PTS"));
            }
            let next_used = used
                .checked_add(frame.rgba.len())
                .ok_or(VideoError::Limit("prefix output"))?;
            if next_used > byte_cap {
                return Err(VideoError::Limit("prefix output"));
            }
            let name = format!("frame-{index:02}.rgba");
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(output.join(&name))?;
            file.write_all(&frame.rgba)?;
            file.sync_all()?;
            used = next_used;
            records.push(
                json!({"file":name,"source_pts_ns":frame.source_pts,"pts_ns":frame.pts.as_nanos(),
                "duration_ns":frame.duration.as_nanos(),"width":frame.width,"height":frame.height,
                "stride":frame.stride,"bytes":frame.rgba.len(),"opaque":true}),
            );
            previous = Some(frame.pts);
            // The pixels are released here. Only small per-frame facts are retained.
        }
        if require_eof {
            loop {
                if started.elapsed() >= timeout {
                    return Err(VideoError::Timeout("prefix EOF"));
                }
                match decoder.poll_frame()? {
                    DecodePoll::Eof => {
                        eof = true;
                        break;
                    }
                    DecodePoll::Yuv420Frame(_) => {
                        return Err(VideoError::Protocol(
                            "RGBA-only evidence mode received YUV 4:2:0",
                        ));
                    }
                    DecodePoll::DmabufFrame(_) => {
                        return Err(VideoError::Protocol(
                            "RGBA-only evidence mode received dmabuf",
                        ));
                    }
                    DecodePoll::Pending => thread::sleep(Duration::from_millis(1)),
                    DecodePoll::Frame(_) => {
                        return Err(VideoError::Protocol("extra frame beyond exact prefix"));
                    }
                }
            }
        }
        Ok(())
    })();
    // Explicit stop is observed before Drop and before any external supervisor cleanup.
    let stop_started = Instant::now();
    let stop = decoder.stop();
    let after = children();
    let stop_fact = match (stop, after) {
        (Ok(()), Ok(pids)) if pids.is_empty() => {
            json!({"status":"joined_child_empty","children_after":pids,
            "elapsed_ns":stop_started.elapsed().as_nanos()})
        }
        (stop, after) => {
            json!({"status":"failed","kind":"cleanup","stop_error":stop.err().map(|e|e.to_string()),
            "children_after":after.as_ref().ok(),"census_error":after.err().map(|e|e.to_string())})
        }
    };
    let ok = result.is_ok() && !records.is_empty() && stop_fact["status"] == "joined_child_empty";
    json!({"decode":if ok {"ok"} else {"failed"},"error":result.err().as_ref().map(error_fact),
        "info":info,"frames":records,"raw_bytes":used,"eof_observed":eof,
        "scope":if eof {"actual_eof"} else {"bounded_prefix_only_no_cycle_claim"},
        "stop":stop_fact,"elapsed_ns":started.elapsed().as_nanos(),"version":env!("CARGO_PKG_VERSION")})
}
// Actual original-file EOF loops; only first16 pixel frames per loop are saved.
fn backend_status_fact(status: Option<wlr_video::VideoBackendStatus>) -> Value {
    match status {
        Some(status) => json!({"backend":format!("{:?}", status.backend),
            "attempt":status.attempt,"first_frame_published":status.first_frame_published,
            "fallback_reason":status.fallback_reason.map(|reason| format!("{reason:?}"))}),
        None => Value::Null,
    }
}

fn rgba_sha256(pixels: &[u8]) -> String {
    format!("{:x}", Sha256::digest(pixels))
}

#[derive(Clone, Copy)]
enum CycleProof {
    Legacy,
    CpuReference,
    Hardware,
    SoftwarePolicy,
    HardwarePreferredPolicy,
}
impl CycleProof {
    fn policy(self) -> Option<wlr_video::VideoDecodePolicy> {
        match self {
            Self::SoftwarePolicy => Some(wlr_video::VideoDecodePolicy::Software),
            Self::HardwarePreferredPolicy => Some(wlr_video::VideoDecodePolicy::HardwarePreferred),
            _ => None,
        }
    }
    fn count(self) -> usize {
        match self {
            Self::CpuReference => 1,
            Self::Hardware
            | Self::Legacy
            | Self::SoftwarePolicy
            | Self::HardwarePreferredPolicy => 2,
        }
    }
}

fn cycles(
    input: File,
    output: &Path,
    frame_cap: usize,
    timeout: Duration,
    byte_cap: usize,
    proof: CycleProof,
) -> Value {
    let started = Instant::now();
    let mut loops = Vec::new();
    let mut profile = decode_profile::Profile::new();
    let open_mark = profile.begin();
    let mut used = 0usize;
    let mut hashed_bytes = 0_u64;
    let opened = match proof.policy() {
        Some(policy) => {
            VideoDecoder::open_cancellable_with_policy(input, &PrepareCancel::new(), policy)
        }
        None => VideoDecoder::open_cancellable(input, &PrepareCancel::new()),
    };
    let mut decoder = match opened {
        Ok(decoder) => decoder,
        Err(error) => {
            return json!({"decode":"failed","error":error_fact(&error),"loops":loops,
            "stop":{"status":"open_failed","children_after":children().ok()}});
        }
    };
    profile.end("open", open_mark);
    let mut active_cycle = 0;
    let info = json!({"width":decoder.info().width,"height":decoder.info().height,
        "codec":decoder.info().codec,"color_assumptions":decoder.info().color_assumptions});
    let result: Result<(), VideoError> = (|| {
        for cycle in 0..proof.count() {
            active_cycle = cycle;
            if cycle != 0 {
                let mark = profile.begin();
                let restarted = decoder.restart();
                profile.end("restart", mark);
                restarted?;
            }
            let name = format!("loop-{cycle}");
            fs::create_dir(output.join(&name))?;
            let facts_name = format!("{name}.frames.jsonl");
            let mut facts = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(output.join(&facts_name))?;
            let mut previous = None;
            let mut first_source = None;
            let mut count = 0usize;
            let mut end = Duration::ZERO;
            let mut saved = Vec::new();
            loop {
                if started.elapsed() >= timeout {
                    return Err(VideoError::Timeout("actual cycle case"));
                }
                let poll_mark = profile.begin();
                let polled = decoder.poll_frame();
                profile.end(
                    if matches!(polled, Ok(DecodePoll::Frame(_))) {
                        "frame_poll"
                    } else {
                        "pending_eof_error_poll"
                    },
                    poll_mark,
                );
                let frame = match polled? {
                    DecodePoll::Yuv420Frame(_) => {
                        return Err(VideoError::Protocol(
                            "RGBA-only evidence mode received YUV 4:2:0",
                        ));
                    }
                    DecodePoll::DmabufFrame(_) => {
                        return Err(VideoError::Protocol(
                            "RGBA-only evidence mode received dmabuf",
                        ));
                    }
                    DecodePoll::Pending => {
                        let mark = profile.begin();
                        thread::sleep(Duration::from_millis(1));
                        profile.end("pending_sleep", mark);
                        continue;
                    }
                    DecodePoll::Eof => break,
                    DecodePoll::Frame(frame) => frame,
                };
                if count >= frame_cap {
                    return Err(VideoError::Limit("actual cycle frame count"));
                }
                let mark = profile.begin();
                let checked = shape_timing(&frame, previous);
                profile.end("shape_timing", mark);
                checked?;
                let mark = profile.begin();
                let checked = opaque(&frame);
                profile.end("alpha_scan", mark);
                checked?;
                profile.frame(cycle, count, frame.source_pts);
                if frame.width != decoder.info().width || frame.height != decoder.info().height {
                    return Err(VideoError::Protocol("cycle changed extent"));
                }
                let first = *first_source.get_or_insert(frame.source_pts);
                let difference =
                    i128::from(frame.source_pts) - i128::from(first) - frame.pts.as_nanos() as i128;
                if difference.abs() > 1 {
                    return Err(VideoError::Protocol("cycle normalized source PTS"));
                }
                let raw_name = format!("frame-{count:02}.rgba");
                let mut record = json!({"index":count,"source_pts_ns":frame.source_pts,"pts_ns":frame.pts.as_nanos(),
                    "duration_ns":frame.duration.as_nanos(),"width":frame.width,"height":frame.height,
                    "stride":frame.stride,"bytes":frame.rgba.len(),"opaque":true});
                if !matches!(proof, CycleProof::Legacy) {
                    let mark = profile.begin();
                    let rgba_sha256 = rgba_sha256(&frame.rgba);
                    hashed_bytes = hashed_bytes
                        .checked_add(frame.rgba.len() as u64)
                        .ok_or(VideoError::Limit("hashed bytes"))?;
                    profile.end("full_frame_sha256", mark);
                    record["sha256"] = json!(rgba_sha256);
                }
                if count < 16 {
                    used = used
                        .checked_add(frame.rgba.len())
                        .ok_or(VideoError::Limit("cycle output"))?;
                    if used > byte_cap {
                        return Err(VideoError::Limit("cycle output"));
                    }
                    let mut file = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(output.join(&name).join(&raw_name))?;
                    let mark = profile.begin();
                    let written = file.write_all(&frame.rgba);
                    profile.end("prefix_write", mark);
                    written?;
                    let mark = profile.begin();
                    let synced = file.sync_all();
                    profile.end("prefix_sync", mark);
                    synced?;
                    record["file"] = json!(raw_name);
                    saved.push(record.clone()); // At most16 small facts, never pixel buffers.
                }
                let mark = profile.begin();
                let serialized = serde_json::to_vec(&record);
                profile.end("facts_serialization", mark);
                let mut line = serialized?;
                line.push(b'\n');
                if line.len() > 1024 {
                    return Err(VideoError::Limit("cycle frame fact"));
                }
                used = used
                    .checked_add(line.len())
                    .ok_or(VideoError::Limit("cycle output"))?;
                if used > byte_cap {
                    return Err(VideoError::Limit("cycle output"));
                }
                let mark = profile.begin();
                let written = facts.write_all(&line);
                profile.end("facts_write", mark);
                written?;
                end = frame
                    .pts
                    .checked_add(frame.duration)
                    .ok_or(VideoError::Limit("cycle timestamp"))?;
                previous = Some(frame.pts);
                count += 1;
            }
            let mark = profile.begin();
            let synced = facts.sync_all();
            profile.end("facts_sync", mark);
            synced?;
            let duration = decoder
                .cycle_duration()
                .ok_or(VideoError::Protocol("actual EOF cycle missing"))?;
            if count == 0 || duration != end {
                return Err(VideoError::Protocol("actual EOF cycle end"));
            }
            let pids = children()?;
            if !pids.is_empty() {
                return Err(VideoError::Cleanup(
                    "cycle EOF left child before restart".into(),
                ));
            }
            profile.finish_loop(cycle, true);
            let mut loop_fact = json!({"directory":name,"facts_file":facts_name,"frame_count":count,
                "cycle_duration_ns":duration.as_nanos(),"actual_eof":true,"children_before_restart":pids,
                "frames":saved,"first_source_pts_ns":first_source});
            if proof.policy().is_some() {
                loop_fact["backend_status"] = backend_status_fact(decoder.backend_status());
            }
            loops.push(loop_fact);
        }
        Ok(())
    })();
    if result.is_err() {
        profile.finish_loop(active_cycle, false);
    }
    let mark = profile.begin();
    let stop = decoder.stop();
    profile.end("stop", mark);
    profile.finish_teardown();
    let after = children();
    let stop_fact = match (stop, after) {
        (Ok(()), Ok(pids)) if pids.is_empty() => {
            json!({"status":"joined_child_empty","children_after":pids})
        }
        (stop, after) => {
            json!({"status":"failed","kind":"cleanup","stop_error":stop.err().map(|e|e.to_string()),
            "children_after":after.as_ref().ok(),"census_error":after.err().map(|e|e.to_string())})
        }
    };
    let mut report = json!({"decode":if result.is_ok() && loops.len()==proof.count() && stop_fact["status"]=="joined_child_empty" {"ok"} else {"failed"},
        "error":result.err().as_ref().map(error_fact),"loops":loops,"info":info,"stop":stop_fact,
        "scope":"actual_original_eof_all_frames_sha256_saved_prefix_pixels", "required_cycles":proof.count(),"artifact_bytes":used,"hashed_rgba_bytes":hashed_bytes,"hash_algorithm":"SHA-256 over complete RGBA bytes including alpha","diagnostic_profile":profile.value(),
        "elapsed_ns":started.elapsed().as_nanos(),"version":env!("CARGO_PKG_VERSION")});
    if let Some(policy) = proof.policy() {
        report["production_policy"] = json!(format!("{policy:?}"));
        report["last_backend_status"] = backend_status_fact(decoder.backend_status());
    }
    if matches!(proof, CycleProof::Legacy) {
        let object = report.as_object_mut().expect("cycle report object");
        object.remove("required_cycles");
        object.remove("hashed_rgba_bytes");
        object.remove("hash_algorithm");
        report["scope"] = json!("two_actual_original_eof_cycles_pixels_saved_prefix_only");
    }
    report
}

// Distinct fixture-only proof mode; ordinary opaque verification remains strict.
#[derive(Clone, Copy)]
enum PixelFixture {
    PackedAlpha,
    Sdr10,
    VpxAlpha,
    Vp8Gap,
    Interlaced,
    Vp9Sar,
}

fn pixel_fixture(input: File, output: &Path, timeout: Duration, kind: PixelFixture) -> Value {
    let sdr10 = matches!(kind, PixelFixture::Sdr10);
    let interlaced = matches!(kind, PixelFixture::Interlaced);
    let vp8_gap = matches!(kind, PixelFixture::Vp8Gap);
    let vp9_alpha = matches!(
        kind,
        PixelFixture::VpxAlpha | PixelFixture::Vp8Gap | PixelFixture::Vp9Sar
    );
    let (width, height, alpha) = match kind {
        PixelFixture::Sdr10 => (64, 32, wlr_video::VideoAlphaMode::Opaque),
        PixelFixture::Interlaced => (64, 64, wlr_video::VideoAlphaMode::Opaque),
        PixelFixture::Vp9Sar => (128, 64, wlr_video::VideoAlphaMode::Straight),
        PixelFixture::VpxAlpha | PixelFixture::Vp8Gap => {
            (64, 64, wlr_video::VideoAlphaMode::Straight)
        }
        PixelFixture::PackedAlpha => (8, 4, wlr_video::VideoAlphaMode::Straight),
    };
    let started = Instant::now();
    let mut stages = Vec::new();
    let mut decoder = match VideoDecoder::open_cancellable(input, &PrepareCancel::new()) {
        Ok(decoder) => decoder,
        Err(error) => {
            return json!({"decode":"failed","error":error_fact(&error),
            "stop":{"status":"open_failed","children_after":children().ok()}});
        }
    };
    let info = json!({"width":decoder.info().width,"height":decoder.info().height,
        "codec":decoder.info().codec,"alpha":format!("{:?}",decoder.info().alpha),
        "color_assumptions":decoder.info().color_assumptions});
    let result: Result<(), VideoError> = (|| {
        if decoder.info().width != width
            || decoder.info().height != height
            || decoder.info().alpha != alpha
        {
            return Err(VideoError::Protocol("alpha fixture admission"));
        }
        for stage in 0..3 {
            if stage > 0 {
                if !children()?.is_empty() {
                    return Err(VideoError::Cleanup(
                        "alpha pre-restart child remains".into(),
                    ));
                }
                if stage == 1 {
                    decoder.restart()?;
                } else {
                    decoder.seek_to_source(if interlaced {
                        140_000_000
                    } else if vp8_gap {
                        2_300_000_000
                    } else {
                        100_000_000
                    })?;
                }
            }
            let mut records = Vec::new();
            let mut previous = None;
            loop {
                if started.elapsed() >= timeout {
                    return Err(VideoError::Timeout("alpha fixture"));
                }
                match decoder.poll_frame()? {
                    DecodePoll::Yuv420Frame(_) => {
                        return Err(VideoError::Protocol(
                            "RGBA-only evidence mode received YUV 4:2:0",
                        ));
                    }
                    DecodePoll::DmabufFrame(_) => {
                        return Err(VideoError::Protocol(
                            "RGBA-only evidence mode received dmabuf",
                        ));
                    }
                    DecodePoll::Pending => thread::sleep(Duration::from_millis(1)),
                    DecodePoll::Eof => break,
                    DecodePoll::Frame(frame) => {
                        shape_timing(&frame, previous)?;
                        if frame.alpha != alpha
                            || frame.width != width
                            || frame.height != height
                            || records.len()
                                >= if interlaced {
                                    if stage == 2 { 9 } else { 16 }
                                } else if stage == 2 {
                                    1
                                } else {
                                    2
                                }
                        {
                            return Err(VideoError::Protocol("alpha fixture frame bounds"));
                        }
                        if sdr10 || interlaced {
                            opaque(&frame)?;
                        }
                        let name = format!("stage-{stage}-frame-{}.rgba", records.len());
                        let mut file = OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(output.join(&name))?;
                        file.write_all(&frame.rgba)?;
                        file.sync_all()?;
                        records.push(json!({"file":name,"alpha":format!("{:?}",alpha),"source_pts_ns":frame.source_pts,
                            "pts_ns":frame.pts.as_nanos(),"duration_ns":frame.duration.as_nanos(),
                            "width":frame.width,"height":frame.height,"stride":frame.stride,"bytes":frame.rgba.len()}));
                        previous = Some(frame.pts);
                    }
                }
            }
            if records.len()
                != if interlaced {
                    if stage == 2 { 9 } else { 16 }
                } else if stage == 2 {
                    1
                } else {
                    2
                }
            {
                return Err(VideoError::Protocol("alpha fixture exact EOF count"));
            }
            stages.push(json!({"stage":stage,"frames":records,"eof":true,
                "cycle_duration_ns":decoder.cycle_duration().map(|d|d.as_nanos()),
                "children_after_eof":children()?}));
        }
        Ok(())
    })();
    let stop = decoder.stop();
    let after = children();
    let clean = stop.is_ok() && after.as_ref().is_ok_and(Vec::is_empty);
    // Typed evidence only for this fixture mode; generic helper/error protocol stays exact.
    let vp9_alpha_failure = if vp9_alpha {
        match result.as_ref().err() {
            Some(VideoError::Backend(backend, code)) => {
                json!({"backend":backend,"exit_code":code})
            }
            _ => Value::Null,
        }
    } else {
        Value::Null
    };
    let mut report = json!({"decode":if result.is_ok() && clean {"ok"}else{"failed"},
        "error":result.err().as_ref().map(error_fact),"info":info,"stages":stages,
        "stop":{"status":if clean {"joined_child_empty"}else{"failed"},"kind":"cleanup",
            "error":stop.err().map(|e|e.to_string()),"children_after":after.ok()},
        "elapsed_ns":started.elapsed().as_nanos(),"scope":if sdr10 {"sdr10_fixture_only_not_corpus"}else if vp9_alpha {"vp9_alpha_fixture_only_not_corpus"}else{"alpha_fixture_only_not_opaque_corpus"}});
    if vp9_alpha {
        report["vp9_alpha_failure"] = vp9_alpha_failure;
    }
    report
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let output = args
        .next()
        .ok_or("usage: decode_inventory OUTPUT FRAMES TIMEOUT_MS BYTE_CAP < retained_file")?;
    let parse = |arg: Option<std::ffi::OsString>| -> Result<u64, Box<dyn std::error::Error>> {
        Ok(arg
            .ok_or("missing bounded argument")?
            .to_str()
            .ok_or("non-UTF8 argument")?
            .parse()?)
    };
    let count = parse(args.next())?;
    let millis = parse(args.next())?;
    let bytes = parse(args.next())?;
    let mode = args.next();
    let proof = match mode.as_deref().and_then(|value| value.to_str()) {
        Some("cpu-reference") => Some(CycleProof::CpuReference),
        Some("hardware-cycles") => Some(CycleProof::Hardware),
        Some("software-cycles") => Some(CycleProof::SoftwarePolicy),
        Some("hardware-preferred-cycles") => Some(CycleProof::HardwarePreferredPolicy),
        Some("cycles") => Some(CycleProof::Legacy),
        _ => None,
    };
    let actual_cycles = proof.is_some();
    let interlaced_mode = mode.as_deref() == Some(std::ffi::OsStr::new("interlaced-fixture"));
    let vp8_gap_mode = mode.as_deref() == Some(std::ffi::OsStr::new("vp8-alpha-gap-fixture"));
    let vp9_sar_mode = mode.as_deref() == Some(std::ffi::OsStr::new("vp9-alpha-sar-fixture"));
    let vp9_alpha_mode = vp9_sar_mode
        || vp8_gap_mode
        || mode.as_deref() == Some(std::ffi::OsStr::new("vp9-alpha-fixture"));
    let alpha_mode = mode.as_deref() == Some(std::ffi::OsStr::new("alpha-fixture"));
    let sdr10_mode = mode.as_deref() == Some(std::ffi::OsStr::new("sdr10-fixture"));
    let seek = mode
        .as_ref()
        .and_then(|value| value.to_str())
        .and_then(|value| value.strip_prefix("seek:"))
        .map(str::parse::<i64>)
        .transpose()?;
    if seek.is_some_and(|value| !(0..=604_800_000_000_000).contains(&value)) {
        return Err("seek argument limit".into());
    }
    let require_eof = seek.is_some() || mode.as_deref() == Some(std::ffi::OsStr::new("eof"));
    let frame_cap = if actual_cycles { 2048 } else { 16 };
    let timeout_cap = if actual_cycles { 60_000 } else { 10_000 };
    let output_cap = if matches!(proof, Some(CycleProof::CpuReference)) {
        MAX_CASE_BYTES
    } else if actual_cycles {
        2 * MAX_CASE_BYTES + 4 * 1024 * 1024
    } else {
        MAX_CASE_BYTES
    };
    if args.next().is_some()
        || (mode.is_some()
            && !actual_cycles
            && !require_eof
            && !alpha_mode
            && !sdr10_mode
            && !vp9_alpha_mode
            && !interlaced_mode)
        || (interlaced_mode && (count != 16 || bytes != 671744))
        || (alpha_mode && (count != 2 || bytes != 640))
        || (sdr10_mode && (count != 2 || bytes != 40960))
        || (vp9_alpha_mode && (count != 2 || bytes != if vp9_sar_mode { 163840 } else { 81920 }))
        || !(1..=frame_cap).contains(&count)
        || !(1..=timeout_cap).contains(&millis)
        || bytes == 0
        || bytes > output_cap as u64
    {
        return Err("prefix argument limit".into());
    }
    let input = File::from(rustix::io::dup(std::io::stdin())?);
    let result = if alpha_mode || sdr10_mode || vp9_alpha_mode || interlaced_mode {
        pixel_fixture(
            input,
            Path::new(&output),
            Duration::from_millis(millis),
            if vp9_sar_mode {
                PixelFixture::Vp9Sar
            } else if vp8_gap_mode {
                PixelFixture::Vp8Gap
            } else if interlaced_mode {
                PixelFixture::Interlaced
            } else if sdr10_mode {
                PixelFixture::Sdr10
            } else if vp9_alpha_mode {
                PixelFixture::VpxAlpha
            } else {
                PixelFixture::PackedAlpha
            },
        )
    } else if actual_cycles {
        cycles(
            input,
            Path::new(&output),
            count as usize,
            Duration::from_millis(millis),
            bytes as usize,
            proof.expect("actual cycle mode"),
        )
    } else {
        prefix(
            input,
            Path::new(&output),
            count as usize,
            Duration::from_millis(millis),
            bytes as usize,
            seek,
            require_eof,
        )
    };
    println!("{}", result);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn production_status_serialization_preserves_reason_and_absence() {
        assert_eq!(backend_status_fact(None), Value::Null);
        let status = wlr_video::VideoBackendStatus {
            backend: wlr_video::VideoBackend::Software,
            attempt: 2,
            first_frame_published: true,
            fallback_reason: Some(wlr_video::VideoFallbackReason::FirstFrameTimeout),
        };
        assert_eq!(
            backend_status_fact(Some(status)),
            json!({
                "backend":"Software", "attempt":2, "first_frame_published":true,
                "fallback_reason":"FirstFrameTimeout"
            })
        );
        assert_eq!(
            CycleProof::HardwarePreferredPolicy.policy(),
            Some(wlr_video::VideoDecodePolicy::HardwarePreferred)
        );
        assert_eq!(
            CycleProof::SoftwarePolicy.policy(),
            Some(wlr_video::VideoDecodePolicy::Software)
        );
        assert_eq!(CycleProof::Legacy.policy(), None);
    }

    #[test]
    fn sha256_known_vector() {
        assert_eq!(
            rgba_sha256(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
    #[test]
    fn sha256_covers_borrowed_buffer_tail() {
        let mut pixels = vec![0_u8; 4096];
        let before = rgba_sha256(&pixels);
        pixels[4095] = 1;
        assert_ne!(before, rgba_sha256(&pixels));
    }

    #[test]
    fn frame_contract_rejects_zero_oversize_stride_alpha_and_timing() {
        let mut frame = VideoFrame {
            alpha: wlr_video::VideoAlphaMode::Opaque,
            rgba: vec![0, 0, 0, 255].into(),
            width: 1,
            height: 1,
            stride: 4,
            pts: Duration::ZERO,
            source_pts: -300_000_000,
            duration: Duration::from_millis(50),
        };
        shape(&frame, None).unwrap();
        frame.alpha = wlr_video::VideoAlphaMode::Straight;
        assert!(
            shape(&frame, None).is_err(),
            "ordinary verifier never admits Straight"
        );
        frame.alpha = wlr_video::VideoAlphaMode::Opaque;
        frame.width = 0;
        assert!(shape(&frame, None).is_err());
        frame.width = u32::MAX;
        assert!(shape(&frame, None).is_err());
        frame.width = 1;
        frame.stride = 8;
        assert!(shape(&frame, None).is_err());
        frame.stride = 4;
        frame.rgba[3] = 0;
        assert!(shape(&frame, None).is_err());
        frame.rgba[3] = 255;
        frame.duration = Duration::ZERO;
        assert!(shape(&frame, None).is_err());
        frame.duration = Duration::from_millis(50);
        assert!(shape(&frame, Some(Duration::ZERO)).is_err());
    }
    #[test]
    fn actual_cancellable_prefix_stops_midstream_and_output_failure_still_joins() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "wlr-prefix-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let clip = root.join("clip.mkv");
        let status = std::process::Command::new("/usr/bin/ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=16x16:rate=10:duration=2",
                "-c:v",
                "ffv1",
                "-pix_fmt",
                "bgr0",
                "-threads",
                "1",
                "-y",
            ])
            .arg(&clip)
            .status()
            .unwrap();
        assert!(status.success());
        let report = prefix(
            File::open(&clip).unwrap(),
            &root,
            3,
            Duration::from_secs(5),
            MAX_CASE_BYTES,
            None,
            false,
        );
        assert_eq!(report["decode"], "ok");
        assert_eq!(report["frames"].as_array().unwrap().len(), 3);
        assert_eq!(report["frames"][0]["pts_ns"], 0);
        assert_eq!(report["eof_observed"], false);
        assert_eq!(report["stop"]["status"], "joined_child_empty");
        // Existing frame-00 is create_new: failure occurs mid-owner lifecycle, not before open.
        let failed = prefix(
            File::open(&clip).unwrap(),
            &root,
            3,
            Duration::from_secs(5),
            MAX_CASE_BYTES,
            None,
            false,
        );
        assert_eq!(failed["decode"], "failed");
        assert_eq!(failed["stop"]["status"], "joined_child_empty");
        let timeout = prefix(
            File::open(&clip).unwrap(),
            &root,
            3,
            Duration::from_nanos(1),
            MAX_CASE_BYTES,
            None,
            false,
        );
        assert_eq!(timeout["error"]["kind"], "timeout");
        assert_eq!(timeout["stop"]["status"], "joined_child_empty");
        let capped = prefix(
            File::open(&clip).unwrap(),
            &root,
            3,
            Duration::from_secs(5),
            1,
            None,
            false,
        );
        assert_eq!(capped["error"]["kind"], "limit");
        assert_eq!(capped["stop"]["status"], "joined_child_empty");
        let cycle_output = root.join("cycles");
        fs::create_dir(&cycle_output).unwrap();
        let full = cycles(
            File::open(&clip).unwrap(),
            &cycle_output,
            64,
            Duration::from_secs(10),
            1024 * 1024,
            CycleProof::Legacy,
        );
        assert_eq!(full["decode"], "ok");
        assert_eq!(full["loops"][0]["frame_count"], 20);
        assert_eq!(
            full["loops"][0]["cycle_duration_ns"],
            full["loops"][1]["cycle_duration_ns"]
        );
        assert_eq!(full["stop"]["status"], "joined_child_empty");
        fs::remove_dir_all(root).unwrap();
    }
}
