//! Offline capture of a scene video texture through the production CLI: the
//! exact frame at `time mod duration` of the clip, deterministic per time
//! (decision `text/video-in-tex-out-of-process`).
#[path = "scene_video/fixture.rs"]
mod fixture;

use std::{path::Path, process::Command, time::Duration};

use fixture::{COLORS, DURATION, SCENE, TEX, VideoScene, assert_shows, segment_at};

fn capture(root: &Path, time: Duration, output: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_wallarium"))
        .arg("capture")
        .arg(root)
        .args(["--time", &time.as_secs_f64().to_string()])
        .arg("--output")
        .arg(output)
        .output()
        .expect("wallarium capture")
}

fn captured(root: &Path, time: Duration, name: &str) -> Vec<u8> {
    let path = root.join(name);
    let result = capture(root, time, &path);
    assert!(
        result.status.success(),
        "capture at {time:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let image = image::open(&path).expect("captured PNG").into_rgba8();
    assert_eq!(image.dimensions(), (SCENE[0], SCENE[1]));
    image.into_raw()
}

#[test]
#[ignore = "requires FFmpeg with libx264 and Vulkan; production CLI scene video capture"]
fn scene_video_capture_shows_the_clip_frame_of_the_time_modulo_its_duration() {
    let scene = VideoScene::new();
    let root = scene.root();
    let early = Duration::from_millis(250);
    let late = Duration::from_millis(1250);
    let first = captured(root, early, "early.png");
    let last = captured(root, late, "late.png");
    assert_shows(&first, COLORS[segment_at(early)], "t=0.25 s");
    assert_shows(&last, COLORS[segment_at(late)], "t=1.25 s");
    assert_ne!(first, last, "frames of different clip times differ");

    let looped = captured(root, early + DURATION, "looped.png");
    assert_eq!(looped, first, "t and t + duration show one frame");
    let again = captured(root, early, "again.png");
    assert_eq!(
        again, first,
        "a repeated capture of one time is bit-identical"
    );

    let middle = Duration::from_millis(600);
    assert_shows(
        &captured(root, middle, "middle.png"),
        COLORS[segment_at(middle)],
        "t=0.6 s",
    );
}

#[test]
#[ignore = "requires FFmpeg with libx264 and Vulkan; production CLI scene video capture"]
fn scene_video_whose_stream_size_differs_from_its_tex_is_refused_by_name() {
    let scene = VideoScene::declaring([32, 16]);
    let output = scene.root().join("refused.png");
    let result = capture(scene.root(), Duration::ZERO, &output);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(!result.status.success(), "capture must fail: {stderr}");
    assert!(
        stderr.contains(TEX) && stderr.contains("stream is 64x32, the TEX declares 32x16"),
        "error names the TEX and both sizes: {stderr}"
    );
    assert!(!output.exists(), "no image of a refused scene");
}
