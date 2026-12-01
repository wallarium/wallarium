//! Independent encoded-RGB alpha/SAR oracle and finite production CLI proof.
use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

const PALETTE: [[u8; 4]; 8] = [
    [240, 32, 16, 0],
    [16, 64, 240, 255],
    [32, 192, 64, 1],
    [224, 48, 160, 2],
    [64, 192, 32, 64],
    [32, 64, 224, 128],
    [200, 100, 40, 255],
    [240, 180, 60, 0],
];
const IDENTITY: [i32; 9] = [65536, 0, 0, 0, 65536, 0, 0, 0, 1073741824];
const CCW90: [i32; 9] = [0, -65536, 0, 65536, 0, 0, 0, 0, 1073741824];

fn rounded(numerator: u64, denominator: u64) -> u8 {
    u8::try_from((2 * numerator + denominator) / (2 * denominator)).unwrap()
}

fn source_pixel(x: usize, y: usize, frame: usize) -> [u8; 4] {
    PALETTE[(x + 2 * y + frame) % 8]
}

fn reference(width: usize, frame: usize) -> Vec<[u8; 4]> {
    assert!([5, 12, 16].contains(&width));
    let denominator = 2 * width as i64;
    let radius = denominator.max(16);
    let mut output = Vec::with_capacity(width * 4);
    for y in 0..4 {
        for j in 0..width {
            // u=(j+.5)*8/O-.5, radius=max(1,8/O). All weights share
            // a denominator, so exact integer sums suffice. Outside taps fold
            // onto the closest edge before normalization; no FFmpeg output or
            // candidate filter builder participates in this reference.
            let center = 8 * (2 * j as i64 + 1) - width as i64;
            let mut weight_sum = 0;
            let mut alpha_sum = 0;
            let mut premultiplied = [0_u64; 3];
            for i in -8_i64..16 {
                let weight = (radius - (denominator * i - center).abs()).max(0) as u64;
                let pixel = source_pixel(i.clamp(0, 7) as usize, y, frame);
                weight_sum += weight;
                alpha_sum += weight * u64::from(pixel[3]);
                for (sum, color) in premultiplied.iter_mut().zip(&pixel[..3]) {
                    *sum += weight * u64::from(*color) * u64::from(pixel[3]);
                }
            }
            let rgb = if alpha_sum == 0 {
                [0; 3]
            } else {
                premultiplied.map(|sum| rounded(sum, alpha_sum))
            };
            output.push([rgb[0], rgb[1], rgb[2], rounded(alpha_sum, weight_sum)]);
        }
    }
    output
}

fn ccw(pixels: &[[u8; 4]], width: usize) -> Vec<[u8; 4]> {
    let mut output = vec![[0; 4]; pixels.len()];
    for y in 0..4 {
        for x in 0..width {
            output[(width - 1 - x) * 4 + y] = pixels[y * width + x];
        }
    }
    output
}

fn matte(pixels: &[[u8; 4]]) -> Vec<[u8; 4]> {
    pixels
        .iter()
        .map(|pixel| {
            [
                ((u16::from(pixel[0]) * u16::from(pixel[3]) + 127) / 255) as u8,
                ((u16::from(pixel[1]) * u16::from(pixel[3]) + 127) / 255) as u8,
                ((u16::from(pixel[2]) * u16::from(pixel[3]) + 127) / 255) as u8,
                255,
            ]
        })
        .collect()
}

fn matrix(value: &str) -> Option<[i32; 9]> {
    let mut result = Vec::new();
    for (row, line) in value
        .lines()
        .filter(|line| !line.trim().is_empty())
        .enumerate()
    {
        let (offset, values) = line.split_once(':')?;
        if row >= 3 || offset.trim() != format!("{row:08x}") {
            return None;
        }
        let values = values
            .split_whitespace()
            .map(str::parse::<i32>)
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        if values.len() != 3 {
            return None;
        }
        result.extend(values);
    }
    result.try_into().ok()
}

