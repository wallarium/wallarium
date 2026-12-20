use std::{path::Path, process::Command};

#[test]
fn application_cli_refuses_before_package_gpu_and_platform_for_all_commands() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/application");
    for command in ["inspect", "capture", "preview", "background"] {
        let result = Command::new(env!("CARGO_BIN_EXE_wallarium"))
            .arg(command)
            .arg(fixtures.join("poison-package"))
            .args(["--assets", "/nonexistent-shared-assets"])
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .output()
            .unwrap();
        assert!(!result.status.success(), "{command} must refuse");
        let diagnostic = String::from_utf8_lossy(&result.stderr);
        assert!(diagnostic.contains("application wallpapers execute external programs; execution and embedding are not supported"),"{command}: {diagnostic}");
        assert!(
            !diagnostic.contains("GPU")
                && !diagnostic.contains("scene.pkg")
                && !diagnostic.contains("Wayland"),
            "refusal precedence: {diagnostic}"
        );
    }
}

#[test]
fn web_cli_metadata_and_unsupported_requests_do_not_open_backend_or_gpu() {
    let project = std::env::temp_dir().join(format!("wlr-web-dispatch-{}", std::process::id()));
    struct Fixture(std::path::PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _fixture = Fixture(project.clone());
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("project.json"),
        r#"{"type":"web","file":"missing-index.html"}"#,
    )
    .unwrap();
    let inspect = Command::new(env!("CARGO_BIN_EXE_wallarium"))
        .arg("inspect")
        .arg(&project)
        .args([
            "--web-helper",
            "/missing-helper",
            "--web-runtime",
            "/missing-runtime",
            "--web-timezone",
            "not/a/zone",
        ])
        .output()
        .unwrap();
    assert!(
        inspect.status.success(),
        "metadata inspect ignores backend paths/timezone: {}",
        String::from_utf8_lossy(&inspect.stderr)
    );
    for (command, flags, expected) in [
        (
            "capture",
            vec!["--time", "121"],
            "web capture --time must be finite in 0..=120",
        ),
        (
            "preview",
            vec!["--time", "1"],
            "web --time applies only to capture",
        ),
        (
            "preview",
            vec!["--duration", "21"],
            "duration must be finite",
        ),
        ("background", vec![], "background requires --monitor OUTPUT"),
        (
            "background",
            vec!["--forever"],
            "background requires --monitor OUTPUT",
        ),
        (
            "preview",
            vec!["--forever"],
            "--forever is available only for background",
        ),
        (
            "capture",
            vec!["--forever"],
            "--forever is available only for background",
        ),
        ("capture", vec!["--size", "0x720"], "output extent exceeds"),
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_wallarium"))
            .arg(command)
            .arg(&project)
            .args(flags)
            .args([
                "--web-helper",
                "/missing-helper",
                "--web-runtime",
                "/missing-runtime",
            ])
            .env_remove("WAYLAND_DISPLAY")
            .output()
            .unwrap();
        let error = String::from_utf8_lossy(&result.stderr);
        assert!(!result.status.success());
        assert!(error.contains(expected), "{command}: {error}");
        assert!(
            !error.contains("No such file") && !error.contains("GPU") && !error.contains("Wayland"),
            "must refuse before runtime/GPU/platform: {error}"
        );
    }
}

