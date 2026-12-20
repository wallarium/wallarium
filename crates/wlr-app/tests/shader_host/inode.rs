//! CPU-only trusted inode checks; no compiler, GPU, compositor or helper executes.
use super::*;
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink},
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wlr-shader-host-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
    fn elf(&self, name: &str, data: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, data).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn trusted_worker_pin_survives_path_replacement_without_selecting_new_bytes() {
    let fixture = Fixture::new();
    let path = fixture.elf("worker", b"\x7fELFold trusted bytes");
    let pinned = Executable::open(&path).unwrap();
    let old = fixture.0.join("retained");
    fs::rename(&path, &old).unwrap();
    fixture.elf("worker", b"\x7fELFreplacement bytes");
    assert_eq!(
        fs::read(pinned.path()).unwrap(),
        b"\x7fELFold trusted bytes"
    );
    assert_ne!(
        fs::metadata(pinned.path()).unwrap().ino(),
        fs::metadata(&path).unwrap().ino()
    );
}

#[test]
fn symlink_script_writable_and_set_id_workers_are_refused_before_spawn() {
    let fixture = Fixture::new();
    let path = fixture.elf("worker", b"\x7fELFnot executed");
    let alias = fixture.0.join("alias");
    symlink(&path, &alias).unwrap();
    assert!(Executable::open(&alias).is_err());
    let script = fixture.elf("script", b"#!/bin/sh\nexit 0\n");
    assert!(Executable::open(&script).is_err());
    for mode in [0o777, 0o770, 0o4700, 0o2700, 0o600] {
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        assert!(Executable::open(&path).is_err(), "mode {mode:o}");
    }
    assert!(Executable::open(Path::new("relative-worker")).is_err());
    assert!(Executable::open(&fixture.0).is_err());
}

#[test]
fn capture_scene_budget_is_explicit_bounded_and_capture_only() {
    for mib in [1, 256, 512, 1024] {
        assert_eq!(
            capture_budget("capture", &mib.to_string()).unwrap().bytes(),
            mib * 1024 * 1024
        );
    }
    for value in ["0", "1025", "-1", "1.5", "18446744073709551616", "garbage"] {
        assert!(capture_budget("capture", value).is_err(), "{value}");
    }
    for command in [
        "background",
        "preview",
        "inspect",
        "mirror-preview",
        "mirror-background",
    ] {
        assert!(capture_budget(command, "256").is_err(), "{command}");
    }
    assert_eq!(
        wlr_content::SceneCpuBudget::default().bytes(),
        512 * 1024 * 1024
    );
}

#[test]
fn shared_preparation_cancellation_skips_closure_and_keeps_ordinary_content_error() {
    let stop = wlr_platform::StopToken::default();
    stop.stop();
    assert!(
        prepare_scene::<()>(
            ShaderWorker::uncached(Path::new("/missing/worker")),
            &stop,
            None,
            |_| { panic!("cancelled preparation must not run the loader") }
        )
        .unwrap()
        .is_none()
    );
    let fixture = Fixture::new();
    let path = fixture.elf("worker", b"\x7fELFnot executed");
    let stop = wlr_platform::StopToken::default();
    let error = prepare_scene::<()>(ShaderWorker::uncached(&path), &stop, None, |options| {
        // The host injects its isolated launcher; content sees only the boundary.
        let _: &dyn wlr_content::shader::worker::ShaderCompileHost = options.shader_host;
        assert!(!(options.cancel)());
        Err(wlr_content::ContentError::Invalid {
            asset: "synthetic".into(),
            reason: "expected closure refusal".into(),
        })
    })
    .unwrap_err();
    assert!(format!("{error:#}").contains("expected closure refusal"));
}
