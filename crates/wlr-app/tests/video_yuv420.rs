//! 10-bit and wide-gamut SDR video reaches the GPU conversion as NV12/P010 and
//! matches the CPU RGBA path within the parity bound of the conversion; HDR
//! video reaches it as P010 with its PQ peak or HLG, and nothing else takes it.

use std::{
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

use wlr_video::{
    DecodePoll, HdrYuvColor, ResolvedYuvColor, SdrYuvColor, VideoDecodePolicy, VideoDecoder,
    VideoError, VideoOutput, Yuv420Format, YuvMatrix, YuvPrimaries, YuvRange, YuvTransfer,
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
            color: ResolvedYuvColor::Sdr(SdrYuvColor {
                matrix: YuvMatrix::Bt2020Ncl,
                transfer: YuvTransfer::Bt2020_10,
                primaries: YuvPrimaries::Bt2020,
                range: YuvRange::Limited,
            }),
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
            color: ResolvedYuvColor::Sdr(SdrYuvColor {
                matrix: YuvMatrix::Smpte170m,
                transfer: YuvTransfer::Smpte170m,
                primaries: YuvPrimaries::Smpte170m,
                range: YuvRange::Full,
            }),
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

/// Runs the trusted FFmpeg with `args` after the common quiet options.
fn ffmpeg(args: &[&std::ffi::OsStr]) {
    let result = Command::new(wlr_video::trusted_ffmpeg().expect("trusted ffmpeg"))
        .args(["-nostdin", "-hide_banner", "-loglevel", "error"])
        .args(args)
        .output()
        .expect("ffmpeg");
    assert!(
        result.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
}

/// A `testsrc2` HEVC Main 10 clip with `transfer`, BT.2020 and `hdr` x265
/// parameters. libx265 writes the static metadata as SEI only, so a second
/// encode of the decoded SEI frames carries it into the container as stream
/// side data, where the probe reads it.
fn encode_hdr(path: &Path, transfer: &str, hdr: &str) {
    let sei = path.with_extension("hevc");
    let params = format!(
        "colorprim=bt2020:transfer={transfer}:colormatrix=bt2020nc:range=limited:chromaloc=0{hdr}:log-level=error"
    );
    let tags = format!(
        "format=rgb24,lutrgb=r=val*0.7:g=val*0.7:b=val*0.7,setparams=range=tv:color_primaries=bt2020:color_trc={transfer}:colorspace=bt2020nc,format=yuv420p10le"
    );
    let os = |text: &str| std::ffi::OsString::from(text);
    ffmpeg(&[
        &os("-f"),
        &os("lavfi"),
        &os("-i"),
        &os("testsrc2=size=256x144:rate=30"),
        &os("-frames:v"),
        &os("3"),
        &os("-vf"),
        &os(&tags),
        &os("-c:v"),
        &os("libx265"),
        &os("-x265-params"),
        &os(&params),
        &os("-y"),
        sei.as_os_str(),
    ]);
    ffmpeg(&[
        &os("-i"),
        sei.as_os_str(),
        &os("-c:v"),
        &os("libx265"),
        &os("-x265-params"),
        &os(&params),
        &os("-chroma_sample_location"),
        &os("left"),
        &os("-threads"),
        &os("1"),
        &os("-y"),
        path.as_os_str(),
    ]);
}

#[test]
#[ignore = "requires Vulkan with 16-bit normalized textures and FFmpeg with libx265"]
fn hdr_video_takes_only_the_gpu_conversion() {
    let gpu = wlr_render::Gpu::new(wlr_render::Gpu::instance(), None).expect("Vulkan adapter");
    assert!(
        gpu.yuv420_p010(),
        "the GPU lacks 16-bit normalized textures"
    );
    drop(gpu);
    let dir = tempfile::Builder::new()
        .prefix("wlr-video-hdr-")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .expect("fixture directory");
    let runtime = dir.path().join("runtime");
    std::fs::create_dir_all(runtime.join("state")).expect("runtime directory");
    for (file, transfer, hdr, color) in [
        (
            "hevc-pq-4000.mkv",
            "smpte2084",
            ":hdr10=1:max-cll=4000,400:master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L(10000000,50)",
            ResolvedYuvColor::Hdr(HdrYuvColor::Pq {
                range: YuvRange::Limited,
                source_peak: 4000,
            }),
        ),
        (
            "hevc-hlg.mkv",
            "arib-std-b67",
            "",
            ResolvedYuvColor::Hdr(HdrYuvColor::Hlg {
                range: YuvRange::Limited,
            }),
        ),
    ] {
        let project = dir.path().join(file.replace('.', "-"));
        std::fs::create_dir(&project).expect("project directory");
        let path = project.join(file);
        encode_hdr(&path, transfer, hdr);
        std::fs::write(
            project.join("project.json"),
            format!(r#"{{"type":"Video","file":"{file}"}}"#),
        )
        .expect("project.json");

        for frame in first_frames(&path, VideoOutput::Yuv420 { p010: true }) {
            let DecodePoll::Yuv420Frame(frame) = frame else {
                panic!("{file}: expected P010 planes, got {frame:?}");
            };
            frame.validate().expect("complete planes");
            assert_eq!((frame.format, frame.color), (Yuv420Format::P010, color));
        }
        // No silent SDR picture: the RGBA output and a consumer without P010 refuse.
        for output in [VideoOutput::RgbaSrgb, VideoOutput::Yuv420 { p010: false }] {
            let refusal = VideoDecoder::open_with_output(
                std::fs::File::open(&path).expect("clip"),
                VideoDecodePolicy::Software,
                output,
            )
            .map(|_| ())
            .expect_err("HDR without the GPU conversion");
            assert!(
                matches!(
                    refusal,
                    VideoError::Unsupported("HDR video needs the GPU colour conversion")
                ),
                "{file} {output:?}: {refusal}"
            );
        }

        let (pixels, label) = capture(&project, &runtime, "0", "gpu");
        assert_eq!(label, "yuv420-10", "{file}");
        assert!(
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[..3] != [0; 3]),
            "{file}: a picture, not black"
        );
        let refused = Command::new(env!("CARGO_BIN_EXE_wallarium"))
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("XDG_STATE_HOME", runtime.join("state"))
            .arg("capture")
            .arg(&project)
            .args(["--time", "0", "--video-color", "cpu", "--output"])
            .arg(project.join("cpu.png"))
            .output()
            .expect("wallarium capture");
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(!refused.status.success(), "{file}: CPU capture of HDR");
        assert!(
            stderr.contains("HDR video needs the GPU colour conversion"),
            "{file}: {stderr}"
        );
    }
}
