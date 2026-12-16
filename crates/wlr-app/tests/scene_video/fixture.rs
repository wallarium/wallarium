//! A temporary scene whose only layer shows an MP4 clip stored in a video TEX
//! (corpus layout of 3122339805). The clip is three solid colours of half a
//! second each at 60 fps, H.264 with a silent AAC track that is never played.
//! Its 90 frames outnumber the decoder's bounded read-ahead, so a playing
//! decoder process stays alive until it is stopped.
#![allow(
    dead_code,
    reason = "shared by the unit and CLI tests; each uses a part"
)]

use std::{path::Path, process::Command, time::Duration};

/// Scene canvas: the video layer covers the left half, the right half keeps
/// the black clear colour.
pub(crate) const SCENE: [u32; 2] = [128, 32];
/// Frame size of the clip.
pub(crate) const CLIP: [u32; 2] = [64, 32];
/// Colour of each clip segment, in order.
pub(crate) const COLORS: [[u8; 3]; 3] = [[255, 0, 0], [0, 255, 0], [0, 0, 255]];
/// Length of one colour segment.
pub(crate) const SEGMENT: Duration = Duration::from_millis(500);
/// Length of the whole clip: its loop period.
pub(crate) const DURATION: Duration = Duration::from_millis(1500);
/// Relative TEX asset path, as diagnostics name it.
pub(crate) const TEX: &str = "materials/clip.tex";

pub(crate) struct VideoScene {
    dir: tempfile::TempDir,
}

impl VideoScene {
    /// The TEX declares the clip's own size.
    pub(crate) fn new() -> Self {
        Self::declaring(CLIP)
    }

    /// The TEX declares `logical` as the frame size (storage stays the clip's).
    pub(crate) fn declaring(logical: [u32; 2]) -> Self {
        let dir = tempfile::Builder::new()
            .prefix("wlr-scene-video-")
            .tempdir()
            .expect("fixture directory");
        let root = dir.path();
        for name in ["models", "materials", "shaders"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
        }
        let clip = root.join("clip.mp4");
        encode(&clip);
        let mp4 = std::fs::read(&clip).unwrap();
        std::fs::remove_file(&clip).unwrap();
        let files: [(&str, &[u8]); 7] = [
            ("project.json", br#"{"type":"scene","file":"scene.json"}"#),
            (
                "scene.json",
                br#"{"general":{"orthogonalprojection":{"width":128,"height":32},
                    "clearcolor":"0 0 0"},
                    "objects":[{"image":"models/clip.json","origin":"32 16 0","size":"64 32"}]}"#,
            ),
            ("models/clip.json", br#"{"material":"materials/clip.json"}"#),
            (
                "materials/clip.json",
                br#"{"passes":[{"shader":"genericimage2","blending":"normal","textures":["clip"]}]}"#,
            ),
            (
                "shaders/genericimage2.vert",
                include_bytes!("../../../wlr-content/src/shader/reference/genericimage2.vert"),
            ),
            (
                "shaders/genericimage2.frag",
                include_bytes!("../../../wlr-content/src/shader/reference/genericimage2.frag"),
            ),
            (TEX, &video_tex(&mp4, logical)),
        ];
        for (name, bytes) in files {
            std::fs::write(root.join(name), bytes).unwrap();
        }
        Self { dir }
    }

    pub(crate) fn root(&self) -> &Path {
        self.dir.path()
    }
}

/// Three 0.5 s colour segments at 60 fps, BT.709 limited range without
/// B-frames, plus a silent stereo AAC track of the same length.
fn encode(path: &Path) {
    let [width, height] = CLIP;
    let segment = |colour: &str| format!("color=c={colour}:s={width}x{height}:r=60:d=0.5");
    let output = Command::new(wlr_video::trusted_ffmpeg().expect("trusted ffmpeg"))
        .args(["-nostdin", "-hide_banner", "-loglevel", "error"])
        .args(["-f", "lavfi", "-i", &segment("0xFF0000")])
        .args(["-f", "lavfi", "-i", &segment("0x00FF00")])
        .args(["-f", "lavfi", "-i", &segment("0x0000FF")])
        .args(["-f", "lavfi", "-i", "anullsrc=r=48000:cl=stereo:d=1.5"])
        // RGB colours converted once with BT.709, and the stream tagged so:
        // untagged SD video would be read with BT.601 primaries.
        .args([
            "-filter_complex",
            "[0:v][1:v][2:v]concat=n=3:v=1:a=0,format=gbrp,\
             scale=out_color_matrix=bt709:out_range=tv,format=yuv420p,\
             setparams=range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709[v]",
        ])
        .args(["-map", "[v]", "-map", "3:a"])
        .args(["-c:v", "libx264", "-bf", "0", "-g", "5"])
        .args([
            "-c:a",
            "aac",
            "-movflags",
            "+faststart",
            "-threads",
            "1",
            "-y",
        ])
        .arg(path)
        .output()
        .expect("ffmpeg fixture");
    assert!(
        output.status.success(),
        "clip encode: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// TEXB0003 with one raw mip holding the MP4 stream; flags clamp + nearest +
/// video, storage `CLIP`, logical `logical`.
fn video_tex(mp4: &[u8], [width, height]: [u32; 2]) -> Vec<u8> {
    let [storage_width, storage_height] = CLIP;
    let mut tex = b"TEXV0005\0TEXI0001\0".to_vec();
    let words = |tex: &mut Vec<u8>, words: &[u32]| {
        for word in words {
            tex.extend_from_slice(&word.to_le_bytes());
        }
    };
    words(
        &mut tex,
        &[0, 0x23, storage_width, storage_height, width, height, 0],
    );
    tex.extend_from_slice(b"TEXB0003\0");
    let len = u32::try_from(mp4.len()).expect("small fixture clip");
    words(
        &mut tex,
        &[1, u32::MAX, 1, storage_width, storage_height, 0, 0, len],
    );
    tex.extend_from_slice(mp4);
    tex
}

/// Index of the clip segment shown at scene time `time`.
pub(crate) fn segment_at(time: Duration) -> usize {
    let offset = time.as_nanos() % DURATION.as_nanos();
    usize::try_from(offset / SEGMENT.as_nanos()).unwrap()
}

/// The RGB of pixel `[x, y]` of a tightly packed RGBA capture of `SCENE`.
pub(crate) fn pixel(rgba: &[u8], [x, y]: [u32; 2]) -> [u8; 3] {
    let at = ((y * SCENE[0] + x) * 4) as usize;
    [rgba[at], rgba[at + 1], rgba[at + 2]]
}

/// The whole video half shows `colour` (within H.264 4:2:0 rounding) and the
/// other half stays black.
pub(crate) fn assert_shows(rgba: &[u8], colour: [u8; 3], context: &str) {
    assert_eq!(rgba.len(), (SCENE[0] * SCENE[1] * 4) as usize, "{context}");
    for y in 0..SCENE[1] {
        for x in 0..SCENE[0] {
            let expected = if x < CLIP[0] { colour } else { [0; 3] };
            let actual = pixel(rgba, [x, y]);
            assert!(
                actual
                    .iter()
                    .zip(expected)
                    .all(|(actual, expected)| actual.abs_diff(expected) <= 12),
                "{context}: pixel {x},{y} is {actual:?}, expected {expected:?}"
            );
        }
    }
}
