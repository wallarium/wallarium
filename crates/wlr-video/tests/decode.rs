#![cfg(unix)]
//! Real-media decode tests; they open inputs through Unix descriptors.

use std::{
    fs::{self, File, OpenOptions},
    net::TcpListener,
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

use wlr_video::{DecodePoll, VideoDecoder, VideoFrame};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-video-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn clip(&self, filter: &str) -> PathBuf {
        self.source_clip("testsrc=size=64x32:rate=10:duration=0.4", filter)
    }

    fn source_clip(&self, source: &str, filter: &str) -> PathBuf {
        let path = self.0.join("clip ' $(touch NEVER) ;.mkv");
        let status = Command::new("/usr/bin/ffmpeg")
            .args([
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                source,
                "-vf",
                filter,
                "-fps_mode",
                "passthrough",
                "-c:v",
                "ffv1",
                "-pix_fmt",
                "bgr0",
                "-threads",
                "1",
                "-y",
            ])
            .arg(&path)
            .status()
            .unwrap();
        assert!(
            status.success(),
            "FFmpeg fixture generation failed: {status}"
        );
        path
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn next(decoder: &mut VideoDecoder) -> Option<VideoFrame> {
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        match decoder.poll_frame().unwrap() {
            DecodePoll::Frame(frame) => return Some(frame),
            DecodePoll::Eof => return None,
            DecodePoll::Yuv420Frame(_) => panic!("RGBA-only test received YUV 4:2:0"),
            DecodePoll::DmabufFrame(_) => panic!("RGBA-only test received dmabuf"),
            DecodePoll::Pending => thread::sleep(Duration::from_millis(1)),
        }
        assert!(
            Instant::now() < deadline,
            "decoder did not produce a frame by deadline"
        );
    }
}

#[test]
fn real_vfr_pixels_pts_eof_and_two_loops() {
    let fixture = Fixture::new();
    let path = fixture.clip("setpts=N*N/(10*TB)");
    let mut decoder = VideoDecoder::open(File::open(&path).unwrap()).unwrap();
    assert_eq!((decoder.info().width, decoder.info().height), (64, 32));
    let mut first_loop = Vec::new();
    for loop_index in 0..2 {
        let mut frames = Vec::new();
        while let Some(frame) = next(&mut decoder) {
            frames.push(frame);
        }
        assert_eq!(frames.len(), 4, "loop {loop_index}");
        for (frame, millis) in frames.iter().zip([0, 100, 400, 900]) {
            assert_eq!(frame.pts, Duration::from_millis(millis));
            assert_eq!(frame.duration, Duration::from_millis(100));
            assert_eq!(frame.rgba.len(), 64 * 32 * 4);
            assert_eq!(frame.stride, 64 * 4);
            assert!(frame.rgba.as_chunks::<4>().0.iter().all(|v| v[3] == 255));
            // Static top-row markers independently check RGBA channel ordering.
            assert_eq!(&frame.rgba[12 * 4..12 * 4 + 4], &[255, 0, 0, 255]);
            assert_eq!(&frame.rgba[40 * 4..40 * 4 + 4], &[0, 255, 0, 255]);
            assert_eq!(&frame.rgba[24 * 4..24 * 4 + 4], &[0, 0, 255, 255]);
        }
        assert_ne!(
            frames[0].rgba, frames[3].rgba,
            "real image motion must survive decoding"
        );
        assert!(matches!(decoder.poll_frame().unwrap(), DecodePoll::Eof));
        if loop_index == 0 {
            first_loop = frames;
            decoder.restart().unwrap();
        } else {
            for (first, second) in first_loop.iter().zip(&frames) {
                assert_eq!(first.rgba, second.rgba, "loop restart changed pixels");
                assert_eq!(first.pts, second.pts, "loop restart changed PTS");
            }
        }
    }
    decoder.stop().unwrap();
}

#[test]
fn recycled_frame_storage_is_bit_identical_to_held_frames() {
    // 30 frames of moving testsrc: every frame differs from its neighbours.
    let fixture = Fixture::new();
    let path = fixture.source_clip("testsrc=size=64x32:rate=30:duration=1", "null");
    let mut decoder = VideoDecoder::open(File::open(&path).unwrap()).unwrap();
    // Loop 1 holds every frame, so no storage can be recycled while it is readable.
    let mut held = Vec::new();
    let mut at_receipt = Vec::new();
    while let Some(frame) = next(&mut decoder) {
        at_receipt.push(frame.rgba.to_vec());
        held.push(frame);
    }
    assert_eq!(held.len(), 30);
    for (index, frame) in held.iter().enumerate() {
        assert_eq!(
            frame.rgba, at_receipt[index],
            "held frame {index} was overwritten"
        );
        assert!(
            held[..index]
                .iter()
                .all(|other| other.rgba.as_ptr() != frame.rgba.as_ptr())
        );
    }
    assert_ne!(held[0].rgba, held[1].rgba, "fixture frames must differ");
    // Loop 2 drops each frame at once, so decoding runs through recycled storage.
    decoder.restart().unwrap();
    let mut storage = std::collections::HashSet::new();
    let mut index = 0;
    while let Some(frame) = next(&mut decoder) {
        assert_eq!(
            frame.rgba, held[index].rgba,
            "recycled frame {index} differs"
        );
        assert_eq!(frame.pts, held[index].pts);
        storage.insert(frame.rgba.as_ptr() as usize);
        index += 1;
    }
    assert_eq!(index, 30);
    decoder.stop().unwrap();
    drop(held);
    // Held loop-1 storage stays live during loop 2, so reuse must come from the pool.
    assert!(
        storage.len() < 30,
        "dropped frames were not recycled: {}",
        storage.len()
    );
}

#[test]
fn secure_owned_file_survives_path_replacement_and_stop_is_idempotent() {
    let fixture = Fixture::new();
    let path = fixture.clip("null");
    let file = File::open(&path).unwrap();
    fs::remove_file(&path).unwrap();
    fs::write(&path, b"replacement is not a video").unwrap();
    let mut decoder = VideoDecoder::open(file).unwrap();
    assert!(next(&mut decoder).is_some());
    let start = Instant::now();
    decoder.stop().unwrap();
    assert!(start.elapsed() < Duration::from_secs(1));
    decoder.stop().unwrap();
    assert!(matches!(decoder.poll_frame().unwrap(), DecodePoll::Eof));
    decoder.restart().unwrap();
    assert_eq!(next(&mut decoder).unwrap().pts, Duration::ZERO);
    decoder.stop().unwrap();
}

#[test]
fn held_frame_backpressure_does_not_expire_decode_and_stop_joins_full_worker() {
    let fixture = Fixture::new();
    let path = fixture.source_clip("testsrc=size=64x32:rate=10:duration=4", "null");
    let mut decoder = VideoDecoder::open(File::open(path).unwrap()).unwrap();
    let first = next(&mut decoder).unwrap();
    // Longer than the native no-progress budget: deliberate consumer backpressure
    // must neither expire decode nor require an unbounded frame queue.
    thread::sleep(Duration::from_millis(5250));
    // The public queue holds at most 16 frames plus one worker-held frame.
    // Frame 21 therefore requires new native reads after the paused queue drains;
    // merely receiving its first old frame would not prove decode resumed.
    for index in 1..=21 {
        let resumed = next(&mut decoder).unwrap();
        assert_eq!(
            resumed.pts,
            Duration::from_millis(index * 100),
            "decode must resume beyond its bounded prefetched frames"
        );
    }
    thread::sleep(Duration::from_millis(50));
    let started = Instant::now();
    decoder.stop().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "full frame channel blocked cancellation"
    );
    assert!(matches!(decoder.poll_frame().unwrap(), DecodePoll::Eof));
    assert_eq!(&first.rgba[12 * 4..12 * 4 + 4], &[255, 0, 0, 255]);
    decoder.restart().unwrap();
    assert_eq!(next(&mut decoder).unwrap().pts, Duration::ZERO);
    decoder.stop().unwrap();
}

