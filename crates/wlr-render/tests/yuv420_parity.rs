//! GPU 4:2:0 conversion against the CPU colour graph of the video decoder.
//!
//! FFmpeg writes the same raw frames that the GPU converts, then converts them on
//! the CPU through the filter string that the decoder's CPU path builds
//! (`ResolvedYuvColor::cpu_filter` in `wlr-video`, prefixed with
//! `format=yuv420p10le` for 10-bit semiplanar input as the probe does). It is
//! repeated here as a literal so that the oracle never shares code with the
//! conversion under test.
use std::{path::Path, process::Command, time::Duration};

use wlr_content::{
    CpuYuv420FrameView, Yuv420Color, Yuv420Format, YuvMatrix, YuvPrimaries, YuvRange, YuvTransfer,
};
use wlr_render::{FrameRenderer, Gpu};

const FFMPEG: &str = "/usr/bin/ffmpeg";
const EXTENT: [u32; 2] = [320, 180];
const FRAMES: usize = 3;
const TOLERANCE: u8 = 2;

/// One table row: FFmpeg tokens and the matching closed colour.
struct Row {
    format: Yuv420Format,
    space: &'static str,
    trc: &'static str,
    primaries: &'static str,
    range: &'static str,
    color: Yuv420Color,
}

impl Row {
    fn name(&self) -> String {
        format!(
            "{:?} space={} trc={} primaries={} range={}",
            self.format, self.space, self.trc, self.primaries, self.range
        )
    }

    fn raw_format(&self) -> &'static str {
        match self.format {
            Yuv420Format::Nv12 => "nv12",
            Yuv420Format::P010 => "p010le",
        }
    }

    /// `setparams` tags for the generated source.
    fn tags(&self) -> String {
        // `setparams` names BT.2020 NCL `bt2020nc`.
        let space = if self.space == "bt2020ncl" {
            "bt2020nc"
        } else {
            self.space
        };
        format!(
            "setparams=range={}:color_primaries={}:color_trc={}:colorspace={space}",
            self.range, self.primaries, self.trc
        )
    }

    /// The decoder's CPU graph for this source.
    fn cpu_filter(&self) -> String {
        let prefix = match self.format {
            Yuv420Format::Nv12 => "",
            Yuv420Format::P010 => "format=yuv420p10le,",
        };
        format!(
            "{prefix}colorspace=ispace={}:itrc={}:iprimaries={}:irange={}:all=bt709:trc={}:range=pc:format=yuv444p,scale=in_color_matrix=bt709:in_range=full:out_range=full,format=rgba",
            self.space, self.trc, self.primaries, self.range, self.trc
        )
    }
}

fn rows() -> Vec<Row> {
    use Yuv420Format::{Nv12, P010};
    let row = |format, space, trc, primaries, range, color: (_, _, _, _)| Row {
        format,
        space,
        trc,
        primaries,
        range,
        color: Yuv420Color::Sdr {
            matrix: color.0,
            range: color.1,
            transfer: color.2,
            primaries: color.3,
        },
    };
    let (limited, full) = (YuvRange::Limited, YuvRange::Full);
    vec![
        row(
            Nv12,
            "smpte170m",
            "smpte170m",
            "smpte170m",
            "tv",
            (
                YuvMatrix::Bt601,
                limited,
                YuvTransfer::Smpte170m,
                YuvPrimaries::Smpte170m,
            ),
        ),
        row(
            Nv12,
            "bt470bg",
            "bt470bg",
            "bt470bg",
            "tv",
            (
                YuvMatrix::Bt601,
                limited,
                YuvTransfer::Gamma28,
                YuvPrimaries::Bt470bg,
            ),
        ),
        row(
            Nv12,
            "bt709",
            "bt709",
            "bt709",
            "tv",
            (
                YuvMatrix::Bt709,
                limited,
                YuvTransfer::Bt709,
                YuvPrimaries::Bt709,
            ),
        ),
        row(
            Nv12,
            "bt709",
            "bt709",
            "bt709",
            "pc",
            (
                YuvMatrix::Bt709,
                full,
                YuvTransfer::Bt709,
                YuvPrimaries::Bt709,
            ),
        ),
        row(
            Nv12,
            "bt709",
            "iec61966-2-1",
            "bt709",
            "tv",
            (
                YuvMatrix::Bt709,
                limited,
                YuvTransfer::Srgb,
                YuvPrimaries::Bt709,
            ),
        ),
        row(
            P010,
            "bt709",
            "bt709",
            "bt709",
            "tv",
            (
                YuvMatrix::Bt709,
                limited,
                YuvTransfer::Bt709,
                YuvPrimaries::Bt709,
            ),
        ),
        row(
            P010,
            "smpte170m",
            "smpte170m",
            "smpte170m",
            "tv",
            (
                YuvMatrix::Bt601,
                limited,
                YuvTransfer::Smpte170m,
                YuvPrimaries::Smpte170m,
            ),
        ),
        row(
            P010,
            "bt2020ncl",
            "bt2020-10",
            "bt2020",
            "tv",
            (
                YuvMatrix::Bt2020Ncl,
                limited,
                YuvTransfer::Bt2020_10,
                YuvPrimaries::Bt2020,
            ),
        ),
        row(
            P010,
            "bt2020ncl",
            "bt709",
            "bt2020",
            "pc",
            (
                YuvMatrix::Bt2020Ncl,
                full,
                YuvTransfer::Bt709,
                YuvPrimaries::Bt2020,
            ),
        ),
    ]
}