#[test]
fn silent_commands_validate_audio_flags_without_runtime_group_state() {
    let root = std::env::temp_dir().join(format!("wlr-audio-silent-cli-{}", std::process::id()));
    struct Fixture(std::path::PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    std::fs::create_dir_all(&root).unwrap();
    let _fixture = Fixture(root.clone());
    std::fs::write(
        root.join("project.json"),
        r#"{"type":"web","file":"never-opened.html"}"#,
    )
    .unwrap();
    let runtime = root.join("runtime-must-not-be-created");
    for (command, muted) in [
        ("inspect", false),
        ("inspect", true),
        ("capture", false),
        ("capture", true),
    ] {
        let mut process = Command::new(env!("CARGO_BIN_EXE_wallarium"));
        process
            .arg(command)
            .arg(&root)
            .args([
                "--audio-volume",
                "100",
                "--audio-source",
                "default-monitor",
                "--audio-sink",
                "explicit-test-sink",
                "--audio-group",
                "shared-playlist",
            ])
            .env("XDG_RUNTIME_DIR", &runtime)
            .env(wlr_control::discovery::RUNTIME_DIR_ENV, &runtime);
        if muted {
            process.arg("--mute");
        }
        if command == "capture" {
            process.args(["--time", "121"]);
        }
        let result = process.output().unwrap();
        let error = String::from_utf8_lossy(&result.stderr);
        if command == "inspect" {
            assert!(result.status.success(), "{error}");
        } else {
            assert!(
                error.contains("web capture --time must be finite in 0..=120"),
                "capture should reach silent Web validation: {error}"
            );
        }
        assert!(
            !runtime.exists(),
            "{command} must not create audio group/device state"
        );
        assert!(
            !error.contains("audio playback/MONITOR backend"),
            "silent commands never enter audio backend policy"
        );
    }
    for flags in [
        vec!["--audio-volume", "101"],
        vec!["--audio-group", "../escape"],
        vec!["--audio-source", ""],
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_wallarium"))
            .arg("inspect")
            .arg(&root)
            .args(flags)
            .env("XDG_RUNTIME_DIR", &runtime)
            .env(wlr_control::discovery::RUNTIME_DIR_ENV, &runtime)
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert!(!runtime.exists());
    }
}

/// Decision `audio/analysis-enabled-by-default`: an analysis source for a wallpaper that reads no spectrum
/// is not an error. The worker drops it, opens no capture and goes on to
/// the display (here: no compositor, so it stops there, not at the source).
#[test]
fn analysis_source_without_a_spectrum_reader_starts_the_wallpaper_without_capture() {
    struct Fixture(std::path::PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let root = std::env::temp_dir().join(format!("wlr-analysis-not-needed-{}", std::process::id()));
    let _fixture = Fixture(root.clone());
    let scene = root.join("scene");
    let video = root.join("video");
    let runtime = root.join("runtime");
    for directory in [
        scene.join("models"),
        scene.join("materials"),
        scene.join("shaders"),
        video.clone(),
        runtime.clone(),
    ] {
        std::fs::create_dir_all(directory).unwrap();
    }
    std::fs::set_permissions(
        &runtime,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let write = |path: std::path::PathBuf, bytes: &[u8]| std::fs::write(path, bytes).unwrap();
    write(
        scene.join("project.json"),
        br#"{"type":"scene","file":"scene.json"}"#,
    );
    write(
        scene.join("scene.json"),
        br#"{"general":{"orthogonalprojection":{"width":2,"height":2}},"objects":[{"image":"models/plain.json","size":"2 2"}]}"#,
    );
    write(
        scene.join("models/plain.json"),
        br#"{"material":"materials/plain.json"}"#,
    );
    write(
        scene.join("materials/plain.json"),
        br#"{"passes":[{"shader":"genericimage2","textures":["plain"]}]}"#,
    );
    write(
        scene.join("shaders/genericimage2.vert"),
        include_bytes!("../../wlr-content/src/shader/reference/genericimage2.vert"),
    );
    write(
        scene.join("shaders/genericimage2.frag"),
        include_bytes!("../../wlr-content/src/shader/reference/genericimage2.frag"),
    );
    let mut texture = b"TEXV0005\0TEXI0001\0".to_vec();
    for n in [0u32, 2, 2, 2, 2, 2, 0] {
        texture.extend_from_slice(&n.to_le_bytes());
    }
    texture.extend_from_slice(b"TEXB0001\0");
    for n in [1u32, 1, 2, 2, 16] {
        texture.extend_from_slice(&n.to_le_bytes());
    }
    texture.extend_from_slice(&[128; 16]);
    write(scene.join("materials/plain.tex"), &texture);
    write(
        video.join("project.json"),
        br#"{"type":"video","file":"clip.mp4"}"#,
    );
    write(video.join("clip.mp4"), b"not a video");
    for (project, what) in [(&scene, "this scene"), (&video, "this wallpaper type")] {
        let result = Command::new(env!("CARGO_BIN_EXE_wallarium"))
            .arg("background")
            .arg(project)
            .args([
                "--monitor",
                "TEST-NONE",
                "--audio-source",
                "default-monitor",
            ])
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .env("XDG_RUNTIME_DIR", &runtime)
            .env(wlr_control::discovery::RUNTIME_DIR_ENV, &runtime)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&result.stdout);
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(
            stdout.contains(&format!(
                "sound analysis not needed: {what} reads no sound spectrum; no capture"
            )),
            "{what}: stdout {stdout} stderr {stderr}"
        );
        assert!(
            !stderr.contains("no authored audio consumer") && !stderr.contains("MONITOR analysis"),
            "{what}: the source must not stop the wallpaper: {stderr}"
        );
    }
}

/// Decision `video/vaapi-helper-install-binary`: the VA-API decode helper is
/// the installation's `wlr-video-hwdec`, not a subcommand of `wallarium`
/// (which therefore links no FFmpeg), and only live Video takes one.
#[test]
fn the_decode_helper_is_not_a_subcommand_and_only_live_video_takes_one() {
    let result = Command::new(env!("CARGO_BIN_EXE_wallarium"))
        .args([
            "video-hwdec",
            "--node",
            "/dev/dri/renderD128",
            "--max-held",
            "1",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&result.stderr);
    assert_eq!(result.status.code(), Some(1), "{error}");
    assert!(error.contains("unknown command \"video-hwdec\""), "{error}");

    let root = std::env::temp_dir().join(format!("wlr-video-hwdec-cli-{}", std::process::id()));
    struct Fixture(std::path::PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    std::fs::create_dir_all(&root).unwrap();
    let _fixture = Fixture(root.clone());
    std::fs::write(
        root.join("project.json"),
        r#"{"type":"web","file":"never-opened.html"}"#,
    )
    .unwrap();
    for (command, expected) in [
        (
            "capture",
            "--video-hwdec is only valid for preview, background and mirror commands",
        ),
        ("preview", "--video-hwdec is only valid for video projects"),
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_wallarium"))
            .arg(command)
            .arg(&root)
            .args(["--video-hwdec", "/nonexistent/wlr-video-hwdec"])
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .output()
            .unwrap();
        let error = String::from_utf8_lossy(&result.stderr);
        assert!(!result.status.success(), "{command}: {error}");
        assert!(error.contains(expected), "{command}: {error}");
    }
}
