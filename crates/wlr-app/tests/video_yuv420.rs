//! 10-bit and wide-gamut SDR video reaches the GPU conversion as NV12/P010 and
//! matches the CPU RGBA path within the parity bound of the conversion.

use std::{
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

use wlr_video::{
    DecodePoll, ResolvedYuvColor, VideoDecodePolicy, VideoDecoder, VideoOutput, Yuv420Format,
    YuvMatrix, YuvPrimaries, YuvRange, YuvTransfer,
};

const EXTENT: (u32, u32) = (256, 144);
/// Capture times of the first three frames of a 30 fps clip.
const TIMES: [&str; 3] = ["0", "0.04", "0.07"];

struct Clip {
    file: &'static str,
    /// Graph and encoder arguments after the lavfi `testsrc2` input.
    encode: &'static [&'static str],
    format: Yuv420Format,
    color: ResolvedYuvColor,
}

fn clips() -> [Clip; 3] {
    [
        Clip {
            file: "hevc-main10-bt2020.mkv",
            encode: &[
                "-vf",
                "format=yuv420p10le,setparams=range=tv:color_primaries=bt2020:color_trc=bt2020-10:colorspace=bt2020nc",
                "-c:v",
                "libx265",
                "-x265-params",
                "log-level=error",
                "-pix_fmt",
                "yuv420p10le",
            ],
            format: Yuv420Format::P010,
            color: ResolvedYuvColor {
                matrix: YuvMatrix::Bt2020Ncl,
                transfer: YuvTransfer::Bt2020_10,
                primaries: YuvPrimaries::Bt2020,
                range: YuvRange::Limited,
            },
        },
        Clip {
            file: "vp9-profile2-bt709.webm",
            encode: &[
                "-vf",
                "format=yuv420p10le,setparams=range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
                "-c:v",
                "libvpx-vp9",
                "-profile:v",
                "2",
                "-pix_fmt",
                "yuv420p10le",
            ],
            format: Yuv420Format::P010,
            color: ResolvedYuvColor::BT709_LIMITED,
        },
        Clip {
            file: "h264-bt601-full.mp4",
            encode: &[
                "-vf",
                "setparams=range=pc:color_primaries=smpte170m:color_trc=smpte170m:colorspace=smpte170m",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ],
            format: Yuv420Format::Nv12,
            color: ResolvedYuvColor {
                matrix: YuvMatrix::Smpte170m,
                transfer: YuvTransfer::Smpte170m,
                primaries: YuvPrimaries::Smpte170m,
                range: YuvRange::Full,
            },
        },
    ]
}

fn encode(dir: &Path, clip: &Clip) {
    let result = Command::new(wlr_video::trusted_ffmpeg().expect("trusted ffmpeg"))
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
        ])
        .args(["-i", "testsrc2=size=256x144:rate=30", "-frames:v", "3"])
        .args(clip.encode)
        .args(["-chroma_sample_location", "left", "-threads", "1", "-y"])
        .arg(dir.join(clip.file))
        .output()
        .expect("ffmpeg");
    assert!(
        result.status.success(),
        "{}: {}",
        clip.file,
        String::from_utf8_lossy(&result.stderr)
    );
}

/// The first three publications of a software decoder opened with `output`.
fn first_frames(path: &Path, output: VideoOutput) -> Vec<DecodePoll> {
    let mut decoder = VideoDecoder::open_with_output(
        std::fs::File::open(path).expect("clip"),
        VideoDecodePolicy::Software,
        output,
    )
    .expect("open decoder");
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut frames = Vec::new();
    while frames.len() < 3 {
        match decoder.poll_frame().expect("decode") {
            DecodePoll::Pending => {
                assert!(Instant::now() < deadline, "decoder stalled");
                std::thread::sleep(Duration::from_millis(1));
            }
            DecodePoll::Eof => panic!("clip ended after {} frames", frames.len()),
            frame => frames.push(frame),
        }
    }
    decoder.stop().expect("stop decoder");
    frames
}

