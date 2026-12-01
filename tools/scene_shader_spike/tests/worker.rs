use scene_shader_spike::{
    model::*,
    worker::{self, Cancellation},
};
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        let parent = std::env::temp_dir();
        Self(worker::private_directory(&parent).unwrap())
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}
fn request() -> CompileRequest {
    CompileRequest {
        route: CompilerRoute::NagaGlsl,
        source: SourceProgram {
            label: "worker-control".into(),
            vertex: String::new(),
            fragment: String::new(),
            material_constants: BTreeMap::new(),
            override_constants: BTreeMap::new(),
            material_combos: BTreeMap::new(),
            override_combos: BTreeMap::new(),
            material_textures: BTreeMap::new(),
            override_textures: BTreeMap::new(),
            closure: Vec::new(),
        },
    }
}
fn script(directory: &Directory, body: &str) -> PathBuf {
    let p = directory
        .0
        .join(format!("control-{}", NEXT.fetch_add(1, Ordering::Relaxed)));
    worker::write_private(&p, format!("#!/bin/sh\n{body}\n").as_bytes()).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
    p
}
#[test]
fn timeout_reaps_owned_leader_and_cannot_report_compile_pass() {
    let dir = Directory::new();
    let exe = script(&dir, "while :; do :; done");
    let cancel = Cancellation::install().unwrap();
    let start = Instant::now();
    let record = worker::run_one(
        &exe,
        &request(),
        &dir.0,
        start + Duration::from_millis(150),
        &cancel,
    )
    .unwrap();
    assert_eq!(record.status, "job_deadline");
    assert!(record.direct_child_reaped);
    assert!(record.group_signal_sent);
    assert!(record.error.is_some());
    assert!(start.elapsed() < Duration::from_secs(2));
}
#[test]
fn nonzero_exit_is_preserved_and_response_not_fabricated() {
    let dir = Directory::new();
    let exe = script(&dir, "exit 7");
    let cancel = Cancellation::install().unwrap();
    let record = worker::run_one(
        &exe,
        &request(),
        &dir.0,
        Instant::now() + Duration::from_secs(2),
        &cancel,
    )
    .unwrap();
    assert_eq!(record.status, "worker_failure");
    assert_eq!(record.exit_code, Some(7));
    assert!(record.direct_child_reaped);
    assert!(record.response.is_none());
}
#[test]
fn cancelled_request_does_not_spawn_a_worker() {
    let dir = Directory::new();
    let exe = script(&dir, "exit 0");
    let cancel = Cancellation::install().unwrap();
    cancel.request_stop();
    let error = worker::run_one(
        &exe,
        &request(),
        &dir.0,
        Instant::now() + Duration::from_secs(2),
        &cancel,
    )
    .unwrap_err();
    assert_eq!(error.feature, "cancelled");
    assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 1);
}
#[test]
fn ipc_create_is_exclusive_and_oversize_data_is_rejected() {
    let dir = Directory::new();
    let p = dir.0.join("data");
    worker::write_private(&p, b"original").unwrap();
    assert!(worker::write_private(&p, b"new").is_err());
    assert_eq!(std::fs::read(&p).unwrap(), b"original");
    assert!(worker::write_private(&dir.0.join("large"), &vec![0; worker::IPC_BYTES + 1]).is_err());
}
