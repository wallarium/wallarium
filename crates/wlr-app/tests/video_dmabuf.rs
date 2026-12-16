#![cfg(target_os = "linux")]
#![allow(
    unsafe_code,
    reason = "imports completed VA-API surfaces in the offscreen parity test"
)]

use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, bail};
use wlr_content::{CpuYuv420FrameView, Yuv420Color, Yuv420Format};
use wlr_render::{DmabufNv12, DmabufPlane, FrameRenderer, Gpu};
use wlr_video::{
    DecodePath, DecodePoll, HwdecSetting, VideoDecodePolicy, VideoDecoder, VideoOutput,
};

const EXTENT: [u32; 2] = [640, 360];

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Result<Self> {
        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("wlr-video-dmabuf-{}-{stamp}", std::process::id()));
        fs::create_dir(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
#[ignore = "requires FFmpeg with libx264, a VA-API shim build and Vulkan DMA-BUF import"]
fn vaapi_dmabuf_matches_cpu_nv12() -> Result<()> {
    if !wlr_video::hw::path::BUILT_WITH_VAAPI {
        return Ok(());
    }
    let Some(node) = wlr_host_env::drm::select_render_node()? else {
        return Ok(());
    };
    let pci = wlr_host_env::drm::pci_address_of_node(&node)?;
    let gpu = Gpu::new_on(Gpu::instance(), None, pci.as_deref())?;
    if !gpu.dmabuf_import() {
        return Ok(());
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
    wlr_video::use_hwdec_helper(
        PathBuf::from(env!("CARGO_BIN_EXE_wallarium")),
        vec!["video-hwdec".into()],
    )?;

    let fixture = Fixture::new()?;
    let clip = fixture.0.join("bt709.mp4");
    generate_clip(&clip)?;
    let mut hw = VideoDecoder::open_with_output(
        File::open(&clip)?,
        VideoDecodePolicy::ZeroCopy {
            setting: HwdecSetting::Auto,
            dmabuf_import: gpu.dmabuf_import(),
        },
        VideoOutput::Yuv420 { p010: false },
    )?;
    assert!(
        matches!(hw.decode_path(), DecodePath::Vaapi(_)),
        "{:?}",
        hw.decode_path()
    );
    let mut cpu = VideoDecoder::open_with_output(
        File::open(&clip)?,
        VideoDecodePolicy::Software,
        VideoOutput::Yuv420 { p010: false },
    )?;
    let mut imported = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm)?;
    let mut uploaded = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm)?;
    for index in 0..3 {
        let DecodePoll::DmabufFrame(frame) = next_frame(&mut hw)? else {
            bail!("frame {index}: decoder used {:?}", hw.backend_status());
        };
        let DecodePoll::Yuv420Frame(reference) = next_frame(&mut cpu)? else {
            bail!("frame {index}: missing CPU NV12 reference");
        };
        assert_eq!(
            frame.pts, reference.pts,
            "frame {index} presentation timestamp"
        );
        assert_eq!(
            frame.source_pts, reference.source_pts,
            "frame {index} source timestamp"
        );
        assert_eq!([frame.width, frame.height], EXTENT);
        assert_eq!([reference.width, reference.height], EXTENT);
        assert_eq!(frame.color, wlr_video::ResolvedYuvColor::BT709_LIMITED);
        assert_eq!(reference.color, frame.color);
        assert_eq!(reference.format, wlr_video::Yuv420Format::Nv12);

        let frame = Arc::new(frame);
        let plane = |i: usize| {
            let layout = frame.planes[i];
            DmabufPlane {
                fd: frame.plane_fd(i).expect("helper returned both NV12 planes"),
                offset: layout.offset,
                pitch: layout.pitch,
            }
        };
        let view = DmabufNv12 {
            extent: EXTENT,
            modifier: frame.modifier,
            planes: [plane(0), plane(1)],
            color: Yuv420Color::BT709_LIMITED,
        };
        // SAFETY: These exact layouts came from the helper's synchronized
        // VA-API surface on the same GPU. Its release guard stays with the pass.
        unsafe { imported.upload_nv12_dmabuf(&gpu, view, Box::new(Arc::clone(&frame))) }
            .with_context(|| format!("importing frame {index}, modifier {:#x}", frame.modifier))?;
        drop(frame);

        let width = reference.width as usize;
        let (y, uv) = reference.bytes.split_at(width * reference.height as usize);
        uploaded.upload_yuv420(
            &gpu,
            CpuYuv420FrameView {
                y,
                uv,
                width: reference.width,
                height: reference.height,
                y_stride: width,
                uv_stride: width,
                timestamp: reference.pts,
                format: Yuv420Format::Nv12,
                color: Yuv420Color::BT709_LIMITED,
            },
        )?;
        let actual = imported.capture(&gpu, EXTENT)?;
        let expected = uploaded.capture(&gpu, EXTENT)?;
        imported.poll_dmabuf();
        assert_eq!(actual.len(), expected.len());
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

fn generate_clip(path: &Path) -> Result<()> {
    // FFmpeg 9 output options leave lavfi primaries and transfer unspecified.
    // The probe treats untagged SD as BT.601, which falls outside the NV12 profile.
    let result = Command::new("/usr/bin/ffmpeg")
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=30",
            "-vf",
            "setparams=range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
            "-frames:v",
            "3",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(path)
        .output()?;
    if !result.status.success() {
        bail!(
            "FFmpeg fixture generation: {}",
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
