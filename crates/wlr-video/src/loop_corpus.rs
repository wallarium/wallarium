//! Offline check of decision `video/stream-loop-with-spare-pass` on real media: does FFmpeg's `-stream_loop`
//! shift equal the period a clean pass measures? It runs the product's own
//! `Decoder` (period from `measured_period`, mapping and guard in `unwrap_loop`)
//! with a 16x16 output, so only decoding and timing cost anything.
//!
//! ```sh
//! WLR_LOOP_CORPUS=list.tsv WLR_LOOP_CORPUS_OUT=corpus.txt \
//!   cargo nextest run -p wlr-video --run-ignored only -E 'test(corpus_loop_shift)'
//! ```
//! `list.tsv`: one `id<TAB>path` per line.

use std::{
    collections::BTreeSet,
    fmt::Write as _,
    fs::File,
    io::Read as _,
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use crate::{DecodeOutput, DecodePoll, Decoder, LoopPeriod, VideoError, buffer::FramePool, probe};

/// Repeats after the first loop that the looping pass must map back.
const REPEATS: usize = 3;
const WORKERS: usize = 6;

fn open(
    path: &str,
    info: &crate::VideoInfo,
    hardware: bool,
    looping: Option<LoopPeriod>,
) -> Result<Decoder, VideoError> {
    Decoder::with_output(
        File::open(path)?,
        info.clone(),
        None,
        hardware,
        false,
        DecodeOutput::Rgba,
        Arc::new(FramePool::default()),
        looping,
    )
}

/// Next published frame's PTS, or None at EOF.
fn next(decoder: &mut Decoder) -> Result<Option<Duration>, VideoError> {
    loop {
        match decoder.poll_frame()? {
            DecodePoll::Pending => decoder.wait_readiness(None)?,
            DecodePoll::Eof => return Ok(None),
            DecodePoll::Frame(frame) => return Ok(Some(frame.pts)),
            DecodePoll::Yuv420Frame(frame) => return Ok(Some(frame.pts)),
            DecodePoll::DmabufFrame(frame) => return Ok(Some(frame.pts)),
        }
    }
}

struct First {
    pts: Vec<Duration>,
    deltas: BTreeSet<i64>,
    period: Option<LoopPeriod>,
}

fn first_pass(path: &str, info: &crate::VideoInfo, hardware: bool) -> Result<First, VideoError> {
    let mut decoder = open(path, info, hardware, None)?;
    let mut pts = Vec::new();
    let mut deltas = BTreeSet::new();
    let mut previous = None;
    while let Some(frame) = next(&mut decoder)? {
        pts.push(frame);
        if let Some(previous) = previous {
            deltas.insert(decoder.raw_ticks - previous);
        }
        previous = Some(decoder.raw_ticks);
    }
    Ok(First {
        pts,
        deltas,
        period: decoder.measured_period(),
    })
}

struct Looped {
    /// Raw shift of repeat k: ticks of frame k*N relative to frame 0.
    shifts: Vec<i64>,
    wraps: usize,
    /// Frames whose mapped PTS differs from the first pass at the same index.
    mismatched: usize,
    /// The guard ended the pass at this frame index.
    guard_at: Option<usize>,
}

fn looping_pass(
    path: &str,
    info: &crate::VideoInfo,
    hardware: bool,
    period: LoopPeriod,
    first: &[Duration],
) -> Result<Looped, VideoError> {
    let mut decoder = open(path, info, hardware, Some(period))?;
    let n = first.len();
    let mut result = Looped {
        shifts: Vec::new(),
        wraps: 0,
        mismatched: 0,
        guard_at: None,
    };
    let mut index = 0;
    while index < (REPEATS + 1) * n {
        let Some(pts) = next(&mut decoder)? else {
            result.guard_at = decoder.loop_broken.then_some(index);
            break;
        };
        if decoder.take_wrap() {
            result.wraps += 1;
        }
        if index % n == 0 && index > 0 {
            result.shifts.push(decoder.raw_ticks);
        }
        if first[index % n] != pts {
            result.mismatched += 1;
        }
        index += 1;
    }
    decoder.stop()?;
    Ok(result)
}

/// `elst` of an MP4/MOV: entry count and the first entry's media time, from the
/// first and last 16 MiB (moov sits at either end).
fn edit_list(path: &str) -> String {
    let Ok(mut file) = File::open(path) else {
        return "?".into();
    };
    let len = file.metadata().map_or(0, |m| m.len());
    let mut bytes = Vec::new();
    let _ = (&mut file).take(16 << 20).read_to_end(&mut bytes);
    if len > 32 << 20 {
        use std::io::{Seek, SeekFrom};
        let _ = file.seek(SeekFrom::End(-(16 << 20)));
        let _ = file.take(16 << 20).read_to_end(&mut bytes);
    }
    let Some(at) = bytes.windows(4).position(|w| w == b"elst") else {
        return "none".into();
    };
    let body = &bytes[at + 4..];
    if body.len() < 8 {
        return "?".into();
    }
    let version = body[0];
    let count = u32::from_be_bytes(body[4..8].try_into().expect("4 bytes"));
    let entry = &body[8..];
    let media_time = if version == 1 && entry.len() >= 16 {
        i64::from_be_bytes(entry[8..16].try_into().expect("8 bytes"))
    } else if entry.len() >= 8 {
        i64::from(i32::from_be_bytes(entry[4..8].try_into().expect("4 bytes")))
    } else {
        return "?".into();
    };
    format!("n={count},mt={media_time}")
}

fn ffprobe(path: &str) -> (String, String) {
    let output = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries"])
        .args([
            "stream=has_b_frames:format=format_name",
            "-of",
            "csv=p=0:nk=1",
        ])
        .arg(path)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let mut lines = output.lines();
    let b_frames = lines.next().unwrap_or("?").trim().to_owned();
    let container = lines.next().unwrap_or("?").trim().to_owned();
    (container, b_frames)
}

fn row(id: &str, path: &str) -> String {
    let started = Instant::now();
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) => return format!("{id}\terror open: {error}"),
    };
    let (mut info, candidate) =
        match probe::probe_hardware_candidate(&file, &crate::PrepareCancel::new()) {
            Ok(probed) => probed,
            Err(error) => return format!("{id}\terror probe: {error}"),
        };
    let (container, b_frames) = ffprobe(path);
    let codec = info.codec.clone();
    let size = format!("{}x{}", info.width, info.height);
    let start = info.source_start_ns;
    let interlaced = info.deinterlace != probe::Deinterlace::Progressive;
    info.width = 16;
    info.height = 16;
    info.conversion = crate::probe::Conversion::Rgb {
        filter: "scale=16:16:flags=neighbor,setsar=1,format=rgba".into(),
    };
    let (mut hardware, mut decode) = (candidate, if candidate { "vaapi" } else { "cpu" });
    let first = match first_pass(path, &info, hardware) {
        Ok(first) => first,
        Err(_) if hardware => {
            hardware = false;
            decode = "cpu(vaapi failed)";
            match first_pass(path, &info, false) {
                Ok(first) => first,
                Err(error) => return format!("{id}\terror first pass: {error}"),
            }
        }
        Err(error) => return format!("{id}\terror first pass: {error}"),
    };
    let Some(period) = first.period else {
        // The product's classification: a header packet count the pass did not
        // decode means no loop in process, a standby pass at every boundary.
        return format!(
            "{id}\t{codec}\t{container}\t{size}\tNO-LOOP: header packets {:?}, decoded frames {}; standby each boundary",
            info.packets,
            first.pts.len()
        );
    };
    let (num, den) = period.timebase;
    let ms = |ticks: i64| ticks as f64 * num as f64 * 1000.0 / den as f64;
    let looped = match looping_pass(path, &info, hardware, period, &first.pts) {
        Ok(looped) => looped,
        Err(error) => return format!("{id}\terror looping pass: {error}"),
    };
    let diffs: Vec<i64> = looped
        .shifts
        .iter()
        .enumerate()
        .map(|(k, shift)| shift - (k as i64 + 1) * period.ticks)
        .collect();
    let ok = looped.guard_at.is_none()
        && looped.wraps == REPEATS
        && looped.mismatched == 0
        && diffs.iter().all(|d| *d == 0)
        && diffs.len() == REPEATS;
    let mut line = String::new();
    let _ = write!(
        line,
        "{id}\t{codec}\t{container}\t{size}\t{}\t{}\t{b_frames}\t{}\t{}\t{decode}\t{}\t{num}/{den}\t{:.3}\t{:?}\t{:?}\t{}\t{}\t{}\t{}\t{:.0}s",
        if interlaced {
            "interlaced"
        } else {
            "progressive"
        },
        start.map_or("-".into(), |s| format!("{:.3}", s as f64 / 1e6)),
        edit_list(path),
        if first.deltas.len() > 1 {
            format!("VFR({} deltas)", first.deltas.len())
        } else {
            "CFR".into()
        },
        first.pts.len(),
        ms(period.ticks),
        looped.shifts,
        diffs,
        looped.wraps,
        looped.mismatched,
        looped.guard_at.map_or("-".into(), |at| at.to_string()),
        if ok { "OK" } else { "MISMATCH" },
        started.elapsed().as_secs_f64(),
    );
    line
}