fn header_matches(stream: &serde_json::Value, sar: &str, rotated: bool) -> bool {
    if stream["width"].as_u64() != Some(8)
        || stream["height"].as_u64() != Some(4)
        || [
            ("codec_name", "qtrle"),
            ("pix_fmt", "argb"),
            ("sample_aspect_ratio", sar),
            ("r_frame_rate", "10/1"),
        ]
        .into_iter()
        .any(|(key, expected)| stream[key].as_str() != Some(expected))
    {
        return false;
    }
    let angle = if rotated { 90 } else { 0 };
    if let Some(tag) = stream["tags"].get("rotate")
        && tag.as_str().and_then(|tag| tag.parse::<i64>().ok()) != Some(angle)
    {
        return false;
    }
    match stream
        .get("side_data_list")
        .filter(|value| !value.is_null())
    {
        None => !rotated,
        Some(value) => {
            let Some(side) = value.as_array() else {
                return false;
            };
            if side.is_empty() {
                return !rotated;
            }
            side.len() == 1
                && side[0]["side_data_type"] == "Display Matrix"
                && side[0]["rotation"].as_i64() == Some(angle)
                && side[0]["displaymatrix"].as_str().and_then(matrix)
                    == Some(if rotated { CCW90 } else { IDENTITY })
        }
    }
}

#[test]
fn exact_triangle_reference_preserves_literal_alpha_weighting_and_rotation() {
    let pixels = reference(16, 0);
    assert_eq!(
        &pixels[..3],
        &[[0, 0, 0, 0], [16, 64, 240, 64], [16, 64, 240, 191]]
    );
    assert_eq!(pixels[5], [109, 134, 102, 1]);
    // First minified center=.3, radius=1.6: folded edge weight16/25
    // and opaque-blue weight9/25; alpha=91.8 rounds to92.
    let down = reference(5, 0);
    assert_eq!(down[0], [16, 64, 240, 92]);
    assert_eq!(matte(&down)[0], [6, 23, 87, 255]);
    assert_eq!(
        &matte(&pixels)[..3],
        &[[0, 0, 0, 255], [4, 16, 60, 255], [12, 48, 180, 255]]
    );
    let scaled = reference(12, 1);
    let rotated = ccw(&scaled, 12);
    assert_eq!(rotated.len(), 48);
    assert_eq!(rotated[0], scaled[11]);
    assert_eq!(rotated[3], scaled[47]);
    assert_eq!(rotated[44], scaled[0]);
    assert_eq!(rotated[47], scaled[36]);
}

#[test]
fn opaque_double_premultiply_straight_filter_and_omitted_rotation_cannot_pass() {
    let scaled = reference(16, 0);
    let expected = matte(&scaled);
    // Keep the immutable positive reference while changing an independent mode.
    let mut opaque = scaled.clone();
    for pixel in &mut opaque {
        pixel[3] = 255;
    }
    let once: Vec<_> = expected
        .iter()
        .zip(&scaled)
        .map(|(pixel, source)| [pixel[0], pixel[1], pixel[2], source[3]])
        .collect();
    for wrong in [matte(&opaque), matte(&once)] {
        assert!(wrong.iter().zip(&expected).any(|(actual, expected)| {
            actual[..3]
                .iter()
                .zip(&expected[..3])
                .any(|(a, b)| a.abs_diff(*b) >= 8)
        }));
    }
    // j=1 has 3:1 taps from literal hidden-red and opaque-blue pixels.
    // Straight filtering would produce RGB184/40/72 and A64, not 16/64/240.
    assert_eq!(matte(&[[184, 40, 72, 64]])[0], [46, 10, 18, 255]);
    assert!(46_u8.abs_diff(expected[1][0]) >= 8);
    let scaled = reference(12, 0);
    assert!(
        matte(&scaled)
            .iter()
            .zip(matte(&ccw(&scaled, 12)))
            .any(|(a, b)| a[..3].iter().zip(&b[..3]).any(|(a, b)| a.abs_diff(*b) >= 8))
    );
}

