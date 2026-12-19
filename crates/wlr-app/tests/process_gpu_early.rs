//! A display process starts opening its GPU before it loads the scene, so the
//! critical path is the longer of the two, not their sum.
//!
//! The process runs without a compositor: the display variables are removed
//! and the runtime directory is private, so the run ends at the first surface.

use std::{
    path::Path,
    process::{Command, Output},
};

/// Runs `wallarium preview <project>` with load tracing and no compositor.
fn preview(project: &Path) -> Output {
    let runtime = tempfile::tempdir().expect("private runtime directory");
    Command::new(env!("CARGO_BIN_EXE_wallarium"))
        .arg("preview")
        .arg(project)
        .args(["--duration", "1"])
        .env("WLR_LOAD_TRACE", "1")
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("WAYLAND_SOCKET")
        .env_remove("DISPLAY")
        .env_remove("NIRI_SOCKET")
        .output()
        .expect("wallarium runs")
}

/// The load-trace marks in the order they were written.
fn marks(stderr: &str) -> Vec<String> {
    stderr
        .lines()
        .filter_map(|line| line.strip_prefix("load-trace "))
        .filter_map(|record| serde_json::from_str::<serde_json::Value>(record).ok())
        .filter_map(|record| record.get("mark")?.as_str().map(str::to_owned))
        .collect()
}

fn position(marks: &[String], name: &str) -> usize {
    marks
        .iter()
        .position(|mark| mark == name)
        .unwrap_or_else(|| panic!("mark {name:?} missing from {marks:?}"))
}

#[test]
fn gpu_opening_starts_before_scene_load_and_opens_one_device() {
    let project =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/scenes/layered-anchors");
    let output = preview(&project);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "no compositor, so no surface: {stderr}"
    );
    assert_eq!(output.status.code(), Some(1), "an error exit: {stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
    let marks = marks(&stderr);
    // Both marks are written by the main thread, so their order is causal.
    assert!(
        position(&marks, "gpu-open-begin") < position(&marks, "scene-load-begin"),
        "GPU opening starts before the scene loads: {marks:?}"
    );
    assert!(
        position(&marks, "scene-load-end") < position(&marks, "display-begin"),
        "{marks:?}"
    );
    // Each device open writes `gpu-begin`; without a renderer adapter none
    // completes (`gpu-end`) and there is nothing to count.
    if marks.iter().any(|mark| mark == "gpu-end") {
        assert_eq!(
            marks.iter().filter(|mark| *mark == "gpu-begin").count(),
            1,
            "the display takes the early GPU rather than opening another: {marks:?}"
        );
    }
}

#[test]
fn scene_error_wins_over_the_gpu_opened_meanwhile() {
    let project = tempfile::tempdir().expect("project directory");
    std::fs::write(
        project.path().join("project.json"),
        r#"{"type":"scene","file":"scene.json"}"#,
    )
    .expect("project.json");
    std::fs::write(project.path().join("scene.json"), "{ not json").expect("scene.json");
    let output = preview(project.path());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "an error exit: {stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
    let marks = marks(&stderr);
    assert!(
        position(&marks, "gpu-open-begin") < position(&marks, "scene-load-begin"),
        "GPU opening starts before the scene loads: {marks:?}"
    );
    assert!(
        !marks.iter().any(|mark| mark == "scene-load-end"),
        "{marks:?}"
    );
    assert!(
        stderr.contains("scene"),
        "the scene error is reported: {stderr}"
    );
    assert!(
        !stderr.contains("GPU initialization failed") && !stderr.contains("Wayland"),
        "the scene error, not a GPU or display error: {stderr}"
    );
}
