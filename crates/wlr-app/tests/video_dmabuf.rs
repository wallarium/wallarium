//! VA-API frames imported as DMA-BUFs convert to the same pixels as the CPU
//! decoder's planes uploaded to the GPU: H.264 NV12, HEVC Main 10 (BT.2020 SDR
//! and PQ, tone mapped) and AV1 Main 10-bit P010. The chroma byte order of every driver label the helper
//! accepts (`RG88`/`RG1616` of nvidia-vaapi-driver, `GR88`/`GR1616` of iHD) is
//! pinned here: a swapped Cb/Cr would miss the bound by far.
#![cfg(target_os = "linux")]
#![allow(
    unsafe_code,
    reason = "imports completed VA-API surfaces in the offscreen parity test"
)]

use std::{
    fs::File,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use wlr_content::{
    CpuYuv420FrameView, Yuv420Color, YuvMatrix, YuvPrimaries, YuvRange, YuvTransfer,
};
use wlr_render::{DmabufPlane, DmabufYuv420, FrameRenderer, Gpu};
use wlr_video::{
    DecodePath, DecodePoll, HdrYuvColor, HwdecSetting, ResolvedYuvColor, SdrYuvColor,
    VideoDecodePolicy, VideoDecoder, VideoDmabufFrame, VideoOutput, Yuv420Format,
};

/// Full frames and heights that no codec block (16, 64) or tiling divides.
const EXTENTS: [[u32; 2]; 6] = [
    [640, 360],
    [1000, 562],
    [1280, 692],
    [1366, 768],
    [1920, 1080],
    [3840, 2160],
];

struct Clip {
    file: &'static str,
    /// Graph and encoder arguments after the lavfi `testsrc2` input.
    encode: &'static [&'static str],
    format: Yuv420Format,
    /// The stream's resolved colour and the renderer's view of it.
    color: (ResolvedYuvColor, Yuv420Color),
}

const BT709_LIMITED: (ResolvedYuvColor, Yuv420Color) =
    (ResolvedYuvColor::BT709_LIMITED, Yuv420Color::BT709_LIMITED);

fn clips() -> [Clip; 4] {
    [
        Clip {
            file: "h264-bt709.mp4",
            encode: &[
                "-vf",
                "setparams=range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ],
            format: Yuv420Format::Nv12,
            color: BT709_LIMITED,
        },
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
            color: (
                ResolvedYuvColor::Sdr(SdrYuvColor {
                    matrix: wlr_video::YuvMatrix::Bt2020Ncl,
                    transfer: wlr_video::YuvTransfer::Bt2020_10,
                    primaries: wlr_video::YuvPrimaries::Bt2020,
                    range: wlr_video::YuvRange::Limited,
                }),
                Yuv420Color::Sdr {
                    matrix: YuvMatrix::Bt2020Ncl,
                    transfer: YuvTransfer::Bt2020_10,
                    primaries: YuvPrimaries::Bt2020,
                    range: YuvRange::Limited,
                },
            ),
        },
        Clip {
            file: "hevc-main10-pq.mkv",
            encode: &[
                "-vf",
                "format=yuv420p10le,setparams=range=tv:color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc",
                "-c:v",
                "libx265",
                "-x265-params",
                "log-level=error",
                "-pix_fmt",
                "yuv420p10le",
            ],
            format: Yuv420Format::P010,
            // No static metadata: the default 1000 cd/m² peak.
            color: (
                ResolvedYuvColor::Hdr(HdrYuvColor::Pq {
                    range: wlr_video::YuvRange::Limited,
                    source_peak: 1000,
                }),
                Yuv420Color::Pq {
                    range: YuvRange::Limited,
                    source_peak: 1000,
                },
            ),
        },
        Clip {
            file: "av1-main10-bt709.mkv",
            encode: &[
                "-vf",
                "format=yuv420p10le,setparams=range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
                "-c:v",
                "libsvtav1",
                "-pix_fmt",
                "yuv420p10le",
            ],
            format: Yuv420Format::P010,
            color: BT709_LIMITED,
        },
    ]
}

/// The renderer's sample layout for a decoded format.
fn content_format(format: Yuv420Format) -> wlr_content::Yuv420Format {
    match format {
        Yuv420Format::Nv12 => wlr_content::Yuv420Format::Nv12,
        Yuv420Format::P010 => wlr_content::Yuv420Format::P010,
    }
}