fn ffmpeg(args: &[&str]) {
    let output = Command::new(FFMPEG)
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-threads",
            "1",
        ])
        .args(args)
        .output()
        .expect("run FFmpeg");
    assert!(
        output.status.success(),
        "FFmpeg {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Raw frames of `row`'s layout from `testsrc2`, tagged with its colour.
///
/// The pattern is converted from RGB so that 10-bit frames carry every code,
/// not 8-bit codes shifted left (which `testsrc2` emits when it negotiates YUV).
fn source(row: &Row, path: &Path) -> Vec<u8> {
    let size = format!("testsrc2=size={}x{}:rate=5", EXTENT[0], EXTENT[1]);
    let filter = format!("format=rgb24,{},format={}", row.tags(), row.raw_format());
    let frames = FRAMES.to_string();
    let path_text = path.to_str().expect("UTF-8 temporary path");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        &size,
        "-vf",
        &filter,
        "-frames:v",
        &frames,
        "-f",
        "rawvideo",
        path_text,
    ]);
    std::fs::read(path).expect("read raw source")
}

/// RGBA frames of the CPU graph applied to the raw `source` file.
fn reference(row: &Row, source: &Path, path: &Path) -> Vec<u8> {
    let size = format!("{}x{}", EXTENT[0], EXTENT[1]);
    let filter = row.cpu_filter();
    let source_text = source.to_str().expect("UTF-8 temporary path");
    let path_text = path.to_str().expect("UTF-8 temporary path");
    ffmpeg(&[
        "-filter_threads",
        "1",
        "-f",
        "rawvideo",
        "-pix_fmt",
        row.raw_format(),
        "-s",
        &size,
        "-i",
        source_text,
        "-vf",
        &filter,
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgba",
        path_text,
    ]);
    std::fs::read(path).expect("read CPU reference")
}

#[derive(Default)]
struct Summary {
    max: u8,
    channels: u64,
    nonzero: u64,
    two: u64,
}

#[test]
#[ignore = "requires Vulkan with 16-bit normalized textures and /usr/bin/ffmpeg"]
fn yuv420_matches_cpu_colorspace_graph() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
    assert!(
        gpu.yuv420_p010(),
        "the GPU lacks 16-bit normalized textures"
    );
    let dir = tempfile::Builder::new()
        .prefix(&format!("wlr-yuv420-parity-{}-", std::process::id()))
        .tempdir()
        .expect("temporary directory");
    let [width, height] = EXTENT;
    let pixels = width as usize * height as usize;
    let mut failures = Vec::new();
    println!("row | max | share != 0 | share == 2");
    for (index, row) in rows().iter().enumerate() {
        let sample = row.format.sample_bytes();
        let y_bytes = pixels * sample;
        let frame_bytes = y_bytes * 3 / 2;
        let raw_path = dir.path().join(format!("{index}.yuv"));
        let raw = source(row, &raw_path);
        assert_eq!(raw.len(), frame_bytes * FRAMES, "{}", row.name());
        if row.format == Yuv420Format::P010 {
            // P010 stores the 10-bit code in bits 6..16; bits 6 and 7 are the
            // two that an 8-bit source would leave clear.
            assert!(
                raw.as_chunks::<2>()
                    .0
                    .iter()
                    .any(|word| u16::from_le_bytes(*word) & 0xc0 != 0),
                "{}: the source uses only 8-bit codes",
                row.name()
            );
        }
        let expected = reference(row, &raw_path, &dir.path().join(format!("{index}.rgba")));
        assert_eq!(expected.len(), pixels * 4 * FRAMES, "{}", row.name());

        let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
        let mut summary = Summary::default();
        for (frame, (planes, expected)) in raw
            .chunks_exact(frame_bytes)
            .zip(expected.chunks_exact(pixels * 4))
            .enumerate()
        {
            let (y, uv) = planes.split_at(y_bytes);
            renderer
                .upload_yuv420(
                    &gpu,
                    CpuYuv420FrameView {
                        y,
                        uv,
                        width,
                        height,
                        y_stride: width as usize * sample,
                        uv_stride: width as usize * sample,
                        timestamp: Duration::from_millis(200 * frame as u64),
                        format: row.format,
                        color: row.color,
                    },
                )
                .unwrap();
            let actual = renderer.capture(&gpu, EXTENT).unwrap();
            for (at, (gpu_pixel, cpu_pixel)) in actual
                .as_chunks::<4>()
                .0
                .iter()
                .zip(expected.as_chunks::<4>().0)
                .enumerate()
            {
                assert_eq!(gpu_pixel[3], 255, "{} frame {frame}: opaque", row.name());
                for channel in 0..3 {
                    let difference = gpu_pixel[channel].abs_diff(cpu_pixel[channel]);
                    summary.max = summary.max.max(difference);
                    summary.channels += 1;
                    summary.nonzero += u64::from(difference != 0);
                    summary.two += u64::from(difference == 2);
                    if difference > TOLERANCE && failures.len() < 16 {
                        failures.push(format!(
                            "{} frame {frame} pixel ({}, {}) channel {channel}: GPU {gpu_pixel:?}, CPU {cpu_pixel:?}",
                            row.name(),
                            at % width as usize,
                            at / width as usize
                        ));
                    }
                }
            }
        }
        println!(
            "{} | {} | {:.4} % | {:.4} %",
            row.name(),
            summary.max,
            100. * summary.nonzero as f64 / summary.channels as f64,
            100. * summary.two as f64 / summary.channels as f64
        );
    }
    assert!(
        failures.is_empty(),
        "differences above {TOLERANCE}:\n{}",
        failures.join("\n")
    );
}