/// ffprobe accepts the file and the decoder fails on its second frame: the error is what
/// FFmpeg said, not its exit code.
#[test]
fn a_video_damaged_in_the_middle_says_why_it_cannot_be_decoded() {
    let fixture = Fixture::new();
    let path = fixture.0.join("damaged.mov");
    let status = Command::new("/usr/bin/ffmpeg")
        .args(["-nostdin", "-loglevel", "error", "-f", "lavfi", "-i"])
        .args(["testsrc=size=64x32:rate=10:duration=0.4", "-c:v", "png"])
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success());
    let mut bytes = fs::read(&path).unwrap();
    let media = bytes.windows(4).position(|tag| tag == b"mdat").unwrap() + 4;
    let size = u32::from_be_bytes(bytes[media - 8..media - 4].try_into().unwrap()) as usize;
    bytes[media + size / 2..media - 8 + size].fill(0);
    fs::write(&path, bytes).unwrap();
    let mut decoder = VideoDecoder::open(File::open(&path).unwrap()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let error = loop {
        match decoder.poll_frame() {
            Err(error) => break error.to_string(),
            Ok(DecodePoll::Eof) => panic!("damaged video decoded to its end"),
            Ok(_) => thread::sleep(Duration::from_millis(1)),
        }
        assert!(Instant::now() < deadline);
    };
    decoder.stop().unwrap();
    assert!(
        error.starts_with("the media file cannot be decoded: ")
            && error.contains("Invalid data found when processing input"),
        "{error}"
    );
}

