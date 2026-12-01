//! Native test for progressive SDR10 playback. No actual decoder output is
//! used as the expected color reference. Border RGB is outside this oracle.
use std::{
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn stored_header_matches(
    facts: &serde_json::Value,
    range: &str,
    matrix: &str,
    transfer: &str,
    primaries: &str,
) -> bool {
    facts["width"].as_u64() == Some(64)
        && facts["height"].as_u64() == Some(32)
        && [
            ("codec_name", "ffv1"),
            ("pix_fmt", "yuv444p10le"),
            ("bits_per_raw_sample", "10"),
            ("field_order", "progressive"),
            ("color_range", range),
            ("color_space", matrix),
            ("color_transfer", transfer),
            ("color_primaries", primaries),
            ("r_frame_rate", "10/1"),
        ]
        .iter()
        .all(|(key, expected)| facts[key].as_str() == Some(*expected))
}

#[test]
fn native_storage_header_refuses_eight_bit_fallback_depth_and_tag_changes() {
    let valid = serde_json::json!({
        "codec_name": "ffv1", "width": 64, "height": 32,
        "pix_fmt": "yuv444p10le", "bits_per_raw_sample": "10",
        "field_order": "progressive", "color_range": "tv",
        "color_space": "bt709", "color_transfer": "iec61966-2-1",
        "color_primaries": "bt709", "r_frame_rate": "10/1"
    });
    let matches = |facts: &serde_json::Value| {
        stored_header_matches(facts, "tv", "bt709", "iec61966-2-1", "bt709")
    };
    assert!(matches(&valid));
    // Clone an immutable header to test independent mutations of actual facts.
    let mut eight_bit = valid.clone();
    eight_bit["pix_fmt"] = serde_json::json!("yuv444p");
    eight_bit["bits_per_raw_sample"] = serde_json::json!("8");
    assert!(!matches(&eight_bit), "8-bit fallback must refuse capture");
    for (key, wrong) in [
        ("bits_per_raw_sample", serde_json::json!("8")),
        ("pix_fmt", serde_json::json!("yuv422p10le")),
        ("field_order", serde_json::json!("tt")),
        ("width", serde_json::json!(63)),
        ("height", serde_json::json!(31)),
        ("color_range", serde_json::json!("pc")),
        ("color_space", serde_json::json!("smpte170m")),
        ("color_transfer", serde_json::json!("bt709")),
        ("color_primaries", serde_json::json!("smpte170m")),
        ("r_frame_rate", serde_json::json!("25/1")),
        ("codec_name", serde_json::json!("h264")),
    ] {
        let mut changed = valid.clone();
        changed[key] = wrong;
        assert!(!matches(&changed), "mismatched {key} must refuse capture");
    }
}

#[test]
#[ignore = "ENV-only finite FFmpeg/Vulkan production CLI SDR10 appointment; exact source/ELF bindings required"]
fn production_capture_converts_literal_ten_bit_sdr_range_matrix_and_transfer() {
    // Run once inside the existing owned process-tree supervisor with outer120s,
    // kill2s, memory2GiB and log64KiB. Source generation has no candidate filter.
    let path = std::env::temp_dir().join(format!(
        "wlr-video-sdr10-gpu-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&path).unwrap();
    let fixture = Fixture(path);
    // Independent literal oracle from unsigned10-bit code normalization:
    // tv Y=(Y-64)/876, C=(C-512)/896; pc Y=Y/1023,C=(C-512)/1023.
    // 601 includes inverse SMPTE170M OETF, SMPTE-C->709 primaries and sRGB OETF.
    // These tuples were fixed before execution, not calculated from FFmpeg.
    for (id, range, matrix, transfer, primaries, black, white, expected) in [
        (
            "709-tv",
            "tv",
            "bt709",
            "iec61966-2-1",
            "bt709",
            64_u16,
            940_u16,
            [
                [0_u8, 0, 0],
                [255, 255, 255],
                [128, 128, 128],
                [230, 107, 36],
            ],
        ),
        (
            "709-pc",
            "pc",
            "bt709",
            "iec61966-2-1",
            "bt709",
            0,
            1023,
            [[0, 0, 0], [255, 255, 255], [126, 126, 126], [215, 108, 45]],
        ),
        (
            "601-tv",
            "tv",
            "smpte170m",
            "smpte170m",
            "smpte170m",
            64,
            940,
            [[0, 0, 0], [255, 255, 255], [140, 140, 140], [218, 116, 55]],
        ),
    ] {
        let root = fixture.0.join(id);
        std::fs::create_dir(&root).unwrap();
        let patches = [
            [black, 512, 512],
            [white, 512, 512],
            [505, 512, 512],
            [505, 337, 739],
        ];
        // Explicit Y/Cb/Cr planes retain planes[c][p] == patches[p][c].
        let planes = [
            patches.map(|patch| patch[0]),
            patches.map(|patch| patch[1]),
            patches.map(|patch| patch[2]),
        ];
        let mut raw = Vec::with_capacity(2 * 3 * 64 * 32 * 2);
        // Full planar444 coverage. Video's separate CPU suite covers420/422.
        for frame in 0..2 {
            for plane in &planes {
                for _ in 0..32 {
                    for x in 0..64 {
                        raw.extend_from_slice(&plane[(x / 16 + frame) % 4].to_le_bytes());
                    }
                }
            }
        }
        assert_eq!(raw.len(), 24576);
        let parameters = format!(
            "setparams=field_mode=prog:range={range}:colorspace={matrix}:color_trc={transfer}:color_primaries={primaries}"
        );
        let mut encoder = Command::new("/usr/bin/ffmpeg")
            .args([
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-filter_threads",
                "1",
                "-f",
                "rawvideo",
                "-pixel_format",
                "yuv444p10le",
                "-video_size",
                "64x32",
                "-framerate",
                "10",
                "-i",
                "pipe:0",
                "-frames:v",
                "2",
                "-an",
                "-sn",
                "-dn",
                "-c:v",
                "ffv1",
                "-level",
                "3",
                "-pix_fmt",
                "+yuv444p10le",
                "-field_order",
                "progressive",
                "-vf",
                &parameters,
                "-color_range",
                range,
                "-colorspace",
                matrix,
                "-color_trc",
                transfer,
                "-color_primaries",
                primaries,
                "-threads",
                "1",
                "-f",
                "matroska",
                "-fs",
                "1048576",
                "-y",
            ])
            .arg(root.join("literal.mkv"))
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        encoder.stdin.take().unwrap().write_all(&raw).unwrap();
        assert!(
            encoder.wait().unwrap().success(),
            "{id}: literal FFV1 source encoding"
        );
        assert!(std::fs::metadata(root.join("literal.mkv")).unwrap().len() <= 1_048_576);
        // Requested encoder options are not proof of the stored source format.
        // Reject any codec auto-conversion that could turn this into an 8-bit
        // fixture and let the old admission path accidentally pass the test.
        let probe = Command::new("/usr/bin/ffprobe")
            .args(["-v","error","-select_streams","v:0","-show_entries",
                "stream=codec_name,width,height,pix_fmt,bits_per_raw_sample,field_order,color_range,color_space,color_transfer,color_primaries,r_frame_rate",
                "-of","json"]).arg(root.join("literal.mkv")).output().unwrap();
        assert!(probe.status.success() && probe.stdout.len() <= 65536);
        let facts: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        let streams = facts["streams"].as_array().unwrap();
        assert_eq!(streams.len(), 1);
        assert!(
            stored_header_matches(&streams[0], range, matrix, transfer, primaries),
            "{id}: actual stored native10-bit header: {}",
            streams[0]
        );
        let roundtrip = Command::new("/usr/bin/ffmpeg")
            .args([
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-threads",
                "1",
                "-i",
            ])
            .arg(root.join("literal.mkv"))
            .args([
                "-map",
                "0:v:0",
                "-an",
                "-sn",
                "-dn",
                "-c:v",
                "rawvideo",
                "-pix_fmt",
                "+yuv444p10le",
                "-threads",
                "1",
                "-fps_mode",
                "passthrough",
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .output()
            .unwrap();
        assert!(roundtrip.status.success());
        assert_eq!(
            roundtrip.stdout, raw,
            "{id}: exact native10-bit source storage roundtrip, not RGB oracle"
        );
        std::fs::write(
            root.join("project.json"),
            r#"{"type":"video","file":"literal.mkv"}"#,
        )
        .unwrap();
        for (time, frame) in [("0", 0), ("0.1", 1)] {
            let path = root.join(format!("{frame}.png"));
            let output = Command::new(env!("CARGO_BIN_EXE_wallarium"))
                .arg("capture")
                .arg(&root)
                .args(["--time", time, "--size", "64x32", "--output"])
                .arg(&path)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{id}/{time}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let pixels = image::open(path).unwrap().into_rgba8();
            assert_eq!(pixels.dimensions(), (64, 32));
            assert_eq!(pixels.as_raw().len(), 8192);
            assert!(
                pixels
                    .as_raw()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|pixel| pixel[3] == 255),
                "{id}/{time}: all2048 alpha values opaque"
            );
            let mut checked = 0;
            for y in 4..28 {
                for patch in 0..4 {
                    let expected = expected[(patch + frame) % 4];
                    for x in patch * 16 + 4..patch * 16 + 12 {
                        let actual = pixels.get_pixel(x as u32, y).0;
                        for channel in 0..3 {
                            assert!(
                                actual[channel].abs_diff(expected[channel]) <= 3,
                                "{id}/{time} x{x} y{y} ch{channel}: {} vs {}",
                                actual[channel],
                                expected[channel]
                            );
                        }
                        checked += 1;
                    }
                }
            }
            assert_eq!(
                checked, 768,
                "predeclared4px margins and full interior coverage"
            );
        }
    }
}
