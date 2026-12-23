//! `<video>` and `<audio>` files of a project in the real browser, without a sound device.
#[path = "support/root.rs"]
mod root;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use root::TemporaryRoot;
use wlr_web::{
    CefConfig, CefInstance, CefLifetime, CefPoll, CefViewId, CefViewport, OwnedPaint, WebAssets,
};

/// The authored pages beside media made for this run.
fn project(name: &str, media: &[(&str, &[&str])]) -> TemporaryRoot {
    let root = root::private_root(name);
    let pages = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/video");
    for page in std::fs::read_dir(pages).unwrap() {
        let page = page.unwrap();
        std::fs::copy(page.path(), root.path().join(page.file_name())).unwrap();
    }
    for (file, arguments) in media {
        let status = Command::new("ffmpeg")
            .args(["-hide_banner", "-nostdin", "-loglevel", "error"])
            .args(*arguments)
            .arg(root.path().join(file))
            .status()
            .expect("FFmpeg makes the media files");
        assert!(status.success(), "{file}");
    }
    root
}
/// Four seconds of noise at 12 Mbit/s under a tone: over 4 MiB, so it takes several ranges.
const LONG: &[&str] = &[
    "-f",
    "lavfi",
    "-i",
    "color=c=gray:s=640x360:r=30:d=4,noise=alls=80:allf=t",
    "-f",
    "lavfi",
    "-i",
    "sine=f=440:r=48000:d=4",
    "-c:v",
    "libvpx",
    "-deadline",
    "realtime",
    "-b:v",
    "12M",
    "-minrate",
    "12M",
    "-maxrate",
    "12M",
    "-c:a",
    "libvorbis",
];

fn launch(root: &TemporaryRoot, entry: &str, sound: bool) -> CefInstance {
    let runtime = PathBuf::from(std::env::var_os("WLR_CEF_RUNTIME").expect("WLR_CEF_RUNTIME"));
    let config = CefConfig::new(Path::new(env!("CARGO_BIN_EXE_wlr-cef-helper")), &runtime)
        .unwrap()
        .with_lifetime(CefLifetime::Continuous)
        .unwrap();
    let config = if sound {
        config.with_local_audio()
    } else {
        config
    };
    CefInstance::launch_project_scaled(
        &config,
        WebAssets::open(root.path(), entry).unwrap(),
        CefViewport::new([128, 96], 120).unwrap(),
    )
    .unwrap()
}
fn pixel(frame: &OwnedPaint, x: usize, y: usize) -> [u8; 4] {
    let at = y * frame.stride + x * 4;
    frame.pixels[at..at + 4].try_into().unwrap()
}

/// Runs the page to its green state and returns whether a frame showed the video beside
/// it, and whether the page was heard.
fn passes(session: &mut CefInstance, sound: bool, seconds: u64) -> (bool, bool) {
    let until = Instant::now() + Duration::from_secs(seconds);
    let (mut seen, mut heard) = (false, false);
    loop {
        assert!(Instant::now() < until, "{}", session.diagnostics());
        while sound && let Some(block) = session.poll_audio().expect("the browser stays") {
            heard |= block.samples.iter().any(|sample| sample.abs() > 0.01);
        }
        let mut view = session.view_mut(CefViewId::FIRST).unwrap();
        if let CefPoll::Frame(frame) = view.poll_frame().expect("the browser stays") {
            let state = pixel(&frame, 96, 48);
            seen |= pixel(&frame, 32, 48)[..3] != [0; 3];
            view.recycle_paint(frame).unwrap();
            assert_ne!(state, [0, 0, 255, 255], "the page failed");
            if state == [0, 255, 0, 255] {
                return (seen, heard);
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
#[ignore = "requires WLR_CEF_RUNTIME, FFmpeg with libvpx, user scope and sandbox"]
fn an_unmuted_video_over_4_mib_plays_loops_jumps_and_pauses_with_and_without_sound() {
    let root = project("wlr-video-long", &[("long.webm", LONG)]);
    let length = std::fs::metadata(root.path().join("long.webm"))
        .unwrap()
        .len();
    assert!(length > 4 * 1024 * 1024, "{length}");
    for sound in [false, true] {
        let mut session = launch(&root, "play.html", sound);
        let (seen, heard) = passes(&mut session, sound, 50);
        assert!(seen, "the picture of the video is on the page");
        assert_eq!(heard, sound);
        session.stop().unwrap();
    }
}

/// The browser is built without the proprietary codecs: `docs/behavior/web.md` lists what
/// plays. A CEF update that changes the list fails here.
#[test]
#[ignore = "requires WLR_CEF_RUNTIME, FFmpeg with the encoders below, user scope and sandbox"]
fn the_listed_codecs_play_and_the_proprietary_ones_give_a_media_error() {
    const PICTURE: [&str; 6] = [
        "-f",
        "lavfi",
        "-i",
        "color=c=0x2060c0:s=128x96:r=30:d=2",
        "-pix_fmt",
        "yuv420p",
    ];
    const TONE: [&str; 4] = ["-f", "lavfi", "-i", "sine=f=440:r=48000:d=2"];
    let video = |codec| [&PICTURE[..], &["-c:v", codec]].concat();
    let audio = |codec| [&TONE[..], &["-c:a", codec]].concat();
    let mp4 = |codec| [&TONE[..], &["-c:a", codec, "-strict", "-2", "-f", "mp4"]].concat();
    let root = project(
        "wlr-video-formats",
        &[
            ("long.webm", LONG),
            ("vp8.webm", &video("libvpx")),
            ("vp9.webm", &video("libvpx-vp9")),
            ("vp9.mp4", &video("libvpx-vp9")),
            ("av1.webm", &video("libsvtav1")),
            ("av1.mp4", &video("libsvtav1")),
            ("h264.mp4", &video("libx264")),
            ("hevc.mp4", &video("libx265")),
            ("opus.m4a", &mp4("libopus")),
            ("flac.m4a", &mp4("flac")),
            ("mp3.m4a", &mp4("libmp3lame")),
            ("vorbis.ogg", &audio("libvorbis")),
            ("opus.opus", &audio("libopus")),
            ("flac.oga", &audio("flac")),
            ("mp3.mp3", &audio("libmp3lame")),
            ("flac.flac", &audio("flac")),
            ("wav.wav", &audio("pcm_s16le")),
            ("aac.m4a", &audio("aac")),
            ("aac.aac", &audio("aac")),
        ],
    );
    let mut session = launch(&root, "formats.html", false);
    passes(&mut session, false, 60);
    session.stop().unwrap();
}