/// A valid GIF is no video container of ours: the refusal names the format.
#[test]
fn a_gif_is_refused_by_the_name_of_its_format() {
    let fixture = Fixture::new();
    let path = fixture.0.join("picture.mp4");
    let status = Command::new("/usr/bin/ffmpeg")
        .args(["-nostdin", "-loglevel", "error", "-f", "lavfi", "-i"])
        .args(["testsrc=size=64x32:rate=10:duration=0.4", "-f", "gif"])
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success());
    let error = VideoDecoder::open(File::open(&path).unwrap()).unwrap_err();
    assert_eq!(
        error.to_string(),
        "the media file cannot be read: \
         format gif is not supported here, only mov,matroska,webm,avi"
    );
}

#[test]
fn malformed_empty_and_non_regular_inputs_are_errors() {
    let fixture = Fixture::new();
    let path = fixture.0.join("invalid.mp4");
    fs::write(&path, b"malformed media").unwrap();
    assert!(VideoDecoder::open(File::open(&path).unwrap()).is_err());
    fs::write(&path, b"").unwrap();
    assert!(VideoDecoder::open(File::open(&path).unwrap()).is_err());
    assert!(VideoDecoder::open(File::open(&fixture.0).unwrap()).is_err());
    let fifo = fixture.0.join("fifo.mp4");
    assert!(
        Command::new("/usr/bin/mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let input = OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
        .open(fifo)
        .unwrap();
    let start = Instant::now();
    assert!(matches!(
        VideoDecoder::open(input),
        Err(wlr_video::VideoError::Unsupported(_))
    ));
    assert!(
        start.elapsed() < Duration::from_millis(100),
        "FIFO must fail before probe"
    );
    let oversized = File::create(&path).unwrap();
    oversized.set_len(8 * 1024 * 1024 * 1024 + 1).unwrap();
    assert!(matches!(
        VideoDecoder::open(File::open(&path).unwrap()),
        Err(wlr_video::VideoError::Limit(_))
    ));
    let playlist = fixture.0.join("external.m3u8");
    let endpoint = TcpListener::bind("127.0.0.1:0").unwrap();
    endpoint.set_nonblocking(true).unwrap();
    fs::write(&playlist, format!("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nhttp://{}/forbidden.ts\n#EXT-X-ENDLIST\n", endpoint.local_addr().unwrap())).unwrap();
    let started = Instant::now();
    assert!(
        VideoDecoder::open(File::open(playlist).unwrap()).is_err(),
        "playlist demuxers are forbidden"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "playlist must fail before network I/O"
    );
    assert!(
        matches!(endpoint.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "secondary URL in rejected media reached canary endpoint"
    );
}

#[test]
fn bt709_and_bt601_limited_gray_keep_encoded_values() {
    /// The full-range code of a limited gray; the transfer function stays.
    fn expected(y: u8) -> u8 {
        ((f64::from(y) - 16.0) / 219.0 * 255.0).round() as u8
    }
    let fixture = Fixture::new();
    let raw = fixture.0.join("gray.yuv");
    let mut pixels = Vec::new();
    for y in [16, 64, 126, 235] {
        pixels.extend(vec![y; 16 * 16]);
        pixels.extend(vec![128; 16 * 16 / 2]);
    }
    fs::write(&raw, pixels).unwrap();
    for standard in ["bt709", "smpte170m"] {
        let path = fixture.0.join(format!("{standard}.mp4"));
        let status = Command::new("/usr/bin/ffmpeg")
            .args([
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "rawvideo",
                "-pixel_format",
                "yuv420p",
                "-video_size",
                "16x16",
                "-framerate",
                "5",
                "-i",
            ])
            .arg(&raw)
            .args([
                "-c:v",
                "libx264",
                "-qp",
                "0",
                "-threads",
                "1",
                // FFmpeg 9 output colour options (and x264 VUI params) leave raw
                // input frames untagged; tag them in the graph.
                "-vf",
                &format!(
                    "setparams=range=tv:color_primaries={standard}:color_trc={standard}:colorspace={standard}"
                ),
                "-y",
            ])
            .arg(&path)
            .status()
            .unwrap();
        assert!(
            status.success(),
            "lossless H264 color fixture failed: {status}"
        );
        let mut decoder = VideoDecoder::open(File::open(&path).unwrap()).unwrap();
        assert!(
            decoder.info().color_assumptions.is_empty(),
            "tagged fixture {standard}: {:?}",
            decoder.info()
        );
        for y in [16, 64, 126, 235] {
            let frame = next(&mut decoder).unwrap();
            let target = expected(y);
            // Two 8-bit YUV/RGB conversion quantizations allow at most three code values.
            for pixel in frame.rgba.as_chunks::<4>().0 {
                for channel in &pixel[..3] {
                    assert!(
                        channel.abs_diff(target) <= 3,
                        "{standard} Y={y} expected={target}, actual={pixel:?}"
                    );
                }
                assert_eq!(pixel[3], 255);
            }
        }
        assert!(next(&mut decoder).is_none());
        decoder.stop().unwrap();
    }
}

/// Full-range BT.709 4:4:4 is already the graph's intermediate: `colorspace` has
/// nothing to convert and must not be asked to (it refuses yuvj444p).
#[test]
fn full_range_444_decodes_to_the_encoded_colour() {
    const COLOR: [u8; 3] = [200, 60, 30];
    let fixture = Fixture::new();
    for codec in ["libx264", "mjpeg"] {
        for (tags, height, matrix, params, expected) in [
            (
                "bt709",
                720,
                "bt709",
                "colorspace=bt709:color_trc=bt709:color_primaries=bt709",
                COLOR,
            ),
            (
                "srgb",
                720,
                "bt709",
                "colorspace=bt709:color_trc=iec61966-2-1:color_primaries=bt709",
                COLOR,
            ),
            // 720 lines without tags are BT.709; JPEG itself says BT.601.
            (
                "untagged",
                720,
                if codec == "mjpeg" { "bt601" } else { "bt709" },
                "colorspace=unknown:color_trc=unknown:color_primaries=unknown",
                COLOR,
            ),
            // SD lines without tags are BT.601; its primaries are converted to BT.709
            // in linear light (computed by hand, not by FFmpeg).
            (
                "untagged-sd",
                64,
                "bt601",
                "colorspace=unknown:color_trc=unknown:color_primaries=unknown",
                [194, 65, 29],
            ),
        ] {
            let context = format!("{codec} {tags}");
            let path = fixture.0.join(format!("{codec}-{tags}.mkv"));
            let status = Command::new("/usr/bin/ffmpeg")
                .args(["-nostdin", "-hide_banner", "-loglevel", "error"])
                .args(["-f", "lavfi", "-i"])
                .arg(format!("color=0xc83c1e:s=64x{height}:r=5:d=0.4"))
                .args([
                    "-vf",
                    &format!(
                        "scale=out_color_matrix={matrix}:out_range=pc,format=yuvj444p,setparams=range=pc:{params}"
                    ),
                ])
                .args(["-c:v", codec, "-q:v", "1", "-threads", "1", "-y"])
                .arg(&path)
                .status()
                .unwrap();
            assert!(status.success(), "{context}: {status}");
            let mut decoder = VideoDecoder::open(File::open(&path).unwrap()).unwrap();
            let assumptions = decoder.info().color_assumptions.clone();
            let frame = next(&mut decoder)
                .unwrap_or_else(|| panic!("{context}: no frame ({assumptions:?})"));
            let pixel = &frame.rgba[..4];
            assert!(
                pixel[..3]
                    .iter()
                    .zip(expected)
                    .all(|(actual, expected)| actual.abs_diff(expected) <= 4),
                "{context}: {pixel:?}, expected {expected:?} ({assumptions:?})"
            );
            decoder.stop().unwrap();
        }
    }
}

/// VA-API admission under the 4:2:0 output: only the zero-copy codec profiles
/// (H.264 8-bit, HEVC Main/Main 10, AV1 Main) reach the helper. Compiled where
/// `select` gets as far as the profile check (Linux); the setting and the
/// import capability are fixed by the test, and the render node and helper
/// are checked only after the profile.
#[cfg(target_os = "linux")]
mod zero_copy_profile {
    use std::{
        fs::File,
        path::{Path, PathBuf},
        process::Command,
        thread,
        time::{Duration, Instant},
    };

    use wlr_video::{
        CpuReason, DecodePath, DecodePoll, HwdecSetting, PrepareCancel, VideoDecodePolicy,
        VideoDecoder, VideoOutput, Yuv420Format,
    };

    fn encode(dir: &Path, name: &str, encode: &[&str]) -> PathBuf {
        let path = dir.join(name);
        let result = Command::new("/usr/bin/ffmpeg")
            .args([
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
            ])
            .args(["-i", "testsrc2=size=128x72:rate=30", "-frames:v", "3"])
            .args(encode)
            .args(["-chroma_sample_location", "left", "-threads", "1", "-y"])
            .arg(&path)
            .output()
            .expect("ffmpeg fixture");
        assert!(
            result.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        path
    }

    fn open(path: &Path) -> VideoDecoder {
        VideoDecoder::open_cancellable_with_output(
            File::open(path).expect("clip"),
            &PrepareCancel::new(),
            VideoDecodePolicy::ZeroCopy {
                setting: HwdecSetting::Auto,
                dmabuf_import: true,
            },
            VideoOutput::Yuv420 { p010: true },
        )
        .expect("open decoder")
    }

    #[test]
    fn zero_copy_policy_keeps_codec_profiles_outside_the_list_on_cpu_yuv420() {
        let dir = tempfile::tempdir().expect("fixture directory");
        for (name, encode_args, format) in [
            (
                "h264-high10.mp4",
                &[
                    "-vf",
                    "format=yuv420p10le,setparams=range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
                    "-c:v",
                    "libx264",
                    "-pix_fmt",
                    "yuv420p10le",
                ][..],
                Yuv420Format::P010,
            ),
            // VP9 through VA-API is not bit-exact on every driver.
            (
                "vp9-profile0.webm",
                &[
                    "-vf",
                    "setparams=range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
                    "-c:v",
                    "libvpx-vp9",
                    "-profile:v",
                    "0",
                    "-pix_fmt",
                    "yuv420p",
                ][..],
                Yuv420Format::Nv12,
            ),
            (
                "vp9-profile2.webm",
                &[
                    "-vf",
                    "format=yuv420p10le,setparams=range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
                    "-c:v",
                    "libvpx-vp9",
                    "-profile:v",
                    "2",
                    "-pix_fmt",
                    "yuv420p10le",
                ][..],
                Yuv420Format::P010,
            ),
        ] {
            let path = encode(dir.path(), name, encode_args);
            let mut decoder = open(&path);
            assert_eq!(
                decoder.decode_path(),
                &DecodePath::Cpu(CpuReason::Profile),
                "{name}"
            );
            let deadline = Instant::now() + Duration::from_secs(5);
            let frame = loop {
                match decoder.poll_frame().expect("decode") {
                    DecodePoll::Pending if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(1));
                    }
                    event => break event,
                }
            };
            decoder.stop().expect("stop decoder");
            let DecodePoll::Yuv420Frame(frame) = frame else {
                panic!("{name}: expected CPU 4:2:0 planes, got {frame:?}");
            };
            assert_eq!(frame.format, format, "{name}");
        }

        // Control: the same environment admits listed profiles in any admitted
        // SDR colour past the profile check, so the reason above is the stream,
        // not the host.
        for (name, encode_args) in [
            (
                "h264-bt601-full.mp4",
                &[
                    "-vf",
                    "setparams=range=pc:color_primaries=smpte170m:color_trc=smpte170m:colorspace=smpte170m",
                    "-c:v",
                    "libx264",
                    "-pix_fmt",
                    "yuv420p",
                ][..],
            ),
            (
                "hevc-main10.mkv",
                &[
                    "-vf",
                    "format=yuv420p10le,setparams=range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
                    "-c:v",
                    "libx265",
                    "-x265-params",
                    "log-level=error",
                    "-pix_fmt",
                    "yuv420p10le",
                ][..],
            ),
        ] {
            let listed = encode(dir.path(), name, encode_args);
            let mut decoder = open(&listed);
            let path = decoder.decode_path().clone();
            decoder.stop().expect("stop decoder");
            assert_ne!(path, DecodePath::Cpu(CpuReason::Profile), "{name}");
        }
    }
}