#[test]
#[ignore = "requires FFmpeg with libx264, libx265 and libsvtav1, VA-API H.264 decode, WLR_VIDEO_HWDEC_BIN and Vulkan DMA-BUF import"]
fn vaapi_dmabuf_matches_cpu_yuv420() -> Result<()> {
    let Some(gpu) = gpu_of_the_helper()? else {
        return Ok(());
    };
    let p010 = gpu.yuv420_p010();
    let dir = clip_dir()?;
    for clip in clips() {
        if clip.format == Yuv420Format::P010 && !p010 {
            eprintln!(
                "skip: {}: the GPU lacks 16-bit normalized textures",
                clip.file
            );
            continue;
        }
        let path = dir.path().join(clip.file);
        for extent in EXTENTS {
            encode(&path, &clip, extent)?;
            compare(&gpu, &path, &clip, extent, p010, 3)
                .with_context(|| format!("{} at {extent:?}", clip.file))?;
        }
    }
    Ok(())
}

/// An sRGB colour encoded as BT.709 limited video comes back as itself, dark
/// ones included, through the hardware decoder with the renderer's conversion
/// and through the CPU decoder's own RGBA graph (decision `video/sdr-transfer-kept`).
#[test]
#[ignore = "requires FFmpeg with libx264, VA-API H.264 decode, WLR_VIDEO_HWDEC_BIN and Vulkan DMA-BUF import"]
fn known_colours_survive_both_decoders() -> Result<()> {
    let Some(gpu) = gpu_of_the_helper()? else {
        return Ok(());
    };
    let dir = clip_dir()?;
    for color in [
        [29_u8, 43, 48],
        [128, 128, 128],
        [200, 60, 30],
        [20, 90, 220],
    ] {
        let [red, green, blue] = color;
        let source = format!("color=0x{red:02x}{green:02x}{blue:02x}:s=640x360:r=30:d=0.2");
        let path = dir.path().join(format!("{red}-{green}-{blue}.mp4"));
        ffmpeg(
            &source,
            &[
                "-vf",
                "scale=out_color_matrix=bt709:out_range=tv,format=yuv420p,setparams=range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
                "-c:v",
                "libx264",
                "-crf",
                "1",
            ],
            &path,
        )?;
        let output = VideoOutput::Yuv420 { p010: false };
        let policy = VideoDecodePolicy::ZeroCopy {
            setting: HwdecSetting::Auto,
            dmabuf_import: gpu.dmabuf_import(),
        };
        let mut hw = VideoDecoder::open_with_output(File::open(&path)?, policy, output)?;
        let DecodePoll::DmabufFrame(frame) = next_frame(&mut hw)? else {
            bail!("{color:?}: decoder used {:?}", hw.backend_status());
        };
        let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm)?;
        import(
            &mut renderer,
            &gpu,
            Arc::new(frame),
            Yuv420Color::BT709_LIMITED,
        )?;
        let shown = renderer.capture(&gpu, [320, 180])?;
        hw.stop()?;
        let mut cpu = VideoDecoder::open_with_output(
            File::open(&path)?,
            VideoDecodePolicy::Software,
            VideoOutput::RgbaSrgb,
        )?;
        let DecodePoll::Frame(frame) = next_frame(&mut cpu)? else {
            bail!("{color:?}: the CPU decoder gave no RGBA frame");
        };
        for (path, pixels) in [("hardware", &shown[..]), ("CPU", &frame.rgba[..])] {
            let middle = &pixels[pixels.len() / 8 * 4..][..3];
            assert!(
                middle.iter().zip(color).all(|(a, b)| a.abs_diff(b) <= 3),
                "{path}: {middle:?}, encoded {color:?}"
            );
        }
        cpu.stop()?;
    }
    Ok(())
}