#[test]
#[ignore = "offline corpus check of decision `video/stream-loop-with-spare-pass`; needs WLR_LOOP_CORPUS"]
fn corpus_loop_shift_equals_measured_period() {
    let list = std::env::var("WLR_LOOP_CORPUS").expect("WLR_LOOP_CORPUS list");
    let out = std::env::var("WLR_LOOP_CORPUS_OUT").expect("WLR_LOOP_CORPUS_OUT path");
    let items: Vec<(String, String)> = std::fs::read_to_string(list)
        .unwrap()
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(id, path)| (id.to_owned(), path.to_owned()))
        .collect();
    let next = AtomicUsize::new(0);
    let rows = Mutex::new(Vec::new());
    thread::scope(|scope| {
        for _ in 0..WORKERS {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some((id, path)) = items.get(index) else {
                        return;
                    };
                    let line = row(id, path);
                    eprintln!("{line}");
                    rows.lock().unwrap().push((index, line));
                }
            });
        }
    });
    let mut rows = rows.into_inner().unwrap();
    rows.sort();
    let mut text = String::from(
        "id\tcodec\tcontainer\tsize\tscan\tstart_ms\tb_frames\telst\tcadence\tdecode\tframes\ttimebase\tperiod_ms\tshift_ticks(k=1..3)\tshift-k*period_ticks\twraps\tmismatched_pts\tguard_at\tverdict\twall\n",
    );
    for (_, line) in &rows {
        text.push_str(line);
        text.push('\n');
    }
    std::fs::write(out, text).unwrap();
    let bad = rows
        .iter()
        .filter(|(_, line)| !line.contains("\tOK\t"))
        .count();
    eprintln!("{} videos, {bad} not OK", rows.len());
}