#[test]
fn actual_header_requires_native_argb_exact_sar_and_complete_rotation_matrix() {
    let valid = serde_json::json!({"codec_name":"qtrle","pix_fmt":"argb","width":8,"height":4,
        "sample_aspect_ratio":"2:1","r_frame_rate":"10/1"});
    assert!(header_matches(&valid, "2:1", false));
    for (key, value) in [
        ("pix_fmt", serde_json::json!("rgb24")),
        ("sample_aspect_ratio", serde_json::json!("1:1")),
        ("width", serde_json::json!(16)),
        ("height", serde_json::json!(8)),
        ("r_frame_rate", serde_json::json!("2/1")),
        ("codec_name", serde_json::json!("h264")),
    ] {
        let mut bad = valid.clone();
        bad[key] = value;
        assert!(!header_matches(&bad, "2:1", false), "wrong {key}");
    }
    assert!(!header_matches(&valid, "2:1", true));
    let mut rotated = valid;
    rotated["side_data_list"] = serde_json::json!([{"side_data_type":"Display Matrix","rotation":90,
        "displaymatrix":"00000000: 0 -65536 0\n00000001: 65536 0 0\n00000002: 0 0 1073741824\n"}]);
    assert!(header_matches(&rotated, "2:1", true));
    for wrong_matrix in [
        "00000000: 0 65536 0\n00000001: -65536 0 0\n00000002: 0 0 1073741824\n",
        "00000000: 0 -65536 0\n00000001: 65536 0 0\n00000002: 1 0 1073741824\n",
        "00000000: 0 -65536 0\n00000001: 65536 0 0\n",
    ] {
        let mut bad = rotated.clone();
        bad["side_data_list"][0]["displaymatrix"] = serde_json::json!(wrong_matrix);
        assert!(
            !header_matches(&bad, "2:1", true),
            "exact canonical matrix required"
        );
    }
    rotated["side_data_list"][0]["rotation"] = serde_json::json!(270);
    assert!(!header_matches(&rotated, "2:1", true));
}

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn stored_source(path: &Path, sar: &str, rotated: bool, literal: &[u8]) {
    let probe = Command::new("/usr/bin/ffprobe").args(["-v","error","-select_streams","v:0",
        "-show_entries","stream=codec_name,width,height,pix_fmt,sample_aspect_ratio,r_frame_rate:stream_tags=rotate:stream_side_data=side_data_type,rotation,displaymatrix",
        "-of","json"]).arg(path).output().unwrap();
    assert!(probe.status.success() && probe.stdout.len() <= 65536);
    let info: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
    let streams = info["streams"].as_array().unwrap();
    assert_eq!(streams.len(), 1);
    assert!(
        header_matches(&streams[0], sar, rotated),
        "actual stored source: {}",
        streams[0]
    );
    let raw = Command::new("/usr/bin/ffmpeg")
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-threads",
            "1",
            "-noautorotate",
            "-i",
        ])
        .arg(path)
        .args([
            "-map",
            "0:v:0",
            "-an",
            "-sn",
            "-dn",
            "-c:v",
            "rawvideo",
            "-pix_fmt",
            "+argb",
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
    assert!(raw.status.success());
    assert_eq!(
        raw.stdout, literal,
        "all256 native ARGB bytes before any source transform"
    );
}

#[test]
#[ignore = "ENV-only finite production CLI alpha/SAR Vulkan proof; fresh source/codec/test/engine bindings required"]
fn production_capture_preserves_alpha_aware_sar_up_down_and_ccw_rotation() {
    // Existing owned process-tree supervisor: outer120s/kill2/2GiB/log64KiB,
    // zero retry. Header+native byte preflight is mandatory before CLI capture.
    let path = std::env::temp_dir().join(format!(
        "wlr-alpha-sar-gpu-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&path).unwrap();
    let fixture = Fixture(path);
    let mut literal = Vec::with_capacity(256);
    for frame in 0..2 {
        for y in 0..4 {
            for x in 0..8 {
                let [r, g, b, a] = source_pixel(x, y, frame);
                literal.extend_from_slice(&[a, r, g, b]);
            }
        }
    }
    assert_eq!(literal.len(), 256);
    for (id, sar, width, rotated) in [
        ("up", "2:1", 16, false),
        ("down", "2:3", 5, false),
        ("rotate", "3:2", 12, true),
    ] {
        let root = fixture.0.join(id);
        std::fs::create_dir(&root).unwrap();
        let source = root.join("literal.mov");
        let params = format!(
            "setsar=sar={}:max=65535,setparams=range=pc:colorspace=gbr:color_trc=iec61966-2-1:color_primaries=bt709",
            sar.replace(':', "/")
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
                "argb",
                "-video_size",
                "8x4",
                "-framerate",
                "10",
                "-i",
                "pipe:0",
                "-frames:v",
                "2",
                "-an",
                "-sn",
                "-dn",
                "-vf",
                &params,
                "-c:v",
                "qtrle",
                "-pix_fmt",
                "+argb",
                "-threads",
                "1",
                "-f",
                "mov",
                "-fs",
                "1048576",
                "-y",
            ])
            .arg(&source)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        encoder.stdin.take().unwrap().write_all(&literal).unwrap();
        assert!(
            encoder.wait().unwrap().success(),
            "{id}: literal source encoding"
        );
        assert!(std::fs::metadata(&source).unwrap().len() <= 1048576);
        let selected = if rotated {
            let output = root.join("rotated.mov");
            let remux = Command::new("/usr/bin/ffmpeg")
                .args([
                    "-nostdin",
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-display_rotation:v:0",
                    "90",
                    "-noautorotate",
                    "-i",
                ])
                .arg(&source)
                .args(["-map", "0:v:0", "-c", "copy", "-fs", "1048576", "-y"])
                .arg(&output)
                .output()
                .unwrap();
            assert!(remux.status.success());
            output
        } else {
            source
        };
        assert!(std::fs::metadata(&selected).unwrap().len() <= 1048576);
        stored_source(&selected, sar, rotated, &literal);
        std::fs::write(
            root.join("project.json"),
            serde_json::to_vec(&serde_json::json!({"type":"video",
            "file":selected.file_name().unwrap().to_str().unwrap()}))
            .unwrap(),
        )
        .unwrap();
        let size = if rotated { [4, width] } else { [width, 4] };
        for (time, frame) in [("0", 0), ("0.1", 1)] {
            let scaled = reference(width, frame);
            let expected = matte(&if rotated { ccw(&scaled, width) } else { scaled });
            let output = root.join(format!("{frame}.png"));
            let capture = Command::new(env!("CARGO_BIN_EXE_wallarium"))
                .arg("capture")
                .arg(&root)
                .args([
                    "--time",
                    time,
                    "--size",
                    &format!("{}x{}", size[0], size[1]),
                    "--output",
                ])
                .arg(&output)
                .output()
                .unwrap();
            assert!(
                capture.status.success(),
                "{id}/{time}: {}",
                String::from_utf8_lossy(&capture.stderr)
            );
            let pixels = image::open(output).unwrap().into_rgba8();
            assert_eq!(pixels.dimensions(), (size[0] as u32, size[1] as u32));
            let (actual, remainder) = pixels.as_raw().as_chunks::<4>();
            assert!(remainder.is_empty());
            assert_eq!(actual.len(), expected.len());
            for (index, (actual, expected)) in actual.iter().zip(&expected).enumerate() {
                assert_eq!(
                    actual[3], 255,
                    "{id}/{time} pixel{index}: exact final opaque alpha"
                );
                for (channel, (a, b)) in actual[..3].iter().zip(&expected[..3]).enumerate() {
                    assert!(
                        a.abs_diff(*b) <= 4,
                        "{id}/{time} pixel{index} channel{channel}: {a} vs {b}"
                    );
                }
            }
        }
    }
}