/// A new sequence header in the stream makes the decoder replace its surface
/// pool: frames of both pools must reach the owner as themselves.
#[test]
#[ignore = "requires FFmpeg with libx264, VA-API H.264 decode, WLR_VIDEO_HWDEC_BIN and Vulkan DMA-BUF import"]
fn frames_survive_a_new_sequence_header() -> Result<()> {
    let Some(gpu) = gpu_of_the_helper()? else {
        return Ok(());
    };
    let dir = clip_dir()?;
    let mut stream = Vec::new();
    for (index, (profile, refs)) in [("main", "1"), ("high", "6"), ("main", "2")]
        .into_iter()
        .enumerate()
    {
        let part = dir.path().join(format!("{index}.h264"));
        ffmpeg(
            &format!("testsrc2=size=640x360:rate=30,hue=h={}", index * 90),
            &[
                "-vf",
                "setparams=range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
                "-c:v",
                "libx264",
                "-profile:v",
                profile,
                "-refs",
                refs,
                "-bf",
                "0",
                "-pix_fmt",
                "yuv420p",
            ],
            &part,
        )?;
        stream.extend(std::fs::read(&part)?);
    }
    let raw = dir.path().join("all.h264");
    std::fs::write(&raw, stream)?;
    let path = dir.path().join("all.mkv");
    let muxed = Command::new(wlr_video::trusted_ffmpeg()?)
        .args(["-nostdin", "-loglevel", "error", "-fflags", "+genpts"])
        .args(["-r", "30", "-i"])
        .arg(&raw)
        .args(["-c", "copy", "-y"])
        .arg(&path)
        .status()?;
    ensure!(muxed.success(), "muxing the joined stream: {muxed}");
    let [clip, ..] = clips();
    compare(&gpu, &path, &clip, [640, 360], false, 9)
}

fn clip_dir() -> Result<tempfile::TempDir> {
    Ok(tempfile::Builder::new()
        .prefix("wlr-video-dmabuf-")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))?)
}

/// The GPU both the helper and the renderer use, or `None` on a host without one.
fn gpu_of_the_helper() -> Result<Option<Gpu>> {
    // Only a missing render node or import skips the test, and a GPU without
    // 16-bit textures skips the P010 clips; on a host that has them every clip
    // must take the DMA-BUF path. The helper is the installation's
    // `wlr-video-hwdec`, another package: the gate builds it and names it.
    let helper = PathBuf::from(
        std::env::var_os("WLR_VIDEO_HWDEC_BIN")
            .context("WLR_VIDEO_HWDEC_BIN names the built wlr-video-hwdec binary")?,
    );
    let Some(node) = wlr_host_env::drm::select_render_node()? else {
        eprintln!("skip: no DRM render node");
        return Ok(None);
    };
    let pci = wlr_host_env::drm::pci_address_of_node(&node)?;
    let instance = Gpu::instance();
    let adapter = pci
        .as_deref()
        .and_then(|address| Gpu::adapter_at_pci(&instance, address))
        .with_context(|| format!("no Vulkan adapter at {}", node.display()))?;
    let gpu = Gpu::open(instance, adapter)?;
    if !gpu.dmabuf_import() {
        eprintln!("skip: the Vulkan device does not import DMA-BUFs");
        return Ok(None);
    }
    let info = gpu.adapter.get_info();
    let (render_node, _) =
        wlr_host_env::drm::render_node_for_gpu(&wlr_host_env::drm::GpuIdentity {
            pci_address: gpu.pci_address(),
            vendor: info.vendor,
            device: info.device,
        })?;
    assert_eq!(render_node, node, "VA-API and Vulkan must use the same GPU");
    wlr_video::use_vaapi_render_node(node)?;
    wlr_video::use_hwdec_helper(helper)?;
    Ok(Some(gpu))
}

/// Shows a frame of the helper through `renderer`.
fn import(
    renderer: &mut FrameRenderer,
    gpu: &Gpu,
    frame: Arc<VideoDmabufFrame>,
    color: Yuv420Color,
) -> Result<()> {
    let plane = |i: usize| {
        let layout = frame.planes[i];
        DmabufPlane {
            fd: frame.plane_fd(i).expect("helper returned both planes"),
            offset: layout.offset,
            pitch: layout.pitch,
        }
    };
    let view = DmabufYuv420 {
        extent: [frame.width, frame.height],
        format: content_format(frame.format),
        modifier: frame.modifier,
        planes: [plane(0), plane(1)],
        color,
    };
    // SAFETY: These exact layouts came from the helper's synchronized surface
    // on the same GPU. Its release guard stays with the shown frame.
    unsafe { renderer.upload_yuv420_dmabuf(gpu, view, Box::new(Arc::clone(&frame))) }
        .with_context(|| format!("importing modifier {:#x}", frame.modifier))
}