/// One production capture: the PNG pixels and the logged actual output.
fn capture(project: &Path, runtime: &Path, time: &str, color: &str) -> (Vec<u8>, String) {
    let png = project.join(format!("capture-{color}-{time}.png"));
    let result = Command::new(env!("CARGO_BIN_EXE_wallarium"))
        .env("XDG_RUNTIME_DIR", runtime)
        .env("XDG_STATE_HOME", runtime.join("state"))
        .arg("capture")
        .arg(project)
        .args(["--time", time, "--video-color", color, "--output"])
        .arg(&png)
        .output()
        .expect("wallarium capture");
    let stderr = String::from_utf8_lossy(&result.stderr).into_owned();
    assert!(result.status.success(), "{color} t={time}: {stderr}");
    let label = stderr
        .lines()
        .find_map(|line| line.split_once("actual_output=").map(|(_, rest)| rest))
        .unwrap_or_else(|| panic!("no actual_output line: {stderr}"))
        .trim()
        .to_owned();
    let image = image::open(&png).expect("capture PNG").into_rgba8();
    assert_eq!(image.dimensions(), EXTENT);
    (image.into_raw(), label)
}

#[test]
#[ignore = "requires Vulkan and FFmpeg with libx265, libvpx-vp9 and libx264"]
fn yuv420_gpu_matches_rgba_cpu_for_10bit_and_wide_sdr() {
    let gpu = wlr_render::Gpu::new(wlr_render::Gpu::instance(), None).expect("Vulkan adapter");
    let p010 = gpu.yuv420_p010();
    drop(gpu);
    let dir = tempfile::Builder::new()
        .prefix("wlr-video-yuv420-")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .expect("fixture directory");
    let runtime = dir.path().join("runtime");
    std::fs::create_dir_all(runtime.join("state")).expect("runtime directory");
    for clip in clips() {
        let project = dir.path().join(clip.file.replace('.', "-"));
        std::fs::create_dir(&project).expect("project directory");
        encode(&project, &clip);
        std::fs::write(
            project.join("project.json"),
            format!(r#"{{"type":"Video","file":"{}"}}"#, clip.file),
        )
        .expect("project.json");
        let path = project.join(clip.file);

        // The decoder emits the stream's planes and colour, or RGBA when asked.
        for frame in first_frames(&path, VideoOutput::Yuv420 { p010: true }) {
            let DecodePoll::Yuv420Frame(frame) = frame else {
                panic!("{}: expected 4:2:0 planes, got {frame:?}", clip.file);
            };
            frame.validate().expect("complete planes");
            assert_eq!((frame.format, frame.color), (clip.format, clip.color));
            assert_eq!((frame.width, frame.height), EXTENT);
        }
        for frame in first_frames(&path, VideoOutput::RgbaSrgb) {
            assert!(matches!(frame, DecodePoll::Frame(_)), "{}", clip.file);
        }
        if clip.format == Yuv420Format::P010 {
            for frame in first_frames(&path, VideoOutput::Yuv420 { p010: false }) {
                assert!(
                    matches!(frame, DecodePoll::Frame(_)),
                    "{}: 10-bit without P010 stays RGBA",
                    clip.file
                );
            }
        }

        let expected_label = match clip.format {
            Yuv420Format::Nv12 => "yuv420-8",
            Yuv420Format::P010 if p010 => "yuv420-10",
            Yuv420Format::P010 => "rgba",
        };
        for time in TIMES {
            let (gpu_pixels, gpu_label) = capture(&project, &runtime, time, "gpu");
            let (cpu_pixels, cpu_label) = capture(&project, &runtime, time, "cpu");
            assert_eq!(gpu_label, expected_label, "{} t={time}", clip.file);
            assert_eq!(cpu_label, "rgba", "{} t={time}", clip.file);
            let (max, differing) = gpu_pixels.iter().zip(&cpu_pixels).fold(
                (0, 0_usize),
                |(max, differing), (a, b)| {
                    let delta = a.abs_diff(*b);
                    (max.max(delta), differing + usize::from(delta != 0))
                },
            );
            println!(
                "{} t={time} {gpu_label}: max {max}, differing channels {differing}/{}",
                clip.file,
                gpu_pixels.len()
            );
            assert!(max <= 2, "{} t={time}: max channel delta {max}", clip.file);
        }
    }
}