/// Decodes the first `frames` frames through the helper and the CPU decoder and
/// requires the converted pixels to agree within the parity bound (2 per channel).
fn compare(
    gpu: &Gpu,
    path: &Path,
    clip: &Clip,
    extent: [u32; 2],
    p010: bool,
    frames: usize,
) -> Result<()> {
    let output = VideoOutput::Yuv420 { p010 };
    let mut hw = VideoDecoder::open_with_output(
        File::open(path)?,
        VideoDecodePolicy::ZeroCopy {
            setting: HwdecSetting::Auto,
            dmabuf_import: gpu.dmabuf_import(),
        },
        output,
    )?;
    ensure!(
        matches!(hw.decode_path(), DecodePath::Vaapi(_)),
        "decode path {}",
        hw.decode_path()
    );
    let mut cpu =
        VideoDecoder::open_with_output(File::open(path)?, VideoDecodePolicy::Software, output)?;
    let mut imported = FrameRenderer::new(gpu, wgpu::TextureFormat::Rgba8Unorm)?;
    let mut uploaded = FrameRenderer::new(gpu, wgpu::TextureFormat::Rgba8Unorm)?;
    let format = content_format(clip.format);
    let (resolved, color) = clip.color;
    for index in 0..frames {
        let DecodePoll::DmabufFrame(frame) = next_frame(&mut hw)? else {
            bail!("frame {index}: decoder used {:?}", hw.backend_status());
        };
        let DecodePoll::Yuv420Frame(reference) = next_frame(&mut cpu)? else {
            bail!("frame {index}: missing CPU 4:2:0 reference");
        };
        assert_eq!(
            frame.pts, reference.pts,
            "frame {index} presentation timestamp"
        );
        assert_eq!(
            frame.source_pts, reference.source_pts,
            "frame {index} source timestamp"
        );
        assert_eq!([frame.width, frame.height], extent);
        assert_eq!([reference.width, reference.height], extent);
        assert_eq!((frame.format, frame.color), (clip.format, resolved));
        assert_eq!((reference.format, reference.color), (clip.format, resolved));

        let modifier = frame.modifier;
        import(&mut imported, gpu, Arc::new(frame), color)
            .with_context(|| format!("frame {index}"))?;

        let row = reference.width as usize * format.sample_bytes();
        let (y, uv) = reference.bytes.split_at(row * reference.height as usize);
        uploaded.upload_yuv420(
            gpu,
            CpuYuv420FrameView {
                y,
                uv,
                width: reference.width,
                height: reference.height,
                y_stride: row,
                uv_stride: row,
                timestamp: reference.pts,
                format,
                color,
            },
        )?;
        let actual = imported.capture(gpu, extent)?;
        let expected = uploaded.capture(gpu, extent)?;
        imported.poll_dmabuf();
        assert_eq!(actual.len(), expected.len());
        let (max, differing) =
            actual
                .iter()
                .zip(&expected)
                .fold((0, 0_usize), |(max, differing), (a, b)| {
                    let delta = a.abs_diff(*b);
                    (max.max(delta), differing + usize::from(delta != 0))
                });
        println!(
            "{} {extent:?} frame {index} {:?} modifier {modifier:#x}: max {max}, differing channels {differing}/{}",
            clip.file,
            clip.format,
            actual.len()
        );
        if let Some((channel, (a, b))) = actual
            .iter()
            .zip(&expected)
            .enumerate()
            .find(|(_, (a, b))| a.abs_diff(**b) > 2)
        {
            bail!(
                "frame {index}, pixel {}, channel {}: DMA-BUF {a}, CPU {b}",
                channel / 4,
                channel % 4
            );
        }
    }
    hw.stop()?;
    cpu.stop()?;
    Ok(())
}

fn encode(path: &Path, clip: &Clip, [width, height]: [u32; 2]) -> Result<()> {
    let source = format!("testsrc2=size={width}x{height}:rate=30");
    ffmpeg(&source, clip.encode, path)
}

/// Encodes three frames of the lavfi `source` with `encode` arguments.
fn ffmpeg(source: &str, encode: &[&str], path: &Path) -> Result<()> {
    let result = Command::new(wlr_video::trusted_ffmpeg()?)
        .args(["-nostdin", "-hide_banner", "-loglevel", "error"])
        .args(["-f", "lavfi", "-i", source, "-frames:v", "3"])
        .args(encode)
        .args(["-chroma_sample_location", "left", "-threads", "1", "-y"])
        .arg(path)
        .output()?;
    if !result.status.success() {
        bail!(
            "FFmpeg fixture {}: {}",
            path.display(),
            String::from_utf8_lossy(&result.stderr)
        );
    }
    Ok(())
}

fn next_frame(decoder: &mut VideoDecoder) -> Result<DecodePoll> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match decoder.poll_frame()? {
            DecodePoll::Pending if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(2));
            }
            DecodePoll::Pending => bail!("decoder did not produce a frame within five seconds"),
            DecodePoll::Eof => bail!("early video EOF"),
            frame => return Ok(frame),
        }
    }
}
